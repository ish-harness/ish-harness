//! Runner register scopes: the worker-scoped `source` and `inherited` source-data registers of an
//! agent runner, and the rules that publish into them.
//!
//! A host runner used to keep these registers itself (one copy of the rules per SDK). Rust owns them
//! now: the host creates one register set per runner (`runner.registers.create`), reads and writes it
//! by worker, publishes one tool output into a worker's source register atomically
//! (`runner.registers.publish`), defers a publication until the tool's `finish` stage says whether the
//! output may be published (`runner.registers.defer` and `runner.registers.finish`) and gives each run
//! its own copy (`runner.registers.clone`). A worker without a scope of its own reads, and starts from,
//! the root scope (`worker_id` null).

use super::handles::UniversalHandleRegistry;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};

/// One register: the value of each worker scope; the root scope (`None`) always exists.
type Scopes = BTreeMap<Option<u64>, Map<String, Value>>;

/// The registers of one runner.
pub(crate) struct RunnerRegisters {
    source: Scopes,
    inherited: Scopes,
    /// Outputs a tool deferred, oldest first, by tool (register key).
    pending: BTreeMap<String, VecDeque<Value>>,
}

impl Default for RunnerRegisters {
    fn default() -> Self {
        Self::new(Map::new(), Map::new())
    }
}

impl RunnerRegisters {
    fn new(source: Map<String, Value>, inherited: Map<String, Value>) -> Self {
        Self {
            source: Scopes::from([(None, source)]),
            inherited: Scopes::from([(None, inherited)]),
            pending: BTreeMap::new(),
        }
    }

    fn scopes(&self, register: Register) -> &Scopes {
        match register {
            Register::Source => &self.source,
            Register::Inherited => &self.inherited,
        }
    }

    fn scopes_mut(&mut self, register: Register) -> &mut Scopes {
        match register {
            Register::Source => &mut self.source,
            Register::Inherited => &mut self.inherited,
        }
    }

    /// The register as `worker` sees it: its own scope, else the root's.
    fn read(&self, register: Register, worker: Option<u64>) -> &Map<String, Value> {
        let scopes = self.scopes(register);
        scopes
            .get(&worker)
            .or_else(|| scopes.get(&None))
            .expect("the root scope always exists")
    }

    /// Adds one entry to `worker`'s source register: a worker without a scope starts from a copy of
    /// the root's. Returns the number of entries the register now holds.
    fn publish(&mut self, worker: Option<u64>, key: &str, value: Value) -> usize {
        let mut next = self.read(Register::Source, worker).clone();
        next.insert(key.to_owned(), value);
        let count = next.len();
        self.source.insert(worker, next);
        count
    }
}

#[derive(Clone, Copy)]
enum Register {
    Source,
    Inherited,
}

const INVALID_HANDLE: &str = "Invalid runner registers handle";

fn arg_error(op: &str, message: &str) -> String {
    super::invalid_argument(format!("{op} {message}"))
}

fn handle_of<'a>(op: &str, args: &'a Value) -> Result<&'a str, String> {
    match args.get("handle") {
        Some(Value::String(handle)) if !handle.is_empty() => Ok(handle),
        _ => Err(arg_error(op, "needs a string handle")),
    }
}

fn register_of(op: &str, args: &Value) -> Result<Register, String> {
    match args.get("register").and_then(Value::as_str) {
        Some("source") => Ok(Register::Source),
        Some("inherited") => Ok(Register::Inherited),
        _ => Err(arg_error(op, "register must be source or inherited")),
    }
}

/// `worker_id`: a non-negative integer selects a worker scope; absent or null is the root scope.
fn worker_of(op: &str, args: &Value) -> Result<Option<u64>, String> {
    match args.get("worker_id") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| arg_error(op, "worker_id must be a non-negative integer or null")),
    }
}

fn key_of<'a>(op: &str, args: &'a Value) -> Result<&'a str, String> {
    match args.get("key") {
        Some(Value::String(key)) if !key.is_empty() => Ok(key),
        _ => Err(arg_error(op, "needs a non-empty string key")),
    }
}

/// A register's contents as the host hands them over: an object, or null for an empty register.
fn contents_of(op: &str, args: &Value, field: &str) -> Result<Map<String, Value>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(object)) => Ok(object.clone()),
        Some(_) => Err(arg_error(op, &format!("{field} must be an object or null"))),
    }
}

