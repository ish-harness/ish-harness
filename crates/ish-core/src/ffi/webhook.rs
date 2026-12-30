//! The approval webhook of both HTTP servers: a POST, in the background, to a URL whose address is
//! checked and pinned, as is every redirect. A limit of the process says how many are under way.
//! A server looks the name up in the background too, within the webhook's timeout; only the
//! operation `server.notify_webhook` answers once the address was checked.

use super::{invalid_argument, shared_ffi_runtime, ssrf};
use ish_data_plane::events::{kind, CoreEvent};
use ish_data_plane::masking::SecretMasker;
use ish_engine::session::RequestNotice;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::time::Instant;
use tracing::instrument::WithSubscriber as _;

/// Default of the process-level in-flight limit (`server.configure_webhooks`).
const DEFAULT_MAX_IN_FLIGHT: usize = 16;
const MAX_REDIRECTS: usize = 5;
/// How many webhooks may be in flight, and how many are.
struct Limit {
    max: AtomicUsize,
    in_flight: AtomicUsize,
}

/// The process's one limit.
static PROCESS: Limit = Limit {
    max: AtomicUsize::new(DEFAULT_MAX_IN_FLIGHT),
    in_flight: AtomicUsize::new(0),
};

/// One webhook in flight, from its name lookup on; dropping it frees its slot.
struct Permit(&'static Limit);

impl Permit {
    /// A slot under the current limit, or None when the limit is reached (the webhook is refused).
    fn acquire(limit: &'static Limit) -> Option<Self> {
        limit
            .in_flight
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current < limit.max.load(Ordering::SeqCst)).then_some(current + 1)
            })
            .ok()
            .map(|_| Self(limit))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn timeout_seconds(seconds: Option<f64>) -> Result<f64, String> {
    let seconds = seconds.unwrap_or(5.0);
    if !seconds.is_finite() {
        return Err(crate::ffi::invalid_argument(
            "server.notify_webhook timeout_seconds must be a finite number",
        ));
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
    limit: &'static Limit,
}

/// A webhook that may be sent: its slot under the limit, and its checked target.
pub(super) struct Admitted {
    permit: Permit,
    target: ssrf::ValidatedHttpTarget,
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
            limit: &PROCESS,
        })
    }

    /// Takes a slot, then looks the name up and checks its addresses (this blocks), so that no more
    /// lookups than webhooks wait at once. `Ok(None)`: none is free. A URL that no name has to be
    /// looked up for is judged first: it is refused whether or not a slot is free.
    pub(super) fn admit(&self) -> Result<Option<Admitted>, String> {
        let known = match ssrf::looks_a_name_up(&self.url) {
            true => None,
            false => Some(self.check()?),
        };
        let Some(permit) = Permit::acquire(self.limit) else {
            return Ok(None);
        };
        let target = match known {
            Some(target) => target,
            None => self.check()?,
        };
        Ok(Some(Admitted { permit, target }))
    }

    /// Whether the URL is one webhooks may go to now (its name is looked up: this blocks).
    pub(super) fn check(&self) -> Result<ssrf::ValidatedHttpTarget, String> {
        ssrf::validate_target(self.url.clone(), self.allow_private_hosts)
    }

    fn client(
        &self,
        target: &ssrf::ValidatedHttpTarget,
        timeout: Duration,
    ) -> Result<reqwest::Client, String> {
        ssrf::pin_builder(
            ish_models::transport::client_builder()?
                .timeout(timeout)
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

    /// Posts `payload` in the background.
    pub(super) fn post(&self, admitted: Admitted, payload: Value) -> Result<(), String> {
        let Admitted { permit, target } = admitted;
        let client = self.client(&target, self.timeout)?;
        let hook = self.clone();
        shared_ffi_runtime().spawn(async move {
            if let Err(message) = hook.deliver(permit, target, client, &payload).await {
                report(&message);
            }
        });
        Ok(())
    }

    /// Looks the name up, checks its addresses and posts `payload`, all in the background and
    /// within the timeout: the caller waits for none of it. A webhook that is not sent is logged.
    fn send(self, permit: Permit, payload: Value) {
        let work = async move {
            if let Err(message) = self.look_up_and_post(permit, &payload).await {
                report(&message);
            }
        };
        shared_ffi_runtime().spawn(work.with_current_subscriber());
    }

    async fn look_up_and_post(&self, permit: Permit, payload: &Value) -> Result<(), String> {
        let deadline = Instant::now() + self.timeout;
        let hook = self.clone();
        let (permit, target) = look_up(permit, deadline, move || {
            hook.check()
                .map_err(|error| format!("target rejected: {error}"))
        })
        .await?;
        // the one checked lookup: the client is pinned to its addresses
        let client = self.client(&target, deadline.saturating_duration_since(Instant::now()))?;
        self.deliver(permit, target, client, payload).await
    }

    /// Posts, following redirects; each one is looked up, checked and posted to within the
    /// timeout. A request that fails is not reported.
    async fn deliver(
        &self,
        mut permit: Permit,
        mut target: ssrf::ValidatedHttpTarget,
        mut client: reqwest::Client,
        payload: &Value,
    ) -> Result<(), String> {
        for redirect_count in 0..=self.max_redirects {
            let Ok(response) = client.post(target.url.clone()).json(payload).send().await else {
                return Ok(());
            };
            if !response.status().is_redirection() || redirect_count == self.max_redirects {
                return Ok(());
            }
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
            else {
                return Ok(());
            };
            let source = target.url.clone();
            let status = response.status();
            let allow_private_hosts = self.allow_private_hosts;
            let deadline = Instant::now() + self.timeout;
            (permit, target) = look_up(permit, deadline, move || {
                ssrf::validate_redirect(&source, status, &location, allow_private_hosts)
                    .map_err(|error| format!("redirect target rejected: {error}"))
            })
            .await?;
            client = self.client(&target, deadline.saturating_duration_since(Instant::now()))?;
        }
        Ok(())
    }
}

/// The message names the webhook's host or address: for the log, not for a client.
fn report(message: &str) {
    crate::warnings::ish_warn!("approval webhook not sent: {message}");
}

/// Runs `check`, which looks a name up, off the runtime's threads and gives it until `deadline`.
/// The slot comes back with the answer: a lookup that was given up keeps it until it returns, so
/// that no more lookups than webhooks wait at once.
async fn look_up(
    permit: Permit,
    deadline: Instant,
    check: impl FnOnce() -> Result<ssrf::ValidatedHttpTarget, String> + Send + 'static,
) -> Result<(Permit, ssrf::ValidatedHttpTarget), String> {
    let lookup = tokio::task::spawn_blocking(move || {
        let checked = check();
        (permit, checked)
    });
    let (permit, checked) = tokio::time::timeout_at(deadline, lookup)
        .await
        .map_err(|_| "the name lookup did not end in time".to_string())?
        .map_err(|_| "DNS validation worker failed".to_string())?;
    Ok((permit, checked?))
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
            PROCESS.max.store(max as usize, Ordering::SeqCst);
        }
    }
    Ok(json!({
        "max_in_flight": PROCESS.max.load(Ordering::SeqCst),
        "in_flight": PROCESS.in_flight.load(Ordering::SeqCst),
    }))
}

