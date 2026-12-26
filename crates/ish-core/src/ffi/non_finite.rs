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

pub(super) fn token(marker: &str) -> Option<&'static str> {
    MARKS
        .iter()
        .find(|(mark, _)| *mark == marker)
        .map(|(_, token)| *token)
}

/// `text`, a JSON text, with every mark that stands outside a string written as its bare token.
pub(super) fn bare_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut rest, mut in_string, mut escaped) = (text, false, false);
    while let Some(ch) = rest.chars().next() {
        if in_string {
            in_string = escaped || ch != '"';
            escaped = !escaped && ch == '\\';
        } else if ch == '"' {
            in_string = true;
        } else if let Some((mark, token)) = MARKS.iter().find(|(mark, _)| rest.starts_with(mark)) {
            out.push_str(token);
            rest = &rest[mark.len()..];
            continue;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::bare_tokens;

    #[test]
    fn non_finite_values_have_their_wire_tokens() {
        for (value, expected) in [
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(super::marker(value).and_then(super::token), Some(expected));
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
