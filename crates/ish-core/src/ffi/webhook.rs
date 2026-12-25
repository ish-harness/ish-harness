//! The approval webhook of both HTTP servers: a POST, in the background, to a URL whose address is
//! checked and pinned, as is every redirect. At most [`MAX_IN_FLIGHT`] are under way in the process.

use super::{invalid_argument, shared_ffi_runtime, ssrf};
use ish_data_plane::events::{kind, CoreEvent};
use ish_data_plane::masking::SecretMasker;
use ish_engine::session::RequestNotice;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Default of the process-level in-flight limit (`server.configure_webhooks`).
const DEFAULT_MAX_IN_FLIGHT: usize = 16;
const MAX_REDIRECTS: usize = 5;
static MAX_IN_FLIGHT: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_IN_FLIGHT);
/// The webhooks in flight now.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// One webhook in flight; dropping it frees its slot.
struct Permit;

impl Permit {
    /// A slot under the current limit, or None when the limit is reached (the webhook is refused).
    fn acquire() -> Option<Self> {
        IN_FLIGHT
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current < MAX_IN_FLIGHT.load(Ordering::SeqCst)).then_some(current + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn timeout_seconds(seconds: Option<f64>) -> Result<f64, String> {
    let seconds = seconds.unwrap_or(5.0);
    if !seconds.is_finite() {
        return Err("server.notify_webhook timeout_seconds must be a finite number".into());
    }
    Ok(seconds.clamp(0.1, 30.0))
}

/// Where webhooks go, and how. Its URL can hold a credential (a user, a query): it is in no error.
#[derive(Clone)]
pub(super) struct Webhook {
    url: reqwest::Url,
    timeout: Duration,
    max_redirects: usize,
    allow_private_hosts: bool,
}

/// `max_redirects` of a webhook: `None` is refused (over the most).
pub(super) fn max_redirects(value: Option<u64>) -> Option<usize> {
    match value {
        None => Some(MAX_REDIRECTS),
        Some(count) => usize::try_from(count)
            .ok()
            .filter(|count| *count <= MAX_REDIRECTS),
    }
}

impl Webhook {
    pub(super) fn new(
        url: &str,
        timeout: f64,
        max_redirects: usize,
        allow_private_hosts: bool,
    ) -> Result<Self, String> {
        Ok(Self {
            url: reqwest::Url::parse(url).map_err(|error| format!("URL is invalid: {error}"))?,
            timeout: Duration::from_secs_f64(timeout),
            max_redirects,
            allow_private_hosts,
        })
    }

    /// Whether the URL is one webhooks may go to now (its name is looked up: this blocks).
    pub(super) fn check(&self) -> Result<ssrf::ValidatedHttpTarget, String> {
        ssrf::validate_target(self.url.clone(), self.allow_private_hosts)
    }

    fn client(&self, target: &ssrf::ValidatedHttpTarget) -> Result<reqwest::Client, String> {
        ssrf::pin_builder(
            ish_models::transport::client_builder()?
                .timeout(self.timeout)
                .redirect(reqwest::redirect::Policy::none()),
            target,
        )
        .build()
        .map_err(|error| {
            format!(
                "client error: {}",
                ish_data_plane::http_wire::error_chain_text(&error)
            )
        })
    }

    /// Posts `payload` to the checked `target` in the background. `Ok(false)`: too many are under way,
    /// and this one is not sent.
    pub(super) fn post(
        &self,
        target: ssrf::ValidatedHttpTarget,
        payload: Value,
    ) -> Result<bool, String> {
        let client = self.client(&target)?;
        let Some(permit) = Permit::acquire() else {
            return Ok(false);
        };
        let hook = self.clone();
        shared_ffi_runtime().spawn(async move {
            let _permit = permit;
            hook.deliver(target, client, &payload).await;
        });
        Ok(true)
    }

    async fn deliver(
        &self,
        mut target: ssrf::ValidatedHttpTarget,
        mut client: reqwest::Client,
        payload: &Value,
    ) {
        for redirect_count in 0..=self.max_redirects {
            let Ok(response) = client.post(target.url.clone()).json(payload).send().await else {
                return;
            };
            if !response.status().is_redirection() || redirect_count == self.max_redirects {
                return;
            }
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
            else {
                return;
            };
            let source = target.url.clone();
            let status = response.status();
            let allow_private_hosts = self.allow_private_hosts;
            let next = tokio::task::spawn_blocking(move || {
                ssrf::validate_redirect(&source, status, &location, allow_private_hosts)
            })
            .await
            .unwrap_or_else(|_| Err("redirect DNS validation worker failed".into()));
            let Ok(next_target) = next else { return };
            let Ok(next_client) = self.client(&next_target) else {
                return;
            };
            target = next_target;
            client = next_client;
        }
    }
}

/// `server.configure_webhooks`: a process-level setting, how many webhooks may be in flight at once.
pub(super) fn configure(args: &Value) -> Result<Value, String> {
    match args.get("max_in_flight") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let max = value
                .as_u64()
                .filter(|max| (1..=4096).contains(max))
                .ok_or_else(|| {
                    invalid_argument("max_in_flight must be an integer between 1 and 4096")
                })?;
            MAX_IN_FLIGHT.store(max as usize, Ordering::SeqCst);
        }
    }
    Ok(json!({
        "max_in_flight": MAX_IN_FLIGHT.load(Ordering::SeqCst),
        "in_flight": IN_FLIGHT.load(Ordering::SeqCst),
    }))
}

