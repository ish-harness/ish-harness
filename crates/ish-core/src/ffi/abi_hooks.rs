//! The hooks that make Rust fail an operation (`ISH_ABI_FAULT_INJECT`) or poison its answer (`ISH_ABI_MUTATE`), which the
//! conformance sweeps use to prove that an SDK's results are Rust's, and the one that gives the handler requests of a call a
//! deadline (`ISH_ABI_CALLBACK_TIMEOUT_MS`), which no SDK sets. They exist only in a library built for conformance, with the
//! cargo feature `abi-mutation-hook`; any other build reads none of the variables and does not hold their names.

#[cfg(feature = "abi-mutation-hook")]
pub(super) use enabled::{
    abi_version, callback_timeout_ms, fault, poison_answer, poison_value, union_fault,
};

/// The ABI version the ABI check judges: the library's own, unless the fault hook names `abi.check`.
#[cfg(not(feature = "abi-mutation-hook"))]
pub(super) fn abi_version(found: u32) -> u32 {
    found
}

/// The error of the union question `name` when the fault hook names it.
#[cfg(not(feature = "abi-mutation-hook"))]
pub(super) fn union_fault(_name: &str) -> Option<String> {
    None
}

/// The deadline of the handler requests of a spawned call: the one the host gave, unless the hook gives one.
#[cfg(not(feature = "abi-mutation-hook"))]
pub(super) fn callback_timeout_ms(given: u32) -> u32 {
    given
}

/// The error of `op` when the fault hook names it.
#[cfg(not(feature = "abi-mutation-hook"))]
pub(super) fn fault(_op: &str) -> Option<String> {
    None
}

/// The answer the host receives for `op`: `response`, unless the mutation hook names `op`.
#[cfg(not(feature = "abi-mutation-hook"))]
pub(super) fn poison_answer(_op: &str, response: String) -> String {
    response
}

/// [`poison_answer`] for the entry points that do not go through `ish_invoke_json`.
#[cfg(not(feature = "abi-mutation-hook"))]
pub(super) fn poison_value(_op: &str, _value: &mut serde_json::Value) {}

#[cfg(feature = "abi-mutation-hook")]
mod enabled {
    use super::super::trace_abi_operation;
    use serde_json::{json, Value};
    use std::sync::OnceLock;

    /// Whether the comma-separated operation list in the variable `name` (read once) names `op`.
    fn names(list: &OnceLock<Vec<String>>, name: &str, op: &str) -> bool {
        list.get_or_init(|| {
            std::env::var(name)
                .unwrap_or_default()
                .split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .iter()
        .any(|name| name == op)
    }

    /// `ISH_ABI_FAULT_INJECT=op1,op2` fails those operations. `check_wrapper_fault_injection.py` uses it to prove SDK results come
    /// from Rust: if a case still passes while Rust fails an operation, the SDK computed that result itself.
    pub(in super::super) fn fault(op: &str) -> Option<String> {
        static FAULTS: OnceLock<Vec<String>> = OnceLock::new();
        names(&FAULTS, "ISH_ABI_FAULT_INJECT", op)
            .then(|| format!("fault injected into operation '{op}' by ISH_ABI_FAULT_INJECT"))
    }

    /// `ISH_ABI_FAULT_INJECT=abi.check` makes the library fail its ABI check, as one of an older major does: the SDKs' tests of
    /// a library that does not load need one, and no compiler.
    pub(in super::super) fn abi_version(found: u32) -> u32 {
        fault("abi.check").map_or(found, |_| 0x0005_0000)
    }

    /// `ISH_ABI_FAULT_INJECT=union.ErrorType` fails that question of `ish_ffi_union_variant`.
    pub(in super::super) fn union_fault(name: &str) -> Option<String> {
        fault(&format!("union.{name}"))
    }

    /// `ISH_ABI_CALLBACK_TIMEOUT_MS=2000` is the deadline of the handler requests of every spawned call whose host gave none.
    pub(in super::super) fn callback_timeout_ms(given: u32) -> u32 {
        let hook = || {
            std::env::var("ISH_ABI_CALLBACK_TIMEOUT_MS")
                .ok()?
                .parse()
                .ok()
        };
        if given == 0 {
            hook().unwrap_or(0)
        } else {
            given
        }
    }

    /// `ISH_ABI_MUTATE=op1,op2` poisons the successful response of those operations. `check_wrapper_fault_injection.py --mutate` and
    /// `check_unit_test_mutation.py` use it to prove SDK results are Rust's data: a wrapper that computes or fills in the value itself
    /// keeps passing when Rust's answer is altered.
    fn mutated(op: &str) -> bool {
        static MUTATIONS: OnceLock<Vec<String>> = OnceLock::new();
        names(&MUTATIONS, "ISH_ABI_MUTATE", op)
    }

    /// An answer in which nothing could be poisoned (an error, or no value to alter) is written to the trace as `~nochange:<op>`, and
    /// a poisoned acknowledgement as `~ack:<op>`: a pass over either proves nothing, so the sweep calls such a pair vacuous instead
    /// of a survivor. A failure after `~ack` can be the poison's doing, so it is judged like any other.
    pub(in super::super) fn poison_answer(op: &str, response: String) -> String {
        if !mutated(op) {
            return response;
        }
        let Ok(mut envelope) = serde_json::from_str::<Value>(&response) else {
            trace_unchanged(op);
            return response;
        };
        let data = (envelope.get("ok").and_then(Value::as_bool) == Some(true))
            .then(|| envelope.get_mut("data"))
            .flatten();
        let Some(data) = data else {
            trace_unchanged(op);
            return response;
        };
        poison_value(op, data);
        envelope.to_string()
    }

    /// Poisons `value` in place, exactly as [`poison_answer`] poisons the data of an answer.
    pub(in super::super) fn poison_value(op: &str, value: &mut Value) {
        if !mutated(op) {
            return;
        }
        let before = value.clone();
        poison(value);
        if *value == before {
            trace_unchanged(op);
        } else if is_acknowledgement(&before) {
            trace_abi_operation(&format!("~ack:{op}"), "{}");
        }
    }

    fn trace_unchanged(op: &str) {
        trace_abi_operation(&format!("~nochange:{op}"), "{}");
    }

    fn poison(value: &mut Value) {
        match value {
            Value::String(text) => *text = "~MUTATED".to_string(),
            Value::Number(number) => {
                if let Some(int) = number.as_i64() {
                    *value = json!(int.wrapping_add(7919));
                } else if let Some(float) = number.as_f64() {
                    *value = json!(float + 7919.5);
                }
            }
            Value::Bool(flag) => *flag = !*flag,
            Value::Array(items) => items.iter_mut().for_each(poison),
            Value::Object(map) => map.values_mut().for_each(poison),
            Value::Null => {}
        }
    }

    /// True when an answer carries nothing but booleans (`{"cleared":true}`): an acknowledgement, not data. Wrappers over such
    /// operations return no value, so their only Rust-derived behaviour is success or failure, which the fault hook covers.
    fn is_acknowledgement(value: &Value) -> bool {
        match value {
            Value::Bool(_) | Value::Null => true,
            Value::Object(map) => !map.is_empty() && map.values().all(is_acknowledgement),
            _ => false,
        }
    }
}
