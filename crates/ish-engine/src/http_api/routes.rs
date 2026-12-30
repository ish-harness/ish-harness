//! The routes that are one session operation each: where a request goes, and how its path, query
//! and body become the members of the operation. A server's rules for its clients are asked here.

use super::{bad, object_body, ok, query_pairs, ApiReply, ApiRequest, ClientLimits, SessionApi};
use crate::request_members::unknown_option;
use crate::session::{call_from, call_host, reads_record};
use ish_data_plane::events::UiError;
use serde_json::{json, Map, Value};

/// How a query member is read.
#[derive(Clone, Copy)]
enum Kind {
    Text,
    Number,
    /// A whole number, also below 0.
    Signed,
    Flag,
}

/// Where the members come from that are not in the path.
enum Input {
    Nothing,
    Query(&'static [(&'static str, Kind)]),
    Body,
    /// A body that may be left out.
    OptionalBody,
}

struct Route {
    method: &'static str,
    /// The segments after `/api/sessions/{id}`; one in braces is that member of the operation.
    path: &'static [&'static str],
    operation: &'static str,
    input: Input,
}

const fn route(
    method: &'static str,
    path: &'static [&'static str],
    operation: &'static str,
    input: Input,
) -> Route {
    Route {
        method,
        path,
        operation,
        input,
    }
}

const HISTORY: Input = Input::Query(&[("before", Kind::Number), ("limit", Kind::Number)]);
const CHANGES: Input = Input::Query(&[("checkpoint_id", Kind::Text), ("diff", Kind::Flag)]);
const OUTPUT: Input = Input::Query(&[("position", Kind::Signed), ("max_bytes", Kind::Number)]);
const LIST: Input = Input::Query(&[
    ("cwd", Kind::Text),
    ("cursor", Kind::Text),
    ("limit", Kind::Number),
]);

/// The first route that fits is taken, so a fixed segment is above a member in its place.
const ROUTES: &[Route] = &[
    route("GET", &[], "session.info", Input::Nothing),
    route("POST", &["queue"], "session.enqueue", Input::Body),
    route("GET", &["queue"], "session.queue", Input::Nothing),
    route(
        "POST",
        &["queue", "resume"],
        "session.resume_queue",
        Input::OptionalBody,
    ),
    route(
        "PATCH",
        &["queue", "{message_id}"],
        "session.update_queued",
        Input::Body,
    ),
    route(
        "DELETE",
        &["queue", "{message_id}"],
        "session.remove_queued",
        Input::Nothing,
    ),
    route(
        "POST",
        &["questions", "{request_id}"],
        "session.answer_question",
        Input::Body,
    ),
    route(
        "POST",
        &["plans", "{request_id}"],
        "session.answer_plan",
        Input::Body,
    ),
    route("GET", &["rules"], "session.rules", Input::Nothing),
    route(
        "DELETE",
        &["rules", "{rule_id}"],
        "session.remove_rule",
        Input::Nothing,
    ),
    route("GET", &["trust"], "session.trust", Input::Nothing),
    route("PUT", &["trust"], "session.set_trust", Input::Body),
    route("POST", &["folders"], "session.add_folder", Input::Body),
    route(
        "POST",
        &["folders", "remove"],
        "session.remove_folder",
        Input::Body,
    ),
    route(
        "GET",
        &["checkpoints"],
        "session.checkpoints",
        Input::Nothing,
    ),
    route(
        "POST",
        &["checkpoints", "clear_files"],
        "session.clear_checkpoint_files",
        Input::OptionalBody,
    ),
    route(
        "POST",
        &["checkpoints", "{checkpoint_id}", "preview"],
        "session.preview_checkpoint",
        Input::Body,
    ),
    route(
        "POST",
        &["checkpoints", "{checkpoint_id}", "restore"],
        "session.restore_checkpoint",
        Input::Body,
    ),
    route("GET", &["changes"], "session.changes", CHANGES),
    route("PUT", &["title"], "session.set_title", Input::Body),
    route("GET", &["history"], "session.history", HISTORY),
    route("POST", &["fork"], "session.fork", Input::OptionalBody),
    route("POST", &["compact"], "session.compact", Input::OptionalBody),
    route("GET", &["jobs"], "session.jobs", Input::Nothing),
    route(
        "DELETE",
        &["jobs", "{job_id}"],
        "session.end_job",
        Input::Nothing,
    ),
    route(
        "GET",
        &["jobs", "{job_id}", "output"],
        "session.job_output",
        OUTPUT,
    ),
];