/// `server.notify_webhook`: the approval of a paused run.
pub(super) fn notify(args: &Value) -> Result<Value, String> {
    let refused = |error: &str| invalid_argument(format!("server.notify_webhook {error}"));
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| refused("requires url"))?;
    let allow_private_hosts = match args.get("allow_private_hosts") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_argument("allow_private_hosts must be a boolean")),
    };
    let timeout = timeout_seconds(args.get("timeout_seconds").and_then(Value::as_f64))?;
    let max_redirects = max_redirects(args.get("max_redirects").and_then(Value::as_u64))
        .ok_or_else(|| {
            refused(&format!(
                "max_redirects must be between 0 and {MAX_REDIRECTS}"
            ))
        })?;
    let hook = Webhook::new(url, timeout, max_redirects, allow_private_hosts)
        .map_err(|error| refused(&error))?;
    let target = hook
        .check()
        .map_err(|error| refused(&format!("target rejected: {error}")))?;
    let plan_args = json!({
        "snapshot_id": args.get("snapshot_id"), "reason": args.get("reason"),
        "action": args.get("action"),
        "public_base_url": crate::http_server::webhook_approval_base(args),
    });
    let planned = crate::http_server::response_plan("approval_required", &plan_args)?;
    let body = &planned["data"];
    let sent = hook
        .post(
            target,
            json!({
                "event": "approval_required",
                "snapshot_id": body.get("snapshot_id"),
                "reason": body.get("reason"),
                "action": body.get("action"),
                "resume_url": body.get("resume_url"),
            }),
        )
        .map_err(|error| format!("server.notify_webhook {error}"))?;
    if !sent {
        return Ok(json!({"accepted": false, "reason": "saturated"}));
    }
    Ok(json!({"accepted": true, "resume_url": body.get("resume_url")}))
}

/// The webhook options of `serve_http`.
#[derive(Default)]
pub(super) struct PermissionWebhook {
    url: Option<String>,
    timeout: Option<f64>,
    max_redirects: Option<u64>,
    allow_private: bool,
    public_base_url: Option<String>,
}

