use super::{handles::UniversalHandleRegistry, next_handle};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Serialize)]
struct AguiEvent {
    event_type: String,
    data: Value,
    timestamp: f64,
}

impl AguiEvent {
    fn parse(args: &Value) -> Result<Self, String> {
        const EVENT_TYPES: &[&str] = &[
            "thought",
            "token",
            "tool_call",
            "tool_result",
            "todos_updated",
            "subagent_event",
            "approval_required",
            "widget",
            "status",
            "done",
        ];
        let event_type = args
            .get("event_type")
            .and_then(Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_type("AG-UI event type must be a string"))?;
        if !EVENT_TYPES.contains(&event_type) {
            return Err(crate::ffi::invalid_argument(format!(
                "Unsupported AG-UI event type: '{event_type}'"
            )));
        }
        let timestamp = match args.get("timestamp") {
            None | Some(Value::Null) => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| format!("Could not read system clock: {error}"))?
                .as_secs_f64(),
            Some(value) => value
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("AG-UI event timestamp must be a finite number")
                })?,
        };
        Ok(Self {
            event_type: event_type.into(),
            data: args.get("data").cloned().unwrap_or(Value::Null),
            timestamp,
        })
    }

    fn to_sse(&self) -> String {
        // Preserve the wire format of agui.event.sse, including key order and spacing.
        let event_type = &self.event_type;
        let data = &self.data;
        let timestamp = json!(self.timestamp);
        format!(
            "event: {event_type}\ndata: {{\"event_type\": \"{event_type}\", \"data\": {data}, \"timestamp\": {timestamp}}}\n\n"
        )
    }
}

#[derive(Default)]
struct StreamState {
    events: VecDeque<AguiEvent>,
    closed: bool,
}

#[derive(Default)]
pub(super) struct AguiStream {
    state: Mutex<StreamState>,
    changed: Condvar,
}

impl AguiStream {
    fn emit(&self, args: &Value) -> Result<Value, String> {
        let mut state = self.state.lock();
        if state.closed {
            return Err("AG-UI stream is closed".into());
        }
        let event = AguiEvent::parse(args)?;
        let timestamp = event.timestamp;
        state.events.push_back(event);
        self.changed.notify_one();
        Ok(json!({"timestamp": timestamp}))
    }

    fn receive(&self, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock();
        loop {
            if let Some(event) = state.events.pop_front() {
                drop(state);
                let sse = event.to_sse();
                return json!({"status": "event", "event": event, "sse": sse});
            }
            if state.closed {
                return json!({"status": "closed"});
            }
            if Instant::now() >= deadline {
                return json!({"status": "empty"});
            }
            self.changed.wait_until(&mut state, deadline);
        }
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
    }

    pub(super) fn dispose(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.events.clear();
        self.changed.notify_all();
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    let stream = || {
        let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
        reg.agui_streams
            .get(handle)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| crate::ffi::invalid_argument("Invalid AG-UI stream handle"))
    };

    if !matches!(
        op,
        "agui.event.validate"
            | "agui.event.sse"
            | "agui.stream.create"
            | "agui.stream.emit"
            | "agui.stream.receive"
            | "agui.stream.close"
    ) {
        return None;
    }
    Some((|| match op {
        "agui.event.validate" => {
            let event = AguiEvent::parse(args)?;
            Ok(json!({"valid": true, "timestamp": event.timestamp}))
        }
        "agui.event.sse" => {
            let event = AguiEvent::parse(args)?;
            Ok(json!({"sse": event.to_sse(), "timestamp": event.timestamp}))
        }
        "agui.stream.create" => {
            let handle = next_handle("agui_stream");
            reg.agui_streams
                .insert(handle.clone(), Arc::new(AguiStream::default()));
            Ok(json!({"handle": handle}))
        }
        "agui.stream.emit" => stream()?.emit(args),
        "agui.stream.receive" => {
            let timeout_ms = match args.get("timeout_ms") {
                None | Some(Value::Null) => 0,
                Some(value) => {
                    value
                        .as_u64()
                        .filter(|value| *value <= 60_000)
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument(
                                "AG-UI stream timeout_ms must be an integer from 0 to 60000",
                            )
                        })?
                }
            };
            Ok(stream()?.receive(Duration::from_millis(timeout_ms)))
        }
        "agui.stream.close" => {
            stream()?.close();
            Ok(json!({"closed": true}))
        }
        _ => unreachable!(),
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invoke(op: &str, args: Value) -> Value {
        serde_json::from_str(&super::super::ish_invoke_json(op, &args.to_string())).unwrap()
    }

    #[test]
    fn stream_validates_and_drains_fifo_after_close() {
        let opened = invoke("agui.stream.create", json!({}));
        let handle = opened["data"]["handle"].as_str().unwrap();
        let target = json!({"handle": handle});

        let read = || invoke("agui.stream.receive", target.clone());
        assert_eq!(read()["data"]["status"], "empty");
        assert_eq!(
            invoke(
                "agui.stream.receive",
                json!({"handle": handle, "timeout_ms": 1}),
            )["data"]["status"],
            "empty"
        );
        assert_eq!(
            invoke(
                "agui.stream.receive",
                json!({"handle": handle, "timeout_ms": -1}),
            )["ok"],
            false
        );
        assert_eq!(
            invoke(
                "agui.stream.emit",
                json!({"handle": handle, "event_type": "unknown"}),
            )["ok"],
            false
        );
        for (event_type, data, timestamp) in [("thought", "Analyzing", 0.0), ("token", "λ", 1.5)] {
            let result = invoke(
                "agui.stream.emit",
                json!({"handle": handle, "event_type": event_type, "data": data, "timestamp": timestamp}),
            );
            assert_eq!(result["data"]["timestamp"], timestamp);
        }
        for _ in 0..2 {
            assert_eq!(
                invoke("agui.stream.close", target.clone())["data"]["closed"],
                true
            );
        }
        assert_eq!(
            invoke(
                "agui.stream.emit",
                json!({"handle": handle, "event_type": "done"}),
            )["error"],
            "AG-UI stream is closed"
        );
        for (event_type, data, timestamp) in [("thought", "Analyzing", 0.0), ("token", "λ", 1.5)] {
            let event = json!({"event_type": event_type, "data": data, "timestamp": timestamp});
            let expected_sse = invoke("agui.event.sse", event.clone())["data"]["sse"].clone();
            assert_eq!(
                read()["data"],
                json!({"status": "event", "event": event, "sse": expected_sse})
            );
        }
        assert_eq!(read()["data"]["status"], "closed");
        assert_eq!(read()["data"]["status"], "closed");
        assert_eq!(
            invoke("handle.close", target.clone())["data"]["closed"],
            true
        );
        assert_eq!(read()["ok"], false);
        assert_eq!(invoke("handle.close", target)["data"]["closed"], false);
    }

    #[test]
    fn stream_wakes_concurrent_receivers_on_close() {
        let stream = AguiStream::default();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| stream.receive(Duration::from_secs(1)));
            let second = scope.spawn(|| stream.receive(Duration::from_secs(1)));
            stream
                .emit(&json!({"event_type": "done", "data": "payload"}))
                .unwrap();
            stream.close();
            let reads = [first.join().unwrap(), second.join().unwrap()];
            let event = reads.iter().find(|row| row["status"] == "event").unwrap();
            assert_eq!(event["event"]["data"], "payload");
            assert!(event["event"]["timestamp"].as_f64().unwrap() > 0.0);
            assert!(reads.iter().any(|row| row["status"] == "closed"));
        });
    }
}