/// The webhook of one `server.notify_webhook` call, what it posts and where an approval goes.
struct Notice {
    hook: Webhook,
    payload: Value,
    resume_url: Value,
}

/// Reads the arguments of `server.notify_webhook`; no name is looked up.
fn notice(args: &Value) -> Result<Notice, String> {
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
    let plan_args = json!({
        "snapshot_id": args.get("snapshot_id"), "reason": args.get("reason"),
        "action": args.get("action"),
        "public_base_url": crate::http_server::webhook_approval_base(args),
    });
    let planned = crate::http_server::response_plan("approval_required", &plan_args)?;
    let body = &planned["data"];
    Ok(Notice {
        hook,
        payload: json!({
            "event": "approval_required",
            "snapshot_id": body.get("snapshot_id"),
            "reason": body.get("reason"),
            "action": body.get("action"),
            "resume_url": body.get("resume_url"),
        }),
        resume_url: json!(body.get("resume_url")),
    })
}

fn saturated() -> Value {
    json!({"accepted": false, "reason": "saturated"})
}

/// `server.notify_webhook`: the approval of a paused run.
pub(super) fn notify(args: &Value) -> Result<Value, String> {
    let Notice {
        hook,
        payload,
        resume_url,
    } = notice(args)?;
    let Some(admitted) = hook.admit().map_err(|error| {
        invalid_argument(format!("server.notify_webhook target rejected: {error}"))
    })?
    else {
        return Ok(saturated());
    };
    hook.post(admitted, payload)
        .map_err(|error| format!("server.notify_webhook {error}"))?;
    Ok(json!({"accepted": true, "resume_url": resume_url}))
}

