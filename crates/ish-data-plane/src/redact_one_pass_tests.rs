//! Many values are found in one pass over a text; what is masked must be what searching it for each value
//! in turn gives.

use super::*;

/// [`Replaced::new`], one value after another.
fn each_replaced(text: &str, known: &Values) -> Replaced {
    let held = placeholders(text);
    let mut found: Vec<(usize, usize)> = Vec::new();
    let mut gaps = vec![(0, text.len())];
    for secret in known.iter() {
        let mut rest = Vec::with_capacity(gaps.len());
        for (mut from, to) in gaps {
            let mut look = from;
            while let Some(at) = text[look..to].find(secret.as_str()) {
                let at = look + at;
                look = at + secret.len();
                let stands_for = secret.len() < MIN_KNOWN && in_placeholder(&held, at, look);
                if !stands_for
                    && !inside_a_word(&known.before, text, at, look)
                    && known.hides(secret, text, at, look)
                {
                    rest.push((from, at));
                    found.push((at, look));
                    from = look;
                }
            }
            rest.push((from, to));
        }
        gaps = rest;
    }
    Replaced::replacing(text, found)
}

/// [`secret_places`], one value after another and every place kept.
fn each_places(known: &Values, text: &str) -> Vec<(usize, usize)> {
    let replaced = each_replaced(text, known);
    let mut places: Vec<(usize, usize)> = replaced.shifts.iter().map(|s| (s.1, s.2)).collect();
    let mut values: Vec<String> = Vec::new();
    for (_, secret) in secret_forms(&replaced.text) {
        let value = &replaced.text[secret.clone()];
        if is_masked(value) {
            continue;
        }
        places.push((
            replaced.original(secret.start, false),
            replaced.original(secret.end, true),
        ));
        if value.len() >= MIN_KNOWN && !value.contains(REDACTED) {
            values.push(value.to_string());
        }
    }
    for value in &values {
        let name = names_a_value(value) && !known.iter().any(|one| one == value);
        let found = text.match_indices(value.as_str());
        let found = found.map(|(at, value)| (at, at + value.len()));
        places.extend(
            found.filter(|(from, to)| !name || !stands_as_name(&known.before, text, *from, *to)),
        );
    }
    places.sort_unstable();
    places
}

/// A fixed sequence of pseudo-random numbers.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn joined(&mut self, parts: &[&str], count: usize) -> String {
        (0..count).map(|_| parts[self.below(parts.len())]).collect()
    }
}

#[test]
fn many_values_are_masked_as_each_in_turn_would_be() {
    const PARTS: [&str; 16] = [
        "a",
        "a",
        "aaaa",
        "ab",
        "abab",
        "b",
        " ",
        "=",
        "\"",
        "token=",
        "token=\"",
        "password",
        "password=",
        "[redacted]",
        "é",
        "\n",
    ];
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut indexed, mut changed) = (0, 0);
    for case in 0..1500 {
        let count = 1 + random.below(80);
        let mut values: Vec<String> = (0..count)
            .map(|_| {
                let parts = 1 + random.below(5);
                random.joined(&PARTS, parts)
            })
            .collect();
        // Enough more, found nowhere, for the values to be indexed.
        if case % 2 == 0 {
            values.extend((0..4000).map(|at| format!("elsewhere-{at}")));
        }
        let redactor = Redactor::new(values);
        let parts = 1 + random.below(60);
        let text = random.joined(&PARTS, parts);
        let known = redactor.values();
        let (places, _) = secret_places(&known, &text, &MaskBudget::unlimited());
        indexed += usize::from(known.index.get().is_some());
        let expected = each_places(&known, &text);
        let mut start = random.below(text.len() + 1);
        while !text.is_char_boundary(start) {
            start -= 1;
        }
        for start in [0, start] {
            let masked = hidden(&text, &places, start);
            assert_eq!(masked, hidden(&text, &expected, start), "{case}: {text:?}");
        }
        changed += usize::from(!places.is_empty());
        assert_eq!(
            Replaced::new(&text, &known).text,
            each_replaced(&text, &known).text,
            "{case}: {text:?}"
        );
    }
    assert!(indexed > 500 && changed > 500, "{indexed} {changed}");
}

/// About a megabyte of different assignments, as one attribute of an ingest request may hold.
fn assignments() -> String {
    (0..61_000)
        .map(|at| format!("token=\"a{at:07}\" "))
        .collect()
}

#[test]
fn different_values_are_searched_for_in_one_pass() {
    let text = assignments();
    let budget = MaskBudget::new(8 * text.len(), None);
    let masked = Redactor::default().mask_within(&text, &budget);
    let masked = masked.expect("within eight steps a byte");
    assert!(masked.starts_with(r#"token="[redacted]" token="[redacted]" "#));
    assert!(!masked.contains("a00"));
    assert!(budget.used() >= text.len());
}

#[test]
fn members_that_name_their_secrets_are_searched_in_one_pass() {
    let members: Vec<Value> = (0..20_000)
        .map(|at| serde_json::json!({ "token": format!("value-number-{at:07}") }))
        .collect();
    let mut value = Value::Array(members);
    let length = value.to_string().len();
    let budget = MaskBudget::new(8 * length, None);
    let changed = Redactor::default().mask_value_within(&mut value, &budget);
    assert_eq!(changed, Ok(true));
    assert!(!value.to_string().contains("value-number"));
}

#[test]
fn masking_stops_when_its_budget_is_spent() {
    // Values inside one another: their places are far more than the text is long.
    let redactor = Redactor::new((8..600).map(|length| "a".repeat(length)));
    let text = "a".repeat(100_000);
    let budget = MaskBudget::new(4 * text.len(), None);
    assert_eq!(redactor.mask_within(&text, &budget), Err(OverBudget));
    assert!(budget.used() < 8 * text.len());
    let past = MaskBudget::new(usize::MAX, Some(std::time::Instant::now()));
    assert_eq!(redactor.mask_within("plain", &past), Err(OverBudget));
}

#[test]
fn a_short_known_value_reads_a_text_for_its_placeholders_once() {
    let redactor = Redactor::new(["k9".to_string()]);
    let text = "k9 ".repeat(1_000) + &"xk9 ".repeat(1_000);
    let before = PLACEHOLDER_READS.with(std::cell::Cell::get);
    assert_eq!(redactor.mask(&text).matches(REDACTED).count(), 1_000);
    assert_eq!(PLACEHOLDER_READS.with(std::cell::Cell::get) - before, 1);
    // nothing but parts of words: the text is not read at all
    let before = PLACEHOLDER_READS.with(std::cell::Cell::get);
    let words = "xk9 ".repeat(1_000);
    assert_eq!(redactor.mask(&words), words);
    assert_eq!(PLACEHOLDER_READS.with(std::cell::Cell::get), before);
}

#[test]
fn a_stream_that_stops_after_an_overdue_part_holds_nothing() {
    let mut stream = StreamRedactor::new(&Redactor::default());
    stream.push("token = \"");
    assert!(!stream.overdue().is_empty());
    for _ in 0..66 {
        stream.push(&"v".repeat(1_000));
    }
    assert!(stream.is_stopped());
    assert_eq!(stream.held(), 0);
    assert_eq!(stream.discard(), 0);
}