impl PermissionWebhook {
    /// Takes the (non-null) option `key`; `false` when it is none of these.
    pub(super) fn set(&mut self, key: &str, value: &Value) -> Result<bool, String> {
        let wrong = |what: &str| invalid_argument(format!("{key} must be {what}"));
        let text = || value.as_str().ok_or_else(|| wrong("a string"));
        match key {
            "webhook_url" => self.url = Some(text()?.to_string()).filter(|url| !url.is_empty()),
            "public_base_url" => {
                let base = text()?.trim_end_matches('/').to_string();
                self.public_base_url = Some(base).filter(|base| !base.is_empty());
            }
            "webhook_timeout_seconds" => {
                self.timeout = Some(value.as_f64().ok_or_else(|| wrong("a number"))?)
            }
            "webhook_max_redirects" => {
                let count = value.as_u64().filter(|n| max_redirects(Some(*n)).is_some());
                self.max_redirects = Some(
                    count.ok_or_else(|| wrong(&format!("an integer from 0 to {MAX_REDIRECTS}")))?,
                )
            }
            "allow_private_webhooks" => {
                self.allow_private = value.as_bool().ok_or_else(|| wrong("a boolean"))?
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The notice of the server, `None` without a URL. A URL no webhook could go to is refused here, not
    /// at the first permission that waits for an answer.
    pub(super) fn notice(self) -> Result<Option<ServerNotice>, String> {
        let Some(url) = &self.url else {
            return Ok(None);
        };
        let hook = Webhook::new(
            url,
            timeout_seconds(self.timeout)?,
            max_redirects(self.max_redirects).unwrap_or(MAX_REDIRECTS),
            self.allow_private,
        )
        .map_err(|error| invalid_argument(format!("webhook_url: {error}")))?;
        hook.check()
            .map_err(|error| invalid_argument(format!("webhook_url: target rejected: {error}")))?;
        let base = OnceLock::new();
        if let Some(public) = self.public_base_url {
            let _ = base.set(public);
        }
        Ok(Some(ServerNotice {
            hook,
            base: Arc::new(base),
        }))
    }
}

/// Posts each permission, question and plan that waits for the user on one session server.
pub(super) struct ServerNotice {
    hook: Webhook,
    /// Where clients reach the server.
    base: Arc<OnceLock<String>>,
}

impl ServerNotice {
    /// The server's own address, used unless `public_base_url` names another.
    pub(super) fn serve_at(&self, url: &str) {
        let _ = self.base.set(url.to_string());
    }

    pub(super) fn sender(&self) -> Arc<RequestNotice> {
        let (hook, base) = (self.hook.clone(), self.base.clone());
        Arc::new(move |event: &CoreEvent| {
            let base = base.get().map(String::as_str).unwrap_or_default();
            let payload = request_payload(event, base);
            let hook = hook.clone();
            // The name is looked up again for each webhook, off the turn's task.
            shared_ffi_runtime().spawn_blocking(move || {
                if let Ok(target) = hook.check() {
                    let _ = hook.post(target, payload);
                }
            });
        })
    }
}

/// The body of the webhook of a request for the user: the event's members, secrets masked, its session
/// and where the answer goes.
fn request_payload(event: &CoreEvent, base: &str) -> Value {
    let mut payload = event.payload.clone();
    mask_text(&mut payload, &SecretMasker::default());
    let id = event.payload_str("request_id").unwrap_or_default();
    let segment = crate::http_server::encode_path_segment;
    let (session, request) = (segment(&event.session_id), segment(id));
    let route = match event.kind.as_str() {
        kind::QUESTION_REQUESTED => "questions",
        kind::PLAN_PRESENTED => "plans",
        _ => "permissions",
    };
    payload["event"] = json!(event.kind);
    payload["session_id"] = json!(event.session_id);
    payload["resume_url"] = json!(format!("{base}/api/sessions/{session}/{route}/{request}"));
    payload
}

fn mask_text(value: &mut Value, masker: &SecretMasker) {
    match value {
        Value::String(text) => *text = masker.mask(text),
        Value::Array(items) => items.iter_mut().for_each(|item| mask_text(item, masker)),
        Value::Object(members) => {
            ish_data_plane::redact::mask_names(members, &|name| masker.mask(name));
            members
                .values_mut()
                .for_each(|member| mask_text(member, masker));
        }
        _ => {}
    }
}