/// [`notify`] for the server's own request: the name is looked up in the background, so the
/// answer to the request does not wait for it, and a target that is refused is logged there.
pub(super) fn notify_in_background(args: &Value) -> Result<Value, String> {
    let Notice {
        hook,
        payload,
        resume_url,
    } = notice(args)?;
    let Some(permit) = Permit::acquire(hook.limit) else {
        return Ok(saturated());
    };
    hook.send(permit, payload);
    Ok(json!({"accepted": true, "resume_url": resume_url}))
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
            // Dropped when the limit is reached: taken here, so that slow lookups do not pile up.
            let Some(permit) = Permit::acquire(hook.limit) else {
                return;
            };
            let hook = hook.clone();
            // The name is looked up again for each webhook, off the turn's task.
            hook.send(permit, payload);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_url_that_needs_no_lookup_is_refused_while_no_slot_is_free() {
        static NONE: Limit = Limit {
            max: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
        };
        let admit = |url: &str, allow_private: bool| {
            let mut hook = Webhook::new(url, 1.0, 0, allow_private).unwrap();
            hook.limit = &NONE;
            hook.admit().map(|admitted| admitted.is_some())
        };
        for url in [
            "http://127.0.0.1:8080/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]:8080/hook",
        ] {
            let error = admit(url, false).unwrap_err();
            assert!(error.contains("non-public address"), "{url}: {error}");
            assert_eq!(admit(url, true), Ok(false), "{url}");
        }
        for url in ["file:///tmp/hook", "ftp://example.test/hook"] {
            assert!(admit(url, false).is_err(), "{url}");
        }
        // A name is not looked up without a slot: the answer is that none is free.
        assert_eq!(
            admit("http://unknown.webhook.invalid/hook", false),
            Ok(false)
        );
    }

    #[test]
    fn no_name_is_looked_up_while_no_slot_is_free() {
        static FULL: Limit = Limit {
            max: AtomicUsize::new(1),
            in_flight: AtomicUsize::new(0),
        };
        // A name that stands for a private address: the check refuses it, and the lookups are counted.
        static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
        ssrf::test_names::name("private.webhook.invalid", |port| {
            LOOKUPS.fetch_add(1, Ordering::SeqCst);
            vec![std::net::SocketAddr::new([127, 0, 0, 1].into(), port)]
        });
        let mut hook =
            Webhook::new("http://private.webhook.invalid:9/hook", 1.0, 0, false).unwrap();
        hook.limit = &FULL;
        let taken = Permit::acquire(&FULL).unwrap();
        assert!(matches!(hook.admit(), Ok(None)));
        assert_eq!(LOOKUPS.load(Ordering::SeqCst), 0);
        drop(taken);
        assert!(hook.admit().is_err());
        assert_eq!(LOOKUPS.load(Ordering::SeqCst), 1);
        assert_eq!(FULL.in_flight.load(Ordering::SeqCst), 0);
    }

    fn logged(log: &crate::ffi::log_capture::Warnings, part: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !log.fields().iter().any(|field| field.contains(part)) {
            assert!(
                std::time::Instant::now() < deadline,
                "no {part:?} in {:?}",
                log.fields()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A name that turns out to stand for a private address is logged, not posted to.
    #[test]
    fn a_target_refused_in_the_background_is_logged_and_not_posted_to() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        ssrf::test_names::name("inside.webhook.invalid", |port| {
            vec![std::net::SocketAddr::new([127, 0, 0, 1].into(), port)]
        });
        let log = crate::ffi::log_capture::Warnings::default();
        let answer = tracing::subscriber::with_default(log.clone(), || {
            notify_in_background(&json!({
                "url": format!("http://inside.webhook.invalid:{port}/hook"),
                "snapshot_id": "s1",
            }))
        });
        assert_eq!(answer.unwrap()["accepted"], true);
        logged(
            &log,
            "approval webhook not sent: target rejected: URL host 'inside.webhook.invalid' \
             resolves to a non-public address (127.0.0.1)",
        );
        assert!(
            listener.accept().is_err(),
            "the refused target was posted to"
        );
    }

    /// A lookup that outlasts the webhook's timeout is given up and logged. Its slot stays taken
    /// until the lookup returns, so that no more lookups than webhooks wait at once.
    #[test]
    fn a_lookup_past_the_timeout_is_given_up_and_keeps_its_slot_until_it_ends() {
        static ONE: Limit = Limit {
            max: AtomicUsize::new(1),
            in_flight: AtomicUsize::new(0),
        };
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        ssrf::test_names::name("slow.webhook.invalid", move |port| {
            let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(20));
            vec![std::net::SocketAddr::new([127, 0, 0, 1].into(), port)]
        });
        let mut hook = Webhook::new("http://slow.webhook.invalid:9/hook", 0.1, 0, true).unwrap();
        hook.limit = &ONE;
        let log = crate::ffi::log_capture::Warnings::default();
        let permit = Permit::acquire(&ONE).unwrap();
        tracing::subscriber::with_default(log.clone(), || hook.send(permit, json!({})));
        logged(
            &log,
            "approval webhook not sent: the name lookup did not end in time",
        );
        assert_eq!(ONE.in_flight.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while ONE.in_flight.load(Ordering::SeqCst) != 0 {
            assert!(std::time::Instant::now() < deadline, "the slot was kept");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