impl Route {
    /// The members the path gives; `None` when the path is another one.
    fn members(&self, parts: &[&str]) -> Option<Map<String, Value>> {
        if parts.len() != self.path.len() {
            return None;
        }
        let mut members = Map::new();
        for (part, wanted) in parts.iter().zip(self.path) {
            match wanted
                .strip_prefix('{')
                .and_then(|name| name.strip_suffix('}'))
            {
                Some(name) => {
                    members.insert(name.into(), json!(part));
                }
                None if part == wanted => {}
                None => return None,
            }
        }
        Some(members)
    }
}

/// What the routes of this table say to a request under `/api/sessions/{id}`.
pub(super) enum Found {
    Operation(&'static str, Map<String, Value>),
    /// The path is one of them, the method is not.
    WrongMethod,
    None,
}

pub(super) fn find(parts: &[&str], request: &ApiRequest) -> Result<Found, UiError> {
    let mut known = false;
    for route in ROUTES {
        let Some(members) = route.members(parts) else {
            continue;
        };
        known = true;
        if route.method == request.method {
            let members = input(&route.input, request, members)?;
            return Ok(Found::Operation(route.operation, members));
        }
    }
    Ok(if known {
        Found::WrongMethod
    } else {
        Found::None
    })
}

/// Whether the route of `operation` takes its members from a body.
#[cfg(test)]
pub(super) fn reads_body(operation: &str) -> bool {
    ROUTES.iter().any(|route| {
        route.operation == operation && matches!(route.input, Input::Body | Input::OptionalBody)
    })
}

fn input(
    input: &Input,
    request: &ApiRequest,
    mut members: Map<String, Value>,
) -> Result<Map<String, Value>, UiError> {
    let body = match input {
        Input::Nothing => return Ok(members),
        Input::Query(wanted) => {
            for (name, value) in query_pairs(request.query.as_deref())? {
                let Some((_, kind)) = wanted.iter().find(|(wanted, _)| *wanted == name) else {
                    let names: Vec<&str> = wanted.iter().map(|(wanted, _)| *wanted).collect();
                    return Err(wrong(unknown_option(&name, &names)));
                };
                query_member(&mut members, name, value, *kind)?;
            }
            return Ok(members);
        }
        Input::Body => object_body(request, None, false)?,
        Input::OptionalBody => object_body(request, None, true)?,
    };
    for (name, value) in body {
        if members.insert(name.clone(), value).is_some() {
            return Err(bad(format!("'{name}' is given in the path")));
        }
    }
    Ok(members)
}

fn query_member(
    members: &mut Map<String, Value>,
    name: String,
    value: String,
    kind: Kind,
) -> Result<(), UiError> {
    let value = match kind {
        Kind::Text => json!(value),
        Kind::Number => match value.parse::<u64>() {
            Ok(number) => json!(number),
            Err(_) => return Err(wrong(format!("'{name}' must be a whole number"))),
        },
        Kind::Signed => match value.parse::<i64>() {
            Ok(number) => json!(number),
            Err(_) => return Err(wrong(format!("'{name}' must be a whole number"))),
        },
        Kind::Flag => match value.as_str() {
            "true" => json!(true),
            "false" => json!(false),
            _ => return Err(wrong(format!("'{name}' must be true or false"))),
        },
    };
    members.insert(name, value);
    Ok(())
}

fn wrong(message: String) -> UiError {
    UiError::invalid_argument(message)
}

/// What this server does not let its clients do.
fn refuse(limits: ClientLimits, operation: &str) -> Result<(), UiError> {
    let (allowed, option, what) = match operation {
        "session.add_folder" => (
            limits.allow_cwd,
            "allow_session_cwd",
            "add folders to a session",
        ),
        _ => return Ok(()),
    };
    if allowed {
        return Ok(());
    }
    Err(refused(option, what))
}

/// Whether clients may delete stored sessions.
pub(super) fn may_delete(limits: ClientLimits) -> Result<(), UiError> {
    match limits.allow_session_delete {
        true => Ok(()),
        false => Err(refused("allow_session_delete", "delete stored sessions")),
    }
}

fn refused(option: &str, what: &str) -> UiError {
    UiError::forbidden(
        option,
        format!(
            "the clients of this server do not {what}; the host of this server allows it with the \
             server option {option}"
        ),
    )
}

impl SessionApi {
    pub(super) async fn operation(
        &self,
        id: &str,
        operation: &str,
        members: Map<String, Value>,
    ) -> Result<ApiReply, UiError> {
        refuse(self.limits, operation)?;
        if reads_record(operation) && self.host.session(id).is_err() {
            self.host.known(id)?;
            // as a load without a body: within the limits of this server for a stored session
            let load = ApiRequest {
                method: "POST".into(),
                path: String::new(),
                query: None,
                headers: Vec::new(),
                body: Vec::new(),
                // the caller's is in scope already
                origin: None,
            };
            let loaded = self.load(id, &load).await?;
            if !matches!(loaded, ApiReply::Json { status: 200, .. }) {
                return Ok(loaded);
            }
        }
        let mut answer =
            call_from(&self.host, operation, id, members, self.limits.allow_trust).await?;
        if operation == "session.jobs" {
            super::hide_log_paths(&mut answer["jobs"]);
        }
        Ok(ok(answer))
    }

