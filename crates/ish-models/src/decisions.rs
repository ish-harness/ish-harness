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
}

#[derive(Debug, Clone)]
pub struct DecisionsClient {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub timeout: Duration,
    pub retry_attempts: u32,
    pub max_tokens: u32,
    /// Sent only when the caller sets one, on every provider path.
    pub temperature: Option<f64>,
    pub anthropic_version: String,
    pub extra_headers: HeaderMap,
    pub client: Client,
    /// Connect timeout and retry backoff settings (`model.decide` fields).
    pub transport: TransportOptions,
}

impl DecisionsClient {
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
        let start = std::time::Instant::now();
        match self.provider.as_str() {
            "gemini" => self.decide_gemini(input, questions, start).await,
            "anthropic" | "claude" => self.decide_anthropic(input, questions, start).await,
            "jev" => self.decide_jev(input, questions, start).await,
            "openai" => self.decide_openai(input, questions, start).await,
            other => Err(format!("Unsupported Decisions API provider '{other}'")),
        }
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
            .and_then(Value::as_u64)
            .unwrap_or(0);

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
                let probabilities =
                    item.get("probabilities")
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
        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "openai".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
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
            self.model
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
        let output_tokens = resp_val
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let output_text = resp_val
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(Value::as_str)
            .ok_or("Gemini generateContent returned no structured text")?;
        let output: Value = serde_json::from_str(output_text)
            .map_err(|e| format!("Gemini returned invalid structured JSON: {e}"))?;
        let mut answers = Vec::new();
        for question in questions {
            let name = question.name();
            let answer = output
                .get(name)
                .cloned()
                .ok_or_else(|| format!("Gemini response omitted answer '{name}'"))?;
            answers.push(DecisionAnswer {
                name: name.to_string(),
                answer,
                confidence: None,
                probabilities: None,
            });
        }
        validate_answer_names(questions, &answers, "Gemini")?;

        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "gemini".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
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
                    let probabilities =
                        val.get("probabilities")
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
        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "jev".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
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

        let tool_definition = json!({
            "name": "submit_decisions",
            "description": "Submit structured evaluations for all defined decision questions.",
            "input_schema": {
                "type": "object",
                "properties": properties,
                "required": required_names
            }
        });

        let mut req_body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "tools": [tool_definition],
            "tool_choice": {"type": "tool", "name": "submit_decisions"},
            "messages": [
                {
                    "role": "user",
                    "content": format!("Evaluate the following input evidence and submit decisions:\n\n{}", input)
                }
            ]
        });
        if let Some(temperature) = self.temperature {
            req_body["temperature"] = json!(temperature);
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

        let resp_val = self.send_json(&url, headers, &req_body).await?;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        let input_tokens = resp_val
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = resp_val
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let mut answers = Vec::new();
        // Parse tool use arguments from content blocks
        if let Some(content_blocks) = resp_val.get("content").and_then(Value::as_array) {
            for block in content_blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("name").and_then(Value::as_str) == Some("submit_decisions")
                {
                    if let Some(input_obj) = block.get("input").and_then(Value::as_object) {
                        for q in questions {
                            let q_name = q.name();
                            let answer_val = input_obj.get(q_name).cloned().unwrap_or(Value::Null);
                            answers.push(DecisionAnswer {
                                name: q_name.to_string(),
                                answer: answer_val,
                                confidence: None,
                                probabilities: None,
                            });
                        }
                    }
                }
            }
        }

        if answers.len() != questions.len() {
            return Err(format!(
                "Anthropic API returned {} answers for {} questions",
                answers.len(),
                questions.len()
            ));
        }

        Ok(DecisionResponse {
            model: self.model.clone(),
            provider: "anthropic".to_string(),
            answers,
            input_tokens,
            output_tokens,
            duration_ms,
        })
    }

    async fn send_json(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: &Value,
    ) -> Result<Value, String> {
        for (name, value) in &self.extra_headers {
            headers.insert(name.clone(), value.clone());
        }
        let request = self
            .client
            .post(url)
            .headers(headers)
            .json(body)
            .timeout(self.timeout);

        let response = send_with_retries(request, self.retry_attempts, &self.transport)
            .await
            .map_err(|e| format!("Decisions API request failed: {e}"))?;

        let status = response.status();
        let bytes = response.bytes().await.map_err(|e| {
            format!(
                "Failed to read Decisions API response bytes: {}",
                crate::transport::transport_error_text(&e)
            )
        })?;

        if !status.is_success() {
            let error_text = String::from_utf8_lossy(&bytes);
            return Err(format!("Decisions API error ({status}): {error_text}"));
        }

        serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("Failed to parse Decisions API response JSON: {e}"))
    }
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
pub fn decide_from_args(args: &Value) -> Result<Value, String> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("Failed to create async runtime: {e}"))?
                    .block_on(decide_from_args_async(args))
            })
            .join()
            .map_err(|_| "model.decide worker panicked".to_string())?
    })
}

