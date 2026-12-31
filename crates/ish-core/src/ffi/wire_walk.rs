//! The host supplies reflection facts for each value on a wire walk. Rust owns
//! the container count and the rule for repeated pointer identities.

use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn plan(input: Value, max_depth: usize) -> Result<Value, String> {
    let path = input.as_array().ok_or("the wire walk must be a list")?;
    let mut pointers = HashSet::new();
    let mut depth = 0;
    // Pointers in a row since the last container: a chain of distinct pointers holds no container and repeats no identity.
    let mut pointers_in_a_row = 0;
    for node in path {
        let kind = node["kind"]
            .as_str()
            .ok_or("a walked value must have a kind")?;
        if matches!(kind, "map" | "slice" | "array" | "struct") {
            depth += 1;
            pointers_in_a_row = 0;
        } else if kind == "ptr" {
            pointers_in_a_row += 1;
        }
        if depth > max_depth
            || pointers_in_a_row > max_depth
            || node["pointer"]
                .as_str()
                .is_some_and(|pointer| !pointers.insert(pointer))
        {
            return Err("wire walk exceeds its depth or contains a cycle".into());
        }
    }
    Ok(json!({"containers": depth}))
}

/// Decode host code units before a host codec can replace invalid text.
pub(super) fn text(input: Value, utf16: bool) -> Result<Value, String> {
    let text = if utf16 {
        String::from_utf16(&serde_json::from_value::<Vec<u16>>(input).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?
    } else {
        String::from_utf8(serde_json::from_value::<Vec<u8>>(input).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?
    };
    let mut quoted = String::from("\"");
    for unit in text.encode_utf16() {
        if unit == 32 || (unit <= 127 && (unit as u8).is_ascii_alphanumeric()) {
            quoted.push(char::from_u32(u32::from(unit)).unwrap());
        } else {
            use std::fmt::Write;
            write!(quoted, "\\u{unit:04x}").unwrap();
        }
    }
    quoted.push('"');
    Ok(json!({"text": text, "quoted": quoted}))
}

#[cfg(test)]
mod text_tests {
    use super::text;
    use serde_json::json;

    #[test]
    fn host_text_is_validated_and_quoted_by_rust() {
        assert_eq!(
            text(json!([65, 0xD83D, 0xDE00]), true).unwrap()["quoted"],
            json!(r#""A\ud83d\ude00""#)
        );
        assert!(text(json!([0xD800]), true).is_err());
        assert!(text(json!([0xFF]), false).is_err());
        assert_eq!(text(json!([65, 66]), false).unwrap()["text"], "AB");
    }
}

#[cfg(test)]
mod tests {
    use super::plan;
    use serde_json::json;

    #[test]
    fn a_chain_of_distinct_pointers_ends_at_the_depth_limit() {
        // `y := x; x = &y`, over and over: each level is an interface holding a new pointer.
        let chain = |pointers: usize| {
            (0..pointers)
                .flat_map(|at| {
                    [
                        json!({"kind":"interface"}),
                        json!({"kind":"ptr","pointer":at.to_string()}),
                    ]
                })
                .collect::<Vec<_>>()
        };
        assert!(plan(json!(chain(3)), 3).is_ok());
        assert!(plan(json!(chain(4)), 3).is_err());
        // A container starts the count again.
        let mut path = chain(3);
        path.push(json!({"kind":"struct"}));
        path.extend((10..13).map(|at| json!({"kind":"ptr","pointer":at.to_string()})));
        assert!(plan(json!(path), 3).is_ok());
    }

    #[test]
    fn counts_containers_and_rejects_repeated_pointers() {
        assert_eq!(
            plan(
                json!([{"kind":"ptr","pointer":"1"},{"kind":"struct"},{"kind":"slice"}]),
                2
            )
            .unwrap(),
            json!({"containers":2})
        );
        assert!(plan(json!([{"kind":"struct"},{"kind":"slice"}]), 1).is_err());
        assert!(plan(
            json!([{"kind":"ptr","pointer":"1"},{"kind":"ptr","pointer":"1"}]),
            2
        )
        .is_err());
    }
}