    pub(super) async fn list(&self, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let members = input(&LIST, request, Map::new())?;
        Ok(ok(call_host(&self.host, "session.list", members).await?))
    }

    pub(super) async fn search(&self, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let members = input(&Input::Body, request, Map::new())?;
        Ok(ok(call_host(&self.host, "session.search", members).await?))
    }

    /// `POST …/permissions/{request_id}`.
    pub(super) fn permission(
        &self,
        id: &str,
        request_id: &str,
        request: &ApiRequest,
    ) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, Some(&["option_id"]), false)?;
        let option_id = super::string_member(&body, "option_id")?;
        let limits = self.limits;
        session.answer_permission_from(
            request_id,
            &option_id,
            limits.allow_unconfined,
            limits.allow_trust,
        )?;
        Ok(ok(json!({})))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{api_with, create, json as answer, serve_policy};
    use super::*;

    /// A request for every route under session `id`, with members that fit its operation.
    pub(in crate::http_api) fn every_request(id: &str) -> Vec<(&'static str, ApiRequest)> {
        let parts = json!([{"type": "text", "text": "a"}]);
        let request = |route: &Route| {
            let segments = route.path.iter().map(|segment| match *segment {
                member if member.starts_with('{') => "/x".to_string(),
                fixed => format!("/{fixed}"),
            });
            let path = format!("/api/sessions/{id}{}", segments.collect::<String>());
            let body = match route.operation {
                "session.enqueue" | "session.update_queued" => json!({"parts": parts}),
                "session.answer_question" => json!({"text": "a"}),
                "session.answer_plan" => json!({"decision": "approved"}),
                "session.set_trust" => {
                    json!({"path": "/", "decision": "trusted", "content_hash": "h"})
                }
                "session.add_folder" | "session.remove_folder" => json!({"path": "/"}),
                "session.preview_checkpoint" | "session.restore_checkpoint" => {
                    json!({"restore": "files"})
                }
                "session.set_title" => json!({"title": "a"}),
                _ => Value::Null,
            };
            let query = match route.operation {
                "session.remove_folder" => Some("path=%2F".to_string()),
                _ => None,
            };
            let bytes = match route.input {
                Input::Body => body.to_string().into_bytes(),
                _ => Vec::new(),
            };
            let request = ApiRequest {
                origin: None,
                method: route.method.into(),
                path,
                query,
                headers: vec![],
                body: bytes,
            };
            (route.operation, request)
        };
        ROUTES.iter().map(request).collect()
    }

    /// Every route reaches its operation: the answer says "not built" exactly for the operations
    /// that have no body yet.
    #[tokio::test]
    async fn every_route_reaches_its_operation() {
        let (api, _, _) = api_with(vec![], vec![], serve_policy());
        for at in 0..ROUTES.len() {
            // of its own: some operations change the session
            let options = json!({"mode": "auto", "settings_files": true});
            let id = create(&api, options).await;
            let (operation, request) = every_request(&id).swap_remove(at);
            let (status, body) = answer(&api, request).await;
            let not_built = body.to_string().contains("not_built");
            let built = crate::session::built(operation);
            assert_eq!(not_built, !built, "{operation}: {status} {body}");
            // members that do not fit would hide where the request went
            assert_ne!(body["code"], "invalid_request", "{operation}: {body}");
        }
    }
}
