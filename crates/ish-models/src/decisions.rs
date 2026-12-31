use crate::call::ModelWarning;
use crate::transport::{send_with_retries, shared_http_client, TransportOptions};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionQuestion {
    Predicate {
        name: String,
        instructions: String,
    },
    Choice {
        name: String,
        instructions: String,
        choices: Vec<String>,
    },
    Score {
        name: String,
        instructions: String,
        levels: Vec<String>,
    },
}

impl DecisionQuestion {
    pub fn name(&self) -> &str {
        match self {
            Self::Predicate { name, .. } => name,
            Self::Choice { name, .. } => name,
            Self::Score { name, .. } => name,
        }
    }

    pub fn instructions(&self) -> &str {
        match self {
            Self::Predicate { instructions, .. } => instructions,
            Self::Choice { instructions, .. } => instructions,
            Self::Score { instructions, .. } => instructions,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionAnswer {
    pub name: String,
    pub answer: Value,
    pub confidence: Option<f64>,
    pub probabilities: Option<HashMap<String, f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionResponse {
    pub model: String,
    pub provider: String,
    pub answers: Vec<DecisionAnswer>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: f64,
    /// What the call did not do as asked (`temperature_dropped`).
    pub warnings: Vec<ModelWarning>,
}

/// From this `anthropic-version` on, no request may carry `temperature`.
const NO_TEMPERATURE_VERSION: &str = "2026-10-21";

/// Hard upper bounds of a `model.decide` call, in seconds. A decision is one short request, and a
/// server that passes a caller's JSON through must not let it hold a worker for long: `timeout`
/// is one deadline for the whole call (every attempt, every wait between attempts and reading the
/// reply), and no field can be set above its bound.
const MAX_DECIDE_TIMEOUT_SECONDS: f64 = 600.0;
const MAX_DECIDE_CONNECT_TIMEOUT_SECONDS: f64 = 60.0;
const MAX_DECIDE_HEADERS_TIMEOUT_SECONDS: f64 = 600.0;
const MAX_DECIDE_IDLE_TIMEOUT_SECONDS: f64 = 600.0;
const MAX_DECIDE_RETRY_BACKOFF_BASE_SECONDS: f64 = 60.0;
const MAX_DECIDE_RETRY_BACKOFF_MAX_SECONDS: f64 = 300.0;
/// Added to `max_tokens` of an Anthropic decision on a model that always thinks.
const DECISION_THINKING_ROOM: u32 = 4_096;
/// Most retries of a `model.decide` request (a larger `retry_attempts` counts as this).
const MAX_DECIDE_RETRY_ATTEMPTS: u32 = 10;

/// Refuse a `model.decide` time field above its bound.
fn check_decide_bounds(args: &Value) -> Result<(), String> {
    for (field, max) in [
        ("timeout", MAX_DECIDE_TIMEOUT_SECONDS),
        ("connect_timeout", MAX_DECIDE_CONNECT_TIMEOUT_SECONDS),
        ("headers_timeout", MAX_DECIDE_HEADERS_TIMEOUT_SECONDS),
        ("idle_timeout", MAX_DECIDE_IDLE_TIMEOUT_SECONDS),
        ("retry_backoff_base", MAX_DECIDE_RETRY_BACKOFF_BASE_SECONDS),
        ("retry_backoff_max", MAX_DECIDE_RETRY_BACKOFF_MAX_SECONDS),
    ] {
        if args
            .get(field)
            .and_then(Value::as_f64)
            .is_some_and(|seconds| seconds > max)
        {
            return Err(format!(
                "ModelConfigurationError: model.decide {field} must be at most {max} seconds"
            ));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct DecisionsClient {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    /// The deadline of the whole call: every attempt, every wait between attempts and reading
    /// the reply. At most 600 s whatever is set here.
    pub timeout: Duration,
    /// At most 10 whatever is set here.
    pub retry_attempts: u32,
    pub max_tokens: u32,
    /// Sent only when the caller sets one, on every provider path. An Anthropic model that
    /// accepts no temperature but 1 gets none, and the result's warnings say so.
    pub temperature: Option<f64>,
    pub anthropic_version: String,
    pub extra_headers: HeaderMap,
    /// The error is a configuration error of every call.
    pub client: Result<Client, String>,
    /// Connect timeout and retry backoff settings (`model.decide` fields).
    pub transport: TransportOptions,
    /// What the reply of a failed call was billed.
    billed: std::sync::Arc<std::sync::Mutex<Option<BilledTokens>>>,
}

/// For logs: no key, no caller header value (their names only) and the base URL without its
/// user, password and query.
impl std::fmt::Debug for DecisionsClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DecisionsClient")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &crate::transport::redact_url(&self.base_url))
            .field("timeout", &self.timeout)
            .field("retry_attempts", &self.retry_attempts)
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("anthropic_version", &self.anthropic_version)
            .field(
                "extra_headers",
                &self
                    .extra_headers
                    .keys()
                    .map(reqwest::header::HeaderName::as_str)
                    .collect::<Vec<_>>(),
            )
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

/// Whether a decision request was refused for its strict tool schema. The documented message is
/// "Schema is too complex for compilation."
fn strict_schema_refused(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.starts_with("decisions api error (400")
        && error.contains("schema")
        && (["complex", "compil", "too many"]
            .iter()
            .any(|phrase| error.contains(phrase))
            || error
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == "strict"))
}

/// Whether `version` has the `YYYY-MM-DD` form of the API's dated versions.
fn is_date(version: &str) -> bool {
    version.len() == 10
        && version.bytes().enumerate().all(|(at, byte)| {
            if matches!(at, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

/// A failed `model.decide`: the message, and what the provider billed for a reply that arrived
/// but held no usable answer (a failed decision has no result to carry it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFailure {
    pub message: String,
    pub billed: Option<BilledTokens>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BilledTokens {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl From<String> for DecisionFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            billed: None,
        }
    }
}

impl From<&str> for DecisionFailure {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl std::fmt::Display for DecisionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl DecisionsClient {
    /// The error of a reply that arrived and was billed: the usage it reported is kept for
    /// [`DecisionFailure`] and said in the text.
    fn billed_reply_error(&self, error: String, input_tokens: u64, output_tokens: u64) -> String {
        if input_tokens == 0 && output_tokens == 0 {
            return error;
        }
        *self
            .billed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(BilledTokens {
            input_tokens,
            output_tokens,
        });
        format!(
            "{error} (the reply was billed: {input_tokens} input and {output_tokens} output tokens)"
        )
    }

    pub fn new(provider: String, model: String, base_url: Option<String>, api_key: String) -> Self {
        let (resolved_provider, resolved_base_url) = match provider.as_str() {
            "gemini" => (
                "gemini".to_string(),
                base_url.unwrap_or_else(|| {
                    "https://generativelanguage.googleapis.com/v1beta".to_string()
                }),
            ),
            "anthropic" | "claude" => (
                "anthropic".to_string(),
                base_url.unwrap_or_else(|| "https://api.anthropic.com/v1".to_string()),
            ),
            "jev" | "typesafe" => (
                "jev".to_string(),
                base_url.unwrap_or_else(|| "https://api.typesafe.ai/v1".to_string()),
            ),
            "openai" => (
                "openai".to_string(),
                base_url.unwrap_or_else(|| "https://api.openai.com/v1".to_string()),
            ),
            other => (other.to_string(), base_url.unwrap_or_default()),
        };

        Self {
            billed: Default::default(),
            provider: resolved_provider,
            model,
            base_url: resolved_base_url,
            api_key,
            timeout: Duration::from_secs(60),
            retry_attempts: 3,
            max_tokens: 1024,
            temperature: None,
            anthropic_version: "2023-06-01".to_string(),
            extra_headers: HeaderMap::new(),
            client: shared_http_client(),
            transport: TransportOptions::default(),
        }
    }

    pub async fn decide(
        &self,
        input: &str,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, String> {
        validate_questions(questions)?;
        if let Some(error) = crate::config::base_url_error(&self.base_url) {
            return Err(format!("ModelConfigurationError: {error}"));
        }
        if let Err(error) = &self.client {
            return Err(format!("ModelConfigurationError: {error}"));
        }
        let start = std::time::Instant::now();
        let deadline = self.deadline();
        let call = async {
            match self.provider.as_str() {
                "gemini" => self.decide_gemini(input, questions, start).await,
                "anthropic" | "claude" => self.decide_anthropic(input, questions, start).await,
                "jev" => self.decide_jev(input, questions, start).await,
                "openai" => self.decide_openai(input, questions, start).await,
                other => Err(format!("Unsupported Decisions API provider '{other}'")),
            }
        };
        // One deadline for the whole call: attempts, the waits between them and the reply. The requests carry none of their
        // own: one of the same length would end the call with another error now and then.
        match tokio::time::timeout(deadline, call).await {
            // A limit inside the call (connecting, the response headers, silence) can be as long as the deadline: when
            // both run out together, the deadline is what ended the call.
            Ok(result) if result.is_ok() || start.elapsed() < deadline => result,
            _ => Err(format!(
                "Decisions API request failed: model.decide exceeded its deadline of {:.1} s",
                deadline.as_secs_f64()
            )),
        }
    }

    /// The deadline of the whole call: `timeout`, at most 600 s.
    fn deadline(&self) -> Duration {
        self.timeout
            .min(Duration::from_secs_f64(MAX_DECIDE_TIMEOUT_SECONDS))
    }

    /// Native OpenAI Decisions API (POST /v1/decisions).
    pub async fn decide_openai(
        &self,
        input: &str,
        questions: &[DecisionQuestion],
        start: std::time::Instant,
    ) -> Result<DecisionResponse, String> {
        let questions_json: Vec<Value> = questions
            .iter()
            .map(|q| match q {
                DecisionQuestion::Predicate { name, instructions } => json!({
                    "type": "predicate",
                    "name": name,
                    "instructions": instructions
                }),
                DecisionQuestion::Choice {
                    name,
                    instructions,
                    choices,
                } => json!({
                    "type": "choice",
                    "name": name,
                    "instructions": instructions,
                    "choices": choices.iter().map(|value| json!({"value": value})).collect::<Vec<_>>()
                }),
                DecisionQuestion::Score {
                    name,
                    instructions,
                    levels,
                } => json!({
                    "type": "score",
                    "name": name,
                    "instructions": instructions,
                    "levels": levels.iter().map(|label| json!({"label": label, "description": label})).collect::<Vec<_>>()
                }),
            })
            .collect();

        let mut req_body = json!({
            "model": self.model,
            "input": input,
            "questions": questions_json
        });
        if let Some(temperature) = self.temperature {
            req_body["temperature"] = json!(temperature);
        }

        let url = format!("{}/decisions", self.base_url.trim_end_matches('/'));
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", self.api_key))
                .map_err(|e| e.to_string())?,
        );

        let resp_val = self.send_json(&url, headers, &req_body).await?;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        let input_tokens = resp_val
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                resp_val
                    .pointer("/usage/prompt_tokens")
                    .and_then(Value::as_u64)
            })
            .unwrap_or(0);
        let output_tokens = resp_val
            .pointer("/usage/output_tokens")
            .or_else(|| resp_val.pointer("/usage/completion_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let answers = openai_answers(&resp_val, questions)
            .map_err(|error| self.billed_reply_error(error, input_tokens, output_tokens))?;
        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "openai".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
            warnings: Vec::new(),
        })
    }

    /// Gemini structured-output adapter using the documented generateContent API.
    pub async fn decide_gemini(
        &self,
        input: &str,
        questions: &[DecisionQuestion],
        start: std::time::Instant,
    ) -> Result<DecisionResponse, String> {
        let mut properties = serde_json::Map::new();
        let mut question_prompt = Vec::new();
        for question in questions {
            let (description, schema) = match question {
                DecisionQuestion::Predicate { instructions, .. } => {
                    (instructions, json!({"type":"BOOLEAN"}))
                }
                DecisionQuestion::Choice {
                    instructions,
                    choices,
                    ..
                } => (instructions, json!({"type":"STRING", "enum": choices})),
                DecisionQuestion::Score {
                    instructions,
                    levels,
                    ..
                } => (instructions, json!({"type":"STRING", "enum": levels})),
            };
            let name = question.name();
            properties.insert(name.to_string(), schema);
            question_prompt.push(format!("{name}: {description}"));
        }
        let mut req_body = json!({
            "contents": [{"role":"user","parts":[{"text":format!("Evaluate the evidence and answer each named question. Return only JSON matching the schema.\nEvidence:\n{input}\nQuestions:\n{}", question_prompt.join("\n"))}]}],
            "generationConfig": {"responseMimeType":"application/json", "responseSchema":{"type":"OBJECT", "properties":properties, "required":questions.iter().map(DecisionQuestion::name).collect::<Vec<_>>()}}
        });
        if let Some(temperature) = self.temperature {
            req_body["generationConfig"]["temperature"] = json!(temperature);
        }

        let url = format!(
            "{}/models/{}:generateContent",
            self.base_url.trim_end_matches('/'),
            crate::config::gemini_model_id(&self.model)
        );

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            "x-goog-api-key",
            HeaderValue::from_str(&self.api_key).map_err(|e| e.to_string())?,
        );

        let resp_val = self.send_json(&url, headers, &req_body).await?;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        let input_tokens = resp_val
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        // thinking is billed as output and reported apart from the candidates
        let output_tokens = ["candidatesTokenCount", "thoughtsTokenCount"]
            .iter()
            .filter_map(|count| resp_val.pointer(&format!("/usageMetadata/{count}")))
            .filter_map(Value::as_u64)
            .sum::<u64>();

        let answers = (|| -> Result<Vec<DecisionAnswer>, String> {
            // Thought parts may come before the answer, and the answer may be split over parts.
            let output_text = resp_val
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|part| part.get("thought").and_then(Value::as_bool) != Some(true))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<String>();
            if output_text.is_empty() {
                return Err("Gemini generateContent returned no structured text".into());
            }
            let output: Value = serde_json::from_str(&output_text)
                .map_err(|e| format!("Gemini returned invalid structured JSON: {e}"))?;
            typed_answers(questions, &output, "Gemini")
        })()
        .map_err(|error| self.billed_reply_error(error, input_tokens, output_tokens))?;

        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "gemini".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
            warnings: Vec::new(),
        })
    }

    /// TypeSafe AI Jev Native Decision API (POST /v1/systemone, jev-latest)
    pub async fn decide_jev(
        &self,
        input: &str,
        questions: &[DecisionQuestion],
        start: std::time::Instant,
    ) -> Result<DecisionResponse, String> {
        let mut questions_map = serde_json::Map::new();
        for q in questions {
            match q {
                DecisionQuestion::Predicate { name, instructions } => {
                    questions_map.insert(
                        name.clone(),
                        json!({
                            "type": "noul",
                            "instructions": instructions
                        }),
                    );
                }
                DecisionQuestion::Choice {
                    name,
                    instructions,
                    choices,
                } => {
                    let mut criteria = serde_json::Map::new();
                    for c in choices {
                        criteria.insert(c.clone(), Value::String(c.clone()));
                    }
                    questions_map.insert(
                        name.clone(),
                        json!({
                            "type": "choice",
                            "instructions": instructions,
                            "criteria": criteria
                        }),
                    );
                }
                DecisionQuestion::Score {
                    name,
                    instructions,
                    levels,
                } => {
                    questions_map.insert(
                        name.clone(),
                        json!({
                            "type": "score",
                            "instructions": instructions,
                            "criteria": levels
                        }),
                    );
                }
            }
        }

        let mut req_body = json!({
            "model": self.model,
            "state": input,
            "questions": questions_map
        });
        if let Some(temperature) = self.temperature {
            req_body["temperature"] = json!(temperature);
        }

        let url = format!("{}/systemone", self.base_url.trim_end_matches('/'));
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", self.api_key))
                .map_err(|e| e.to_string())?,
        );

        let resp_val = self.send_json(&url, headers, &req_body).await?;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        let input_tokens = resp_val
            .pointer("/usage/input_tokens")
            .or_else(|| resp_val.pointer("/usage/prompt_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = resp_val
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
            .or_else(|| resp_val.get("output_tokens").and_then(Value::as_u64))
            .unwrap_or(0);

        let answers = (|| -> Result<Vec<DecisionAnswer>, String> {
            let mut answers = Vec::new();
            if let Some(decisions_obj) = resp_val.get("answers").and_then(Value::as_object) {
                for q in questions {
                    let name = q.name();
                    if let Some(val) = decisions_obj.get(name) {
                        let answer = val
                            .get("noul")
                            .or_else(|| val.get("choice"))
                            .or_else(|| val.get("score"))
                            .or_else(|| val.get("answer"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let confidence = val.get("confidence").and_then(Value::as_f64);
                        let probabilities = val
                            .get("probabilities")
                            .and_then(Value::as_object)
                            .map(|obj| {
                                obj.iter()
                                    .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                                    .collect()
                            });
                        answers.push(DecisionAnswer {
                            name: name.to_string(),
                            answer,
                            confidence,
                            probabilities,
                        });
                    }
                }
            }

            if answers.len() != questions.len() {
                return Err(format!(
                    "TypeSafe API returned {} answers for {} questions",
                    answers.len(),
                    questions.len()
                ));
            }
            validate_answer_names(questions, &answers, "TypeSafe")?;
            Ok(answers)
        })()
        .map_err(|error| self.billed_reply_error(error, input_tokens, output_tokens))?;
        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "jev".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
            warnings: Vec::new(),
        })
    }

    /// Parse a mock or simulated decision response across providers for unit testing & zero-network evals
    pub fn parse_mock_response(
        provider: &str,
        model: &str,
        questions: &[DecisionQuestion],
        raw_json: &Value,
    ) -> Result<DecisionResponse, String> {
        let mut answers = Vec::new();
        match provider {
            "gemini" => {
                if let Some(arr) = raw_json.get("decisions").and_then(Value::as_array) {
                    for item in arr {
                        let name = item
                            .get("key")
                            .or_else(|| item.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let answer = item.get("result").cloned().unwrap_or(Value::Null);
                        let confidence = item.get("confidence").and_then(Value::as_f64);
                        let probabilities = item
                            .get("probabilities")
                            .and_then(Value::as_object)
                            .map(|obj| {
                                obj.iter()
                                    .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                                    .collect()
                            });
                        answers.push(DecisionAnswer {
                            name,
                            answer,
                            confidence,
                            probabilities,
                        });
                    }
                }
            }
            "jev" => {
                if let Some(decisions_obj) = raw_json.get("decisions").and_then(Value::as_object) {
                    for q in questions {
                        let name = q.name();
                        if let Some(val) = decisions_obj.get(name) {
                            let answer = val
                                .get("result")
                                .cloned()
                                .or_else(|| val.get("answer").cloned())
                                .unwrap_or(Value::Null);
                            let confidence = val.get("confidence").and_then(Value::as_f64);
                            let probabilities = val
                                .get("probabilities")
                                .and_then(Value::as_object)
                                .map(|obj| {
                                    obj.iter()
                                        .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                                        .collect()
                                });
                            answers.push(DecisionAnswer {
                                name: name.to_string(),
                                answer,
                                confidence,
                                probabilities,
                            });
                        }
                    }
                }
            }
            "anthropic" => {
                if let Some(content_blocks) = raw_json.get("content").and_then(Value::as_array) {
                    for block in content_blocks {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use")
                            && block.get("name").and_then(Value::as_str) == Some("submit_decisions")
                        {
                            if let Some(input_obj) = block.get("input").and_then(Value::as_object) {
                                for q in questions {
                                    let q_name = q.name();
                                    let answer_val =
                                        input_obj.get(q_name).cloned().unwrap_or(Value::Null);
                                    answers.push(DecisionAnswer {
                                        name: q_name.to_string(),
                                        answer: answer_val,
                                        confidence: Some(1.0),
                                        probabilities: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            _ => {
                // OpenAI
                if let Some(arr) = raw_json.get("decisions").and_then(Value::as_array) {
                    for item in arr {
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let answer = item
                            .get("result")
                            .cloned()
                            .or_else(|| item.get("answer").cloned())
                            .unwrap_or(Value::Null);
                        let confidence = item.get("confidence").and_then(Value::as_f64);
                        let probabilities = item
                            .get("probabilities")
                            .and_then(Value::as_object)
                            .map(|obj| {
                                obj.iter()
                                    .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                                    .collect()
                            });
                        answers.push(DecisionAnswer {
                            name,
                            answer,
                            confidence,
                            probabilities,
                        });
                    }
                }
            }
        }

        Ok(DecisionResponse {
            model: model.to_string(),
            provider: provider.to_string(),
            answers,
            warnings: Vec::new(),
            input_tokens: raw_json
                .pointer("/usage/input_tokens")
                .or_else(|| raw_json.pointer("/usage/prompt_tokens"))
                .or_else(|| raw_json.pointer("/usageMetadata/promptTokenCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: raw_json
                .pointer("/usage/output_tokens")
                .or_else(|| raw_json.pointer("/usageMetadata/candidatesTokenCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            duration_ms: 0.0,
        })
    }

    /// Anthropic Claude Tool/JSON Fallback Adapter
    pub async fn decide_anthropic(
        &self,
        input: &str,
        questions: &[DecisionQuestion],
        start: std::time::Instant,
    ) -> Result<DecisionResponse, String> {
        let mut properties = serde_json::Map::new();
        let mut required_names = Vec::new();

        for q in questions {
            let (name, schema) = match q {
                DecisionQuestion::Predicate { name, instructions } => (
                    name.clone(),
                    json!({"type": "boolean", "description": instructions}),
                ),
                DecisionQuestion::Choice {
                    name,
                    instructions,
                    choices,
                } => (
                    name.clone(),
                    json!({
                        "type": "string",
                        "enum": choices,
                        "description": instructions
                    }),
                ),
                DecisionQuestion::Score {
                    name,
                    instructions,
                    levels,
                } => (
                    name.clone(),
                    json!({
                        "type": "string",
                        "enum": levels,
                        "description": instructions
                    }),
                ),
            };
            properties.insert(name.clone(), schema);
            required_names.push(Value::String(name));
        }

        // Models that refuse a forced tool choice (the model table says which; an unknown name is
        // treated as one) get `auto`, a strict schema and an instruction to call the tool; a reply
        // without the call is refused below as before.
        let surface = crate::limits::anthropic_surface(&self.model);
        let forced = surface.forced_tool_choice;
        let mut input_schema = json!({
            "type": "object",
            "properties": properties,
            "required": required_names
        });
        let mut tool_definition = json!({
            "name": "submit_decisions",
            "description": "Submit structured evaluations for all defined decision questions.",
        });
        let (tool_choice, content) = if forced {
            (
                json!({"type": "tool", "name": "submit_decisions"}),
                format!("Evaluate the following input evidence and submit decisions:\n\n{input}"),
            )
        } else {
            input_schema["additionalProperties"] = json!(false);
            tool_definition["strict"] = json!(true);
            (
                json!({"type": "auto"}),
                format!(
                    "Evaluate the following input evidence and submit decisions by calling the submit_decisions tool exactly once:\n\n{input}"
                ),
            )
        };
        tool_definition["input_schema"] = input_schema;

        let mut req_body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "tools": [tool_definition],
            "tool_choice": tool_choice,
            "messages": [
                {
                    "role": "user",
                    "content": content
                }
            ]
        });
        // a temperature the model or the API version refuses on every request is not sent (the
        // models from Claude Opus 4.7 on accept only 1), and the result says so
        let mut warnings = Vec::new();
        if let Some(temperature) = self.temperature {
            let versioned = is_date(&self.anthropic_version)
                && self.anthropic_version.as_str() >= NO_TEMPERATURE_VERSION;
            if !versioned && crate::limits::anthropic_takes_temperature(&self.model, temperature) {
                req_body["temperature"] = json!(temperature);
            } else {
                let why = if versioned {
                    format!(
                        "anthropic_version {} accepts no temperature",
                        self.anthropic_version
                    )
                } else {
                    format!("{} accepts only temperature 1", self.model)
                };
                warnings.push(ModelWarning {
                    code: "temperature_dropped".into(),
                    message: format!("temperature {temperature} was not sent: {why}"),
                });
            }
        }
        if !forced {
            // A forced tool choice skips thinking; `auto` does not. A model that always thinks
            // does so out of the same `max_tokens` before it calls the tool: it gets the least
            // thinking it can be asked for and room for it above the answer's limit. One that
            // can be told not to think is told.
            use crate::limits::AnthropicThinkingOff;
            match surface.thinking_off {
                AnthropicThinkingOff::LowEffort => {
                    req_body["thinking"] = json!({"type": "adaptive"});
                    req_body["output_config"] = json!({"effort": "low"});
                    req_body["max_tokens"] =
                        json!(self.max_tokens.saturating_add(DECISION_THINKING_ROOM));
                }
                AnthropicThinkingOff::BetweenTools => {
                    req_body["thinking"] = json!({"type": "between_tools"});
                }
                AnthropicThinkingOff::Disabled => {
                    req_body["thinking"] = json!({"type": "disabled"});
                }
                // Nothing to say about thinking: a name the table does not know may think
                // anyway, and `max_tokens` is only a ceiling.
                AnthropicThinkingOff::Omit => {
                    req_body["max_tokens"] =
                        json!(self.max_tokens.saturating_add(DECISION_THINKING_ROOM));
                }
            }
        }

        let url = format!("{}/messages", self.base_url.trim_end_matches('/'));
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            "x-api-key",
            HeaderValue::from_str(&self.api_key).map_err(|e| e.to_string())?,
        );
        headers.insert(
            "anthropic-version",
            HeaderValue::from_str(&self.anthropic_version).map_err(|e| e.to_string())?,
        );

        let resp_val = match self.send_json(&url, headers.clone(), &req_body).await {
            // a strict schema can be too complex to compile: ask again without `strict`; the
            // reply is checked for every answer either way
            Err(error) if !forced && strict_schema_refused(&error) => {
                if let Some(tool) = req_body["tools"][0].as_object_mut() {
                    tool.remove("strict");
                }
                self.send_json(&url, headers, &req_body).await?
            }
            other => other?,
        };
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        let input_tokens = resp_val
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = resp_val
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let answers = (|| -> Result<Vec<DecisionAnswer>, String> {
        // A reply that did not end in the tool call is not an answer, whatever blocks it holds:
        // cut at `max_tokens` its tool input is partial, and after `schema_enforcement_failed`
        // (a strict tool whose input never matched) its tool calls are to be discarded.
        if let Some(reason) = resp_val
            .get("stop_reason")
            .and_then(Value::as_str)
            .filter(|reason| *reason != "tool_use")
        {
            // the provider's text: cleaned and cut like an error body
            let reason = crate::transport::error_text(
                reason.as_bytes(),
                true,
                &crate::transport::request_secrets(
                    &self.base_url,
                    &self.api_key,
                    &self.extra_headers,
                ),
            );
            return Err(format!(
                "Anthropic API ended the reply with stop_reason '{reason}' instead of the submit_decisions tool call"
            ));
        }

        // the input of the one `submit_decisions` call
        let calls: Vec<&Value> = resp_val
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("name").and_then(Value::as_str) == Some("submit_decisions")
            })
            .filter_map(|block| block.get("input").filter(|input| input.is_object()))
            .collect();
        let [input] = calls[..] else {
            return Err(format!(
                "Anthropic API returned {} answers for {} questions",
                calls.len() * questions.len(),
                questions.len()
            ));
        };
        typed_answers(questions, input, "Anthropic")
        })()
        .map_err(|error| self.billed_reply_error(error, input_tokens, output_tokens))?;

        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "anthropic".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
            warnings,
        })
    }

    async fn send_json(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: &Value,
    ) -> Result<Value, String> {
        // the same rule as model calls: no credential header without a key, and ish's own headers
        // win over a caller's header of the same name
        if self.api_key.is_empty() {
            for name in ["authorization", "x-api-key", "x-goog-api-key"] {
                headers.remove(name);
            }
        }
        let headers = crate::transport::request_headers(&self.extra_headers, headers);
        let body = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let request = self
            .client
            .as_ref()
            .map_err(String::clone)?
            .post(url)
            .headers(headers)
            .body(body);

        let attempts = self.retry_attempts.min(MAX_DECIDE_RETRY_ATTEMPTS);
        let response = send_with_retries(request, attempts, &self.transport)
            .await
            .map_err(|e| format!("Decisions API request failed: {e}"))?;

        let status = response.status();
        let idle = self.transport.idle_timeout();
        if !status.is_success() {
            // read bounded, repeated at most 4 KiB
            let (bytes, complete) = crate::transport::read_body_bounded(
                response,
                crate::transport::MAX_ERROR_BODY_BYTES,
                idle,
            )
            .await;
            let secrets = crate::transport::request_secrets(
                &self.base_url,
                &self.api_key,
                &self.extra_headers,
            );
            let error_text = crate::transport::error_text(&bytes, complete, &secrets);
            return Err(format!("Decisions API error ({status}): {error_text}"));
        }
        let max = crate::transport::MAX_DECISION_REPLY_BYTES;
        let (bytes, complete) = crate::transport::read_body_bounded(response, max, idle).await;
        if !complete {
            return Err(if bytes.len() >= max {
                format!("Decisions API reply is larger than {max} bytes")
            } else {
                "Failed to read Decisions API response bytes: the reply ended early or timed out"
                    .to_string()
            });
        }

        serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("Failed to parse Decisions API response JSON: {e}"))
    }
}

/// The answers of an OpenAI Decisions reply, one per question.
fn openai_answers(
    resp_val: &Value,
    questions: &[DecisionQuestion],
) -> Result<Vec<DecisionAnswer>, String> {
    let mut answers = Vec::new();
    if let Some(arr) = resp_val.get("answers").and_then(Value::as_array) {
        for item in arr {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let answer = item
                .get("probability")
                .or_else(|| item.get("choice"))
                .or_else(|| item.get("score"))
                .cloned()
                .or_else(|| {
                    (item.get("type").and_then(Value::as_str) == Some("refusal"))
                        .then(|| json!({"type":"refusal"}))
                })
                .unwrap_or(Value::Null);
            let confidence = item.get("confidence").and_then(Value::as_f64);
            let probabilities = item
                .get("probabilities")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| {
                            let key = value
                                .get("value")
                                .or_else(|| value.get("label"))?
                                .to_string();
                            let key = key.trim_matches('"').to_string();
                            Some((key, value.get("probability")?.as_f64()?))
                        })
                        .collect()
                });
            answers.push(DecisionAnswer {
                name,
                answer,
                confidence,
                probabilities,
            });
        }
    }

    if answers.len() != questions.len() {
        return Err(format!(
            "OpenAI Decisions API returned {} answers for {} questions",
            answers.len(),
            questions.len()
        ));
    }
    validate_answer_names(questions, &answers, "OpenAI")?;
    Ok(answers)
}

fn validate_questions(questions: &[DecisionQuestion]) -> Result<(), String> {
    if questions.is_empty() || questions.len() > 400 {
        return Err("Decision requests must contain between 1 and 400 questions".into());
    }
    let mut names = std::collections::HashSet::new();
    for question in questions {
        let name = question.name();
        if name.trim().is_empty() || !names.insert(name) {
            return Err("Decision question names must be non-empty and unique".into());
        }
        if question.instructions().trim().is_empty() {
            return Err(format!("Question '{name}' must include instructions"));
        }
        match question {
            DecisionQuestion::Choice { choices, .. } => {
                if !(2..=255).contains(&choices.len()) {
                    return Err(format!(
                        "Choice question '{name}' must have between 2 and 255 choices"
                    ));
                }
                let unique: std::collections::HashSet<_> = choices.iter().collect();
                if unique.len() != choices.len() {
                    return Err(format!("Choice question '{name}' must have unique choices"));
                }
            }
            DecisionQuestion::Score { levels, .. } => {
                if !(2..=10).contains(&levels.len()) {
                    return Err(format!(
                        "Score question '{name}' must have between 2 and 10 levels"
                    ));
                }
                let unique: std::collections::HashSet<_> = levels.iter().collect();
                if unique.len() != levels.len() {
                    return Err(format!("Score question '{name}' must have unique levels"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The answers a schema-bound reply gives: each question's own property, a boolean for a
/// predicate and one of the question's values for a choice or a score. The schema asks for this;
/// a reply that was not held to it (no `strict`, a model that ignores it) is checked here.
fn typed_answers(
    questions: &[DecisionQuestion],
    reply: &Value,
    provider: &str,
) -> Result<Vec<DecisionAnswer>, String> {
    questions
        .iter()
        .map(|question| {
            let name = question.name();
            let one_of = |answer: &Value, values: &[String]| {
                answer
                    .as_str()
                    .is_some_and(|answer| values.iter().any(|value| value == answer))
            };
            let answer = reply
                .get(name)
                .filter(|answer| match question {
                    DecisionQuestion::Predicate { .. } => answer.is_boolean(),
                    DecisionQuestion::Choice { choices, .. } => one_of(answer, choices),
                    DecisionQuestion::Score { levels, .. } => one_of(answer, levels),
                })
                .ok_or_else(|| format!("{provider} reply omitted or mistyped answer '{name}'"))?;
            Ok(DecisionAnswer {
                name: name.to_string(),
                answer: answer.clone(),
                confidence: None,
                probabilities: None,
            })
        })
        .collect()
}

fn validate_answer_names(
    questions: &[DecisionQuestion],
    answers: &[DecisionAnswer],
    provider: &str,
) -> Result<(), String> {
    let expected: std::collections::HashSet<_> =
        questions.iter().map(DecisionQuestion::name).collect();
    let actual: std::collections::HashSet<_> =
        answers.iter().map(|answer| answer.name.as_str()).collect();
    if actual.len() != answers.len()
        || actual != expected
        || answers.iter().any(|answer| answer.answer.is_null())
    {
        return Err(format!(
            "{provider} response has missing, duplicate, unexpected, or null answers"
        ));
    }
    Ok(())
}

/// The `model.decide` operation for a caller with no async context: it waits for
/// [`decide_from_args_async`] on a worker thread with its own runtime, so it is safe to call from
/// inside a running runtime too (a nested `block_on` on the caller's thread would panic).
pub fn decide_from_args(args: &Value) -> Result<Value, DecisionFailure> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("Failed to create async runtime: {e}"))?
                    .block_on(decide_from_args_reporting(args))
            })
            .join()
            .map_err(|_| "model.decide worker panicked".to_string())?
    })
}

/// The members of a `model.decide` request: what [`decide_from_args`] reads. A host that takes the
/// request from a client refuses any other (`ish-server`'s `POST /api/decide`).
pub const MODEL_DECIDE_MEMBERS: &[&str] = &[
    "provider",
    "model",
    "base_url",
    "api_key",
    "text",
    "questions",
    "timeout",
    "connect_timeout",
    "headers_timeout",
    "idle_timeout",
    "retry_attempts",
    "retry_backoff_base",
    "retry_backoff_max",
    "max_tokens",
    "temperature",
    "preserve_thinking",
    "images",
    "anthropic_version",
    "extra_headers",
];

/// The `model.decide` operation: build a [`DecisionsClient`] from the request
/// object, run the decision call and return the serialized [`DecisionResponse`].
/// It creates no runtime, so ish-core runs it on its shared one; [`decide_from_args`] is the
/// blocking form for the standalone `ish-server` binary.
pub async fn decide_from_args_async(args: &Value) -> Result<Value, String> {
    decide_from_args_reporting(args)
        .await
        .map_err(|failure| failure.message)
}

/// [`decide_from_args_async`] for a host that reports what a failed call was billed.
pub async fn decide_from_args_reporting(args: &Value) -> Result<Value, DecisionFailure> {
    // Anything but an object reads as every member unset, which would name the default provider and model.
    if !args.is_object() {
        return Err("model.decide requires an object of arguments"
            .to_string()
            .into());
    }
    let text = |name: &str| match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(format!("model.decide: {name} must be a string")),
    };
    let provider = text("provider")?.unwrap_or("openai");
    let model = text("model")?.unwrap_or("gpt-4o-mini");
    let (given_url, given_key) = (text("base_url")?, text("api_key")?);
    // An unset base_url or api_key is the provider's environment value, resolved as `model.generate` does.
    let (base_url, api_key) = match provider {
        "openai" | "gemini" | "anthropic" | "claude" => {
            let canonical = if provider == "claude" {
                "anthropic"
            } else {
                provider
            };
            let (base_url, api_key) =
                crate::config::resolve_endpoint(canonical, given_url, given_key);
            (Some(base_url), api_key)
        }
        _ => (
            given_url.map(str::to_string),
            given_key.unwrap_or("").to_string(),
        ),
    };
    let input = args
        .get("text")
        .and_then(Value::as_str)
        .ok_or("model.decide requires a 'text' string")?;
    let raw_questions = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or("model.decide requires a 'questions' array")?;

    let questions: Vec<DecisionQuestion> =
        serde_json::from_value(Value::Array(raw_questions.clone()))
            .map_err(|e| format!("Invalid decision questions schema: {e}"))?;

    let mut client =
        DecisionsClient::new(provider.to_string(), model.to_string(), base_url, api_key);
    client.transport = TransportOptions::from_config(args)?;
    // the same rules as a model configuration's fields, and model.decide's own upper bounds
    let timeout = crate::config::optional_timeout(args)?;
    check_decide_bounds(args)?;
    client.client = client.transport.client();
    if let Some(seconds) = timeout {
        client.timeout = std::time::Duration::from_secs_f64(seconds.max(0.1));
    }
    if let Some(attempts) = crate::config::optional_retry_attempts(args)? {
        client.retry_attempts = attempts;
    }
    match args.get("max_tokens") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let tokens = value
                .as_u64()
                .filter(|v| *v >= 1 && *v <= u32::MAX as u64)
                .ok_or("ModelConfigurationError: max_tokens must be a positive 32-bit integer")?;
            client.max_tokens = tokens as u32;
        }
    }
    if let Some(temperature) = crate::config::optional_temperature(args)? {
        client.temperature = Some(temperature);
    }
    match args.get("anthropic_version") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let version = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("ModelConfigurationError: anthropic_version must be a non-empty string")?;
            client.anthropic_version = version.to_string();
        }
    }
    // the same parser (and refusals) as a model configuration's extra_headers
    client.extra_headers = crate::transport::parse_gateway_headers(args.get("extra_headers"))?;
    let resp = client
        .decide(input, &questions)
        .await
        .map_err(|message| DecisionFailure {
            message,
            billed: *client
                .billed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        })?;
    Ok(serde_json::to_value(resp).map_err(|e| e.to_string())?)
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    #[test]
    fn validates_documented_decisions_api_limits() {
        let q = |name: String| DecisionQuestion::Predicate {
            name,
            instructions: "classify".into(),
        };
        assert!(validate_questions(&[q("one".into())]).is_ok());
        assert!(
            validate_questions(&(0..400).map(|i| q(format!("q{i}"))).collect::<Vec<_>>()).is_ok()
        );
        assert!(
            validate_questions(&(0..401).map(|i| q(format!("q{i}"))).collect::<Vec<_>>()).is_err()
        );
        assert!(validate_questions(&[DecisionQuestion::Choice {
            name: "pick".into(),
            instructions: "pick".into(),
            choices: vec!["a".into(), "a".into()]
        }])
        .is_err());
        assert!(validate_questions(&[DecisionQuestion::Score {
            name: "rate".into(),
            instructions: "rate".into(),
            levels: vec!["a".into(); 11]
        }])
        .is_err());
    }

    #[test]
    fn openai_refusal_answer_is_preserved_as_a_non_null_marker() {
        let questions = [DecisionQuestion::Predicate {
            name: "safe".into(),
            instructions: "classify".into(),
        }];
        let reply = json!({"answers": [{"name":"safe","type":"refusal"}]});
        let answers = openai_answers(&reply, &questions).unwrap();
        assert_eq!(answers[0].answer, json!({"type":"refusal"}));
    }
}