fn registers<'a>(
    reg: &'a UniversalHandleRegistry,
    handle: &str,
) -> Result<dashmap::mapref::one::RefMut<'a, String, RunnerRegisters>, String> {
    reg.runner_registers
        .get_mut(handle)
        .ok_or_else(|| super::invalid_argument(INVALID_HANDLE))
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "runner.registers.create"
            | "runner.registers.get"
            | "runner.registers.set"
            | "runner.registers.publish"
            | "runner.registers.defer"
            | "runner.registers.finish"
            | "runner.registers.clone"
    ) {
        return None;
    }
    Some((|| match op {
        "runner.registers.create" => {
            let created = RunnerRegisters::new(
                contents_of(op, args, "source")?,
                contents_of(op, args, "inherited")?,
            );
            let handle = super::next_handle("runner_registers");
            reg.runner_registers.insert(handle.clone(), created);
            Ok(json!({"handle": handle}))
        }
        "runner.registers.get" => {
            let (register, worker) = (register_of(op, args)?, worker_of(op, args)?);
            let guard = registers(reg, handle_of(op, args)?)?;
            Ok(json!({"value": guard.read(register, worker)}))
        }
        "runner.registers.set" => {
            let (register, worker) = (register_of(op, args)?, worker_of(op, args)?);
            let value = contents_of(op, args, "value")?;
            let mut guard = registers(reg, handle_of(op, args)?)?;
            guard.scopes_mut(register).insert(worker, value);
            Ok(json!({}))
        }
        "runner.registers.publish" => {
            let (worker, key) = (worker_of(op, args)?, key_of(op, args)?);
            let value = args.get("value").cloned().unwrap_or(Value::Null);
            let mut guard = registers(reg, handle_of(op, args)?)?;
            Ok(json!({"count": guard.publish(worker, key, value)}))
        }
        "runner.registers.defer" => {
            let key = key_of(op, args)?;
            let value = args.get("value").cloned().unwrap_or(Value::Null);
            let mut guard = registers(reg, handle_of(op, args)?)?;
            let queue = guard.pending.entry(key.to_owned()).or_default();
            queue.push_back(value);
            Ok(json!({"pending": queue.len()}))
        }
        "runner.registers.finish" => {
            let (worker, key) = (worker_of(op, args)?, key_of(op, args)?);
            let publish = match args.get("publish") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(publish)) => *publish,
                Some(_) => return Err(arg_error(op, "publish must be a boolean")),
            };
            let mut guard = registers(reg, handle_of(op, args)?)?;
            let deferred = guard.pending.get_mut(key).and_then(VecDeque::pop_front);
            if guard.pending.get(key).is_some_and(VecDeque::is_empty) {
                guard.pending.remove(key);
            }
            let published = match deferred {
                Some(value) if publish => {
                    guard.publish(worker, key, value);
                    true
                }
                _ => false,
            };
            Ok(json!({"published": published}))
        }
        "runner.registers.clone" => {
            let copy = {
                let guard = registers(reg, handle_of(op, args)?)?;
                RunnerRegisters {
                    source: guard.source.clone(),
                    inherited: guard.inherited.clone(),
                    pending: BTreeMap::new(),
                }
            };
            let handle = super::next_handle("runner_registers");
            reg.runner_registers.insert(handle.clone(), copy);
            Ok(json!({"handle": handle}))
        }
        _ => unreachable!("matched above"),
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(reg: &UniversalHandleRegistry, op: &str, args: Value) -> Result<Value, String> {
        dispatch(op, &args, reg).expect("a runner.registers operation")
    }

    fn created(reg: &UniversalHandleRegistry, args: Value) -> String {
        run(reg, "runner.registers.create", args).unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn get(reg: &UniversalHandleRegistry, handle: &str, register: &str, worker: Value) -> Value {
        run(
            reg,
            "runner.registers.get",
            json!({"handle": handle, "register": register, "worker_id": worker}),
        )
        .unwrap()["value"]
            .clone()
    }

    #[test]
    fn create_keeps_the_given_registers_and_defaults_to_empty() {
        let reg = UniversalHandleRegistry::default();
        let empty = created(&reg, json!({}));
        assert_eq!(get(&reg, &empty, "source", Value::Null), json!({}));
        assert_eq!(get(&reg, &empty, "inherited", Value::Null), json!({}));
        let seeded = created(&reg, json!({"source": {"a": 1}, "inherited": {"b": [2]}}));
        assert_eq!(get(&reg, &seeded, "source", Value::Null), json!({"a": 1}));
        assert_eq!(
            get(&reg, &seeded, "inherited", Value::Null),
            json!({"b": [2]})
        );
        let nulls = created(&reg, json!({"source": null, "inherited": null}));
        assert_eq!(get(&reg, &nulls, "source", Value::Null), json!({}));
    }

    #[test]
    fn a_worker_without_a_scope_reads_the_root_and_a_scope_is_its_own() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({"source": {"root": true}}));
        assert_eq!(
            get(&reg, &handle, "source", json!(7)),
            json!({"root": true})
        );
        run(
            &reg,
            "runner.registers.set",
            json!({"handle": handle, "register": "source", "worker_id": 7, "value": {"mine": 1}}),
        )
        .unwrap();
        assert_eq!(get(&reg, &handle, "source", json!(7)), json!({"mine": 1}));
        assert_eq!(
            get(&reg, &handle, "source", json!(8)),
            json!({"root": true})
        );
        assert_eq!(
            get(&reg, &handle, "source", Value::Null),
            json!({"root": true})
        );
        // Setting null empties the scope; setting touches only that register.
        run(
            &reg,
            "runner.registers.set",
            json!({"handle": handle, "register": "source", "worker_id": 7, "value": null}),
        )
        .unwrap();
        assert_eq!(get(&reg, &handle, "source", json!(7)), json!({}));
        assert_eq!(get(&reg, &handle, "inherited", json!(7)), json!({}));
    }

    #[test]
    fn publish_starts_a_worker_scope_from_the_root_and_replaces_a_key() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({"source": {"root": 1}}));
        let out = run(
            &reg,
            "runner.registers.publish",
            json!({"handle": handle, "worker_id": 3, "key": "tool", "value": "text"}),
        )
        .unwrap();
        assert_eq!(out, json!({"count": 2}));
        assert_eq!(
            get(&reg, &handle, "source", json!(3)),
            json!({"root": 1, "tool": "text"})
        );
        assert_eq!(
            get(&reg, &handle, "source", Value::Null),
            json!({"root": 1})
        );
        let again = run(
            &reg,
            "runner.registers.publish",
            json!({"handle": handle, "worker_id": 3, "key": "tool", "value": {"n": 2}}),
        )
        .unwrap();
        assert_eq!(again, json!({"count": 2}));
        assert_eq!(
            get(&reg, &handle, "source", json!(3))["tool"],
            json!({"n": 2})
        );
        // An absent value is null.
        run(
            &reg,
            "runner.registers.publish",
            json!({"handle": handle, "key": "none"}),
        )
        .unwrap();
        assert_eq!(
            get(&reg, &handle, "source", Value::Null)["none"],
            Value::Null
        );
    }

    #[test]
    fn concurrent_publishes_all_land() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({}));
        std::thread::scope(|scope| {
            for n in 0..16 {
                let (reg, handle) = (&reg, &handle);
                scope.spawn(move || {
                    run(
                        reg,
                        "runner.registers.publish",
                        json!({"handle": handle, "key": format!("tool{n}"), "value": n}),
                    )
                    .unwrap();
                });
            }
        });
        let source = get(&reg, &handle, "source", Value::Null);
        assert_eq!(source.as_object().unwrap().len(), 16);
    }

    #[test]
    fn deferred_outputs_publish_oldest_first_only_when_finish_says_so() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({}));
        for value in ["first", "second"] {
            run(
                &reg,
                "runner.registers.defer",
                json!({"handle": handle, "key": "tool", "value": value}),
            )
            .unwrap();
        }
        let finish = |publish: Value| {
            run(
                &reg,
                "runner.registers.finish",
                json!({"handle": handle, "key": "tool", "worker_id": 1, "publish": publish}),
            )
            .unwrap()
        };
        assert_eq!(finish(json!(false)), json!({"published": false}));
        assert_eq!(get(&reg, &handle, "source", json!(1)), json!({}));
        assert_eq!(finish(json!(true)), json!({"published": true}));
        assert_eq!(
            get(&reg, &handle, "source", json!(1)),
            json!({"tool": "second"})
        );
        // Nothing deferred: nothing to publish; an absent publish is false.
        assert_eq!(finish(json!(true)), json!({"published": false}));
        assert_eq!(finish(Value::Null), json!({"published": false}));
    }

    #[test]
    fn clone_copies_the_scopes_but_not_the_deferred_outputs() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({"source": {"a": 1}, "inherited": {"b": 2}}));
        run(
            &reg,
            "runner.registers.set",
            json!({"handle": handle, "register": "source", "worker_id": 4, "value": {"w": 4}}),
        )
        .unwrap();
        run(
            &reg,
            "runner.registers.defer",
            json!({"handle": handle, "key": "tool", "value": "x"}),
        )
        .unwrap();
        let copy = run(&reg, "runner.registers.clone", json!({"handle": handle})).unwrap()
            ["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(copy, handle);
        assert_eq!(get(&reg, &copy, "source", json!(4)), json!({"w": 4}));
        assert_eq!(get(&reg, &copy, "inherited", Value::Null), json!({"b": 2}));
        assert_eq!(
            run(
                &reg,
                "runner.registers.finish",
                json!({"handle": copy, "key": "tool", "publish": true}),
            )
            .unwrap(),
            json!({"published": false})
        );
        // The copy is independent of the original.
        run(
            &reg,
            "runner.registers.publish",
            json!({"handle": copy, "key": "only_copy", "value": 1}),
        )
        .unwrap();
        assert_eq!(get(&reg, &handle, "source", Value::Null), json!({"a": 1}));
    }

    #[test]
    fn the_handle_closes_through_handle_close() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({}));
        assert!(crate::ffi::handles::close_registered_handle(&reg, &handle).unwrap());
        let error = run(
            &reg,
            "runner.registers.get",
            json!({"handle": handle, "register": "source"}),
        )
        .unwrap_err();
        assert!(error.contains("Invalid runner registers handle"));
        assert!(!crate::ffi::handles::close_registered_handle(&reg, &handle).unwrap());
    }

    #[test]
    fn every_error_path_is_an_invalid_argument() {
        let reg = UniversalHandleRegistry::default();
        let handle = created(&reg, json!({}));
        let refused = |op: &str, args: Value, needle: &str| {
            let error = run(&reg, op, args).unwrap_err();
            assert!(
                error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX),
                "{op}: {error}"
            );
            assert!(error.contains(needle), "{op}: {error}");
        };
        refused(
            "runner.registers.create",
            json!({"source": []}),
            "source must be an object or null",
        );
        refused(
            "runner.registers.create",
            json!({"inherited": "x"}),
            "inherited must be an object or null",
        );
        refused(
            "runner.registers.get",
            json!({"register": "source"}),
            "needs a string handle",
        );
        refused(
            "runner.registers.get",
            json!({"handle": "", "register": "source"}),
            "needs a string handle",
        );
        refused(
            "runner.registers.get",
            json!({"handle": "runner_registers_missing", "register": "source"}),
            "Invalid runner registers handle",
        );
        refused(
            "runner.registers.get",
            json!({"handle": handle, "register": "other"}),
            "register must be source or inherited",
        );
        refused(
            "runner.registers.get",
            json!({"handle": handle}),
            "register must be",
        );
        refused(
            "runner.registers.get",
            json!({"handle": handle, "register": "source", "worker_id": -1}),
            "worker_id must be a non-negative integer or null",
        );
        refused(
            "runner.registers.get",
            json!({"handle": handle, "register": "source", "worker_id": "1"}),
            "worker_id must be",
        );
        refused(
            "runner.registers.set",
            json!({"handle": handle, "register": "source", "value": 3}),
            "value must be an object or null",
        );
        refused(
            "runner.registers.publish",
            json!({"handle": handle, "value": 1}),
            "needs a non-empty string key",
        );
        refused(
            "runner.registers.publish",
            json!({"handle": handle, "key": "", "value": 1}),
            "needs a non-empty string key",
        );
        refused(
            "runner.registers.defer",
            json!({"handle": handle, "key": 4}),
            "needs a non-empty string key",
        );
        refused(
            "runner.registers.finish",
            json!({"handle": handle, "key": "tool", "publish": "yes"}),
            "publish must be a boolean",
        );
        refused(
            "runner.registers.finish",
            json!({"handle": handle, "publish": true}),
            "needs a non-empty string key",
        );
        refused(
            "runner.registers.clone",
            json!({"handle": "runner_registers_missing"}),
            "Invalid runner registers handle",
        );
        assert!(dispatch("runner.registers.other", &json!({}), &reg).is_none());
    }
}