/// The `model.decide` operation: build a [`DecisionsClient`] from the request
/// object, run the decision call and return the serialized [`DecisionResponse`].
/// It creates no runtime, so ish-core runs it on its shared one; [`decide_from_args`] is the
/// blocking form for the standalone `ish-server` binary.
pub async fn decide_from_args_async(args: &Value) -> Result<Value, String> {
    let provider = args
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai");
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gpt-4o-mini");
    // An unset base_url or api_key is the provider's environment value, resolved as `model.generate` does.
    let (base_url, api_key) = match provider {
        "openai" | "gemini" | "anthropic" | "claude" => {
            let canonical = if provider == "claude" {
                "anthropic"
            } else {
                provider
            };
            let (base_url, api_key) = crate::config::resolve_endpoint(
                canonical,
                args.get("base_url").and_then(Value::as_str),
                args.get("api_key").and_then(Value::as_str),
            );
            (Some(base_url), api_key)
        }
        _ => (
            args.get("base_url")
                .and_then(Value::as_str)
                .map(str::to_string),
            args.get("api_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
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
    client.client = client.transport.client();
    if let Some(seconds) = args.get("timeout").and_then(Value::as_f64) {
        let seconds = if seconds.is_finite() {
            seconds.clamp(0.1, 86_400.0)
        } else {
            60.0
        };
        client.timeout = std::time::Duration::from_secs_f64(seconds);
    }
    client.retry_attempts = match args.get("retry_attempts") {
        None | Some(Value::Null) => client.retry_attempts,
        Some(serde_json::Value::Number(value)) if value.is_f64() => {
            return Err("ModelConfigurationError: retry_attempts must be an integer".into());
        }
        Some(value) => value
            .as_u64()
            .unwrap_or(client.retry_attempts as u64)
            .min(10) as u32,
    };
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
    match args.get("temperature") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let temp = value
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or("ModelConfigurationError: temperature must be finite")?;
            client.temperature = Some(temp);
        }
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
    match args.get("extra_headers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(entries)) => {
            for (raw_name, raw_value) in entries {
                let value_str = raw_value.as_str().ok_or_else(|| {
                    format!("ModelConfigurationError: extra_headers['{raw_name}'] must be a string")
                })?;
                let header_name = reqwest::header::HeaderName::from_bytes(raw_name.as_bytes())
                    .map_err(|e| {
                        format!("ModelConfigurationError: invalid header name '{raw_name}': {e}")
                    })?;
                let header_value =
                    reqwest::header::HeaderValue::from_str(value_str).map_err(|e| {
                        format!(
                            "ModelConfigurationError: invalid header value for '{raw_name}': {e}"
                        )
                    })?;
                client.extra_headers.insert(header_name, header_value);
            }
        }
        Some(_) => {
            return Err("ModelConfigurationError: extra_headers must be a JSON object".into());
        }
    }
    let resp = client.decide(input, &questions).await?;
    serde_json::to_value(resp).map_err(|e| e.to_string())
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
        let item = json!({"name":"safe","type":"refusal"});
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
        assert_eq!(answer, json!({"type":"refusal"}));
    }
}
