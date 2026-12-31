//! How a host that cannot write a bare `NaN` or `Infinity` carries one: as a number literal no float is written as, which
//! the `BareTokens` answer of `ish_ffi_union_variant` then writes as the bare token. A string is never changed.

/// The literals and the tokens they stand for.
const MARKS: [(&str, &str); 3] = [
    ("1e+9001", "NaN"),
    ("1e+9002", "Infinity"),
    ("1e+9003", "-Infinity"),
];

/// The wire marker for a non-finite float.
pub(super) fn marker(value: f64) -> Option<&'static str> {
    if value.is_nan() {
        Some(MARKS[0].0)
    } else if value == f64::INFINITY {
        Some(MARKS[1].0)
    } else if value == f64::NEG_INFINITY {
        Some(MARKS[2].0)
    } else {
        None
    }
}

/// `text`, a JSON text, with every mark that stands outside a string written as its bare token.
pub(super) fn bare_tokens(text: &str) -> String {
    swapped(text, MARKS)
}

/// `text` with every bare token outside a string written as its mark, so that it parses.
pub(super) fn token_marks(text: &str) -> String {
    swapped(text, MARKS.map(|(mark, token)| (token, mark)))
}

fn swapped(text: &str, table: [(&str, &str); 3]) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut rest, mut in_string, mut escaped) = (text, false, false);
    while let Some(ch) = rest.chars().next() {
        if in_string {
            in_string = escaped || ch != '"';
            escaped = !escaped && ch == '\\';
        } else if ch == '"' {
            in_string = true;
        } else if let Some((mark, token)) = table.iter().find(|(from, _)| rest.starts_with(from)) {
            out.push_str(token);
            rest = &rest[mark.len()..];
            continue;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// The marks a host writes a float's bits under, by the float's width in bytes: a number no float is written as.
const FLOATS: [(&str, u8); 2] = [("e+9998", 8), ("e+9994", 4)];

/// The text of the float of `width` bytes with `bits`: with the fraction part a whole float keeps (150.0), so it is read as a float; a float
/// that is not finite is its mark.
fn float_text(bits: u64, width: u8) -> String {
    let value = match width {
        8 => f64::from_bits(bits),
        _ => f64::from(f32::from_bits(bits as u32)),
    };
    match (marker(value), width) {
        (Some(mark), _) => mark.to_owned(),
        (None, 8) => serde_json::Value::from(value).to_string(),
        (None, _) => serde_json::to_string(&(value as f32)).unwrap_or_default(),
    }
}

/// `text`, a JSON text, with every float a host wrote as its bits written as the float.
pub(super) fn floats(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (bytes, mut copied, mut at) = (text.as_bytes(), 0, 0);
    let mut in_string = false;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if in_string => at += 1,
            b'"' => in_string = !in_string,
            b'0'..=b'9' if !in_string => {
                let end = at
                    + bytes[at..]
                        .iter()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                let mark = FLOATS
                    .iter()
                    .find(|(mark, _)| text[end..].starts_with(mark));
                if let (Some((mark, width)), Ok(bits)) = (mark, text[at..end].parse::<u64>()) {
                    out.push_str(&text[copied..at]);
                    out.push_str(&float_text(bits, *width));
                    copied = end + mark.len();
                    at = copied;
                    continue;
                }
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::{bare_tokens, floats};

    #[test]
    fn a_float_written_as_its_bits_is_written_as_the_float() {
        let bits = |value: f64| format!("{}e+9998", value.to_bits());
        let single = format!("{}e+9994", 0.1f32.to_bits());
        let text = format!(
            r#"{{"{}":[{},{},{},{single},12,"a\"{}"]}}"#,
            bits(1.5),
            bits(150.0),
            bits(-0.5),
            bits(f64::NAN),
            bits(2.0)
        );
        let written = format!(
            r#"{{"{}":[150.0,-0.5,1e+9001,0.1,12,"a\"{}"]}}"#,
            bits(1.5),
            bits(2.0)
        );
        assert_eq!(floats(&text), written);
    }

    #[test]
    fn non_finite_values_have_their_wire_marks() {
        for (value, expected) in [
            (f64::NAN, "1e+9001"),
            (f64::INFINITY, "1e+9002"),
            (f64::NEG_INFINITY, "1e+9003"),
        ] {
            assert_eq!(super::marker(value), Some(expected));
        }
        assert_eq!(super::marker(1.0), None);
    }

    #[test]
    fn marks_outside_strings_become_bare_tokens_and_strings_are_kept() {
        assert_eq!(
            bare_tokens(r#"{"1e+9001":[1e+9001,1e+9002,1e+9003,"a\"1e+9001",1.5]}"#),
            r#"{"1e+9001":[NaN,Infinity,-Infinity,"a\"1e+9001",1.5]}"#
        );
        assert_eq!(bare_tokens(r#"["\\",1e+9001]"#), r#"["\\",NaN]"#);
    }
}
