//! Routing decisions for a host whose event loop can block on a native call.
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

#[derive(Default)]
struct Routes(Mutex<HashMap<u64, HashSet<u64>>>);

impl Routes {
    fn route(&self, loop_id: u64, session: u64, names: &[Value], fallback: bool) {
        if names.is_empty() && !fallback {
            self.unroute(loop_id, session);
        } else {
            self.0.lock().entry(loop_id).or_default().insert(session);
        }
    }

    fn unroute(&self, loop_id: u64, session: u64) {
        let mut loops = self.0.lock();
        if let Some(serving) = loops.get_mut(&loop_id) {
            serving.remove(&session);
            if serving.is_empty() {
                loops.remove(&loop_id);
            }
        }
    }

    fn plain(&self, loop_id: u64, cancellable: bool) -> bool {
        !cancellable && !self.0.lock().contains_key(&loop_id)
    }
}

fn routes() -> &'static Routes {
    static ROUTES: OnceLock<Routes> = OnceLock::new();
    ROUTES.get_or_init(Routes::default)
}

pub(super) fn command(input: Value) -> Result<Value, String> {
    let loop_id = input["loop"].as_u64().ok_or("loop must be an integer")?;
    match input["action"].as_str() {
        Some("route") => {
            let session = input["session"]
                .as_u64()
                .ok_or("session must be an integer")?;
            let names = input["names"].as_array().ok_or("names must be an array")?;
            routes().route(loop_id, session, names, input["fallback"] == true);
            Ok(json!({}))
        }
        Some("unroute") => {
            let session = input["session"]
                .as_u64()
                .ok_or("session must be an integer")?;
            routes().unroute(loop_id, session);
            Ok(json!({}))
        }
        Some("mode") => Ok(json!({"plain": routes().plain(loop_id, input["cancellable"] == true)})),
        _ => Err("unknown host routing action".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_serving_sessions_require_a_pump_on_their_own_loop() {
        let routes = Routes::default();
        routes.route(1, 1, &[], false);
        assert!(routes.plain(1, false));
        assert!(!routes.plain(1, true));
        routes.route(1, 2, &[json!("handler")], false);
        routes.route(2, 3, &[], true);
        assert!(!routes.plain(1, false));
        routes.unroute(1, 2);
        assert!(routes.plain(1, false));
        assert!(!routes.plain(2, false));
        routes.unroute(2, 3);
        assert!(routes.plain(2, false));
    }
}
