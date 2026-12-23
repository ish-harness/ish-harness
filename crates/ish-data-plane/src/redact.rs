//! Masking a text that arrives in pieces.
//!
//! [`SecretMasker::mask`] sees a whole text. A piece of one may end inside a secret, and masking
//! each piece by itself would show both halves. [`StreamMasker`] therefore holds back the end of
//! what it was given from the first place where a secret may have begun and not ended: the start
//! of a registered secret, or an unfinished match of one of the masker's patterns. What it lets
//! through is what masking the whole text gives, wherever the pieces were cut. (One thing no
//! stream can do: a value first seen bare and only later recognised by a pattern was already
//! shown the first time.)

use crate::masking::{secret_patterns, SecretMasker};
use regex::Regex;
use std::sync::OnceLock;

/// The most that is held back. A text that needs more (an unclosed quote after `token =`) is
/// not shown from there on: what is held may be a secret, so it is never let go for its size.
pub const MAX_HELD: usize = 64 * 1024;

/// What a registered secret is replaced with while looking for patterns, as masking does it.
const PLACEHOLDER: &str = "[SECRET:000000]";

/// The unfinished forms of the masker's patterns: text up to the end that more text could turn
/// into a match, or make a longer one.
fn open_patterns() -> &'static [Regex] {
    static OPEN: OnceLock<Vec<Regex>> = OnceLock::new();
    OPEN.get_or_init(|| {
        [
            r"(?:sk-[a-zA-Z0-9_-]*|sk|s)\z",
            r"(?:Bearer(?:\s+[a-zA-Z0-9_\-\.]*)?|Beare|Bear|Bea|Be|B)\z",
            r"(?:ghp_[a-zA-Z0-9]{0,35}|ghp|gh|g)\z",
            r"(?:AKIA[0-9A-Z]{0,15}|AKI|AK|A)\z",
            concat!(
                r#"(?i)(?:(?:api[_-]?key|secret|password|token)\s*(?:[:=]\s*(?:['"][^'"]*)?)?"#,
                r"|api[_-]?(?:ke?)?|ap?",
                r"|secre|secr|sec|se|s",
                r"|passwor|passwo|passw|pass|pas|pa|p",
                r"|toke|tok|to|t)\z",
            ),
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("a constant pattern"))
        .collect()
    })
}

/// A text with its registered secrets replaced, and the way back to its own offsets.
struct Replaced {
    text: String,
    /// Where a placeholder starts, and the secret's range in the original.
    shifts: Vec<(usize, usize, usize)>,
}

impl Replaced {
    /// `known`: longest first, the order they are replaced in.
    fn new(text: &str, known: &[String]) -> Self {
        let mut found: Vec<(usize, usize)> = Vec::new();
        let mut gaps = vec![(0, text.len())];
        for secret in known {
            let mut rest = Vec::with_capacity(gaps.len());
            for (mut from, to) in gaps {
                while let Some(at) = text[from..to].find(secret.as_str()) {
                    let at = from + at;
                    rest.push((from, at));
                    found.push((at, at + secret.len()));
                    from = at + secret.len();
                }
                rest.push((from, to));
            }
            gaps = rest;
        }
        found.sort_unstable();
        let mut replaced = String::with_capacity(text.len());
        let mut shifts = Vec::with_capacity(found.len());
        let mut last = 0;
        for (from, to) in found {
            replaced.push_str(&text[last..from]);
            shifts.push((replaced.len(), from, to));
            replaced.push_str(PLACEHOLDER);
            last = to;
        }
        replaced.push_str(&text[last..]);
        Self {
            text: replaced,
            shifts,
        }
    }

    /// The original offset of `at`; inside a placeholder, the secret's start or (`end`) its end.
    fn original(&self, at: usize, end: bool) -> usize {
        let shift = self.shifts.iter().rev().find(|(start, _, _)| *start <= at);
        shift.map_or(at, |(start, from, to)| {
            match at.checked_sub(start + PLACEHOLDER.len()) {
                Some(after) => to + after,
                None if end && at > *start => *to,
                None => *from,
            }
        })
    }

    /// Where the earliest unfinished pattern begins, in the original.
    fn open(&self) -> Option<usize> {
        open_patterns()
            .iter()
            .filter_map(|open| open.find(&self.text))
            .map(|begun| self.original(begun.start(), false))
            .min()
    }
}

/// The longest prefix of `text` whose masking no later text can change.
fn settled(masker: &SecretMasker, text: &str) -> usize {
    let known: Vec<String> = masker
        .known_secrets()
        .into_iter()
        .filter(|secret| !secret.is_empty())
        .collect();
    let replaced = Replaced::new(text, &known);
    let mut cut = replaced.open().unwrap_or(text.len());
    // Every place where a registered secret may have begun. What stands before it is looked at
    // as a text that goes on with a secret: a quoted value may hold one.
    let mut begun: Vec<usize> = known
        .iter()
        .flat_map(|secret| {
            let sizes = secret.char_indices().map(|(at, _)| at).skip(1);
            sizes
                .filter(|size| *size <= text.len() && text.ends_with(&secret[..*size]))
                .map(|size| text.len() - size)
        })
        .collect();
    begun.sort_unstable();
    begun.dedup();
    for at in begun {
        cut = cut.min(at);
        if let Some(open) = Replaced::new(&text[..at], &known).open() {
            cut = cut.min(open);
        }
    }
    // A finished secret is never cut in two.
    let mut whole: Vec<(usize, usize)> = replaced
        .shifts
        .iter()
        .map(|(_, from, to)| (*from, *to))
        .collect();
    for (pattern, _) in secret_patterns() {
        whole.extend(pattern.find_iter(&replaced.text).map(|m| {
            (
                replaced.original(m.start(), false),
                replaced.original(m.end(), true),
            )
        }));
    }
    while let Some((from, _)) = whole.iter().find(|(from, to)| *from < cut && cut < *to) {
        cut = *from;
    }
    cut
}

/// Masks one stream of text. Without a [`SecretMasker`] it passes everything through, as a run
/// without one does.
pub struct StreamMasker {
    masker: Option<SecretMasker>,
    provenance: String,
    held: String,
    stopped: bool,
}

impl StreamMasker {
    /// `provenance`: the tool the text comes from, noted with every secret found in it.
    pub fn new(masker: Option<SecretMasker>, provenance: &str) -> Self {
        Self {
            masker,
            provenance: provenance.to_string(),
            held: String::new(),
            stopped: false,
        }
    }

    /// Take the next piece and return what can be shown now, masked.
    pub fn push(&mut self, text: &str) -> String {
        if self.stopped {
            return String::new();
        }
        let Some(masker) = &self.masker else {
            return text.to_string();
        };
        self.held.push_str(text);
        let rest = self.held.split_off(settled(masker, &self.held));
        let ready = std::mem::replace(&mut self.held, rest);
        if self.held.len() > MAX_HELD {
            self.held = String::new();
            self.stopped = true;
        }
        masker.mask_with_provenance(&ready, &self.provenance)
    }

    /// The text ended here: the rest of it, masked.
    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.held);
        match &self.masker {
            Some(masker) => masker.mask_with_provenance(&rest, &self.provenance),
            None => rest,
        }
    }

    /// Forget what is held, because the text goes on elsewhere. Returns how many bytes that was.
    pub fn discard(&mut self) -> usize {
        std::mem::take(&mut self.held).len()
    }

    /// Bytes held back.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// More than [`MAX_HELD`] had to be held back: nothing more is let through.
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// The length of the longest registered secret.
    pub fn longest_secret(&self) -> usize {
        let known = self.masker.as_ref().map(SecretMasker::known_secrets);
        known
            .and_then(|known| known.first().map(String::len))
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masker() -> SecretMasker {
        SecretMasker::new(vec![
            "hunter2-hunter2".into(),
            "hunter2-hunter2-long".into(),
            "xyz-secret-sk".into(),
            "line one\nline two".into(),
            "käse-größe-ü".into(),
            "'quoted'".into(),
        ])
    }

    const TEXTS: &[&str] = &[
        "plain text with nothing in it, password reset done\n",
        "a hunter2-hunter2 b hunter2-hunter2-long c hunter2-hunter2-lo",
        "xyz-secret-sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaa and xyz-secret-sk",
        "key sk-abcdefghijklmnopqrstuvwxyz0123 end sk-short sk-",
        "Authorization: Bearer abcdefghijklmnopqrstuvwxyz.0123 ok Bearer short",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789tail ghp_no",
        "AKIAABCDEFGHIJKLMNOP and AKIAABC",
        "API_KEY = \"value-with spaces 123\" api-key:'short' token=\"open value goes on",
        "one line one\nline two three, käse-größe-ü. größe",
        "password=\"ab'quoted'cdefgh\" and secret : 'sk-abcdefghijklmnopqrstuvwxyz'",
        "Bearer hunter2-hunter2-long-abcdefghijklmnopqrstuvw tokentokentoken",
        "[SECRET:abcdef] password=\"[SECRET:abcdef]\"",
    ];

    /// Every text cut at every pair of places.
    #[test]
    fn a_text_cut_anywhere_is_masked_as_the_whole_text_is() {
        for text in TEXTS {
            let masker = masker();
            // The whole first, so what the patterns find has the same name both times.
            let whole = masker.mask(text);
            let cuts: Vec<usize> = (0..=text.len())
                .filter(|at| text.is_char_boundary(*at))
                .collect();
            for (n, first) in cuts.iter().enumerate() {
                for second in &cuts[n..] {
                    let mut stream = StreamMasker::new(Some(masker.clone()), "bash");
                    let mut out = stream.push(&text[..*first]);
                    out += &stream.push(&text[*first..*second]);
                    out += &stream.push(&text[*second..]);
                    out += &stream.finish();
                    assert_eq!(out, whole, "cut at {first} and {second}");
                }
            }
        }
    }

    /// A masker that has not seen the text: no piece of a secret is let through on the way.
    #[test]
    fn a_secret_found_by_its_form_is_masked_when_it_comes_char_by_char() {
        for (text, secret) in [
            (
                "k sk-abcdefghijklmnopqrstuvwxyz0123 end",
                "sk-abcdefghijklmnopqrstuvwxyz0123",
            ),
            (
                "Bearer abcdefghijklmnopqrstuvwxyz.0 end",
                "abcdefghijklmnopqrstuvwxyz.0",
            ),
            (
                "ghp_abcdefghijklmnopqrstuvwxyz0123456789 end",
                "abcdefghijklmnopqrstuvwxyz0123456789",
            ),
            ("AKIAABCDEFGHIJKLMNOP end", "AKIAABCDEFGHIJKLMNOP"),
            ("ApiKey: 'one two three' end", "one two three"),
        ] {
            let mut stream = StreamMasker::new(Some(SecretMasker::default()), "bash");
            let mut out = String::new();
            for c in text.chars() {
                out += &stream.push(&c.to_string());
                assert!(!out.contains(&secret[..4]), "{out}");
            }
            out += &stream.finish();
            assert!(!out.contains(secret), "{out}");
            assert!(out.contains("[SECRET:") && out.ends_with(" end"), "{out}");
        }
    }

    #[test]
    fn ordinary_text_is_shown_at_once() {
        let mut stream = StreamMasker::new(Some(masker()), "bash");
        assert_eq!(stream.push("compiling 1 of 9\n"), "compiling 1 of 9\n");
        assert_eq!(stream.held(), 0);
        let mut none = StreamMasker::new(None, "bash");
        assert_eq!(none.push("hunter2-hun"), "hunter2-hun");
        assert_eq!(none.longest_secret(), 0);
        assert_eq!(stream.longest_secret(), "hunter2-hunter2-long".len());
    }

    #[test]
    fn a_hold_that_grows_too_long_ends_the_stream_and_is_not_let_go() {
        let mut stream = StreamMasker::new(Some(masker()), "bash");
        let mut out = stream.push("before token = \"");
        for _ in 0..MAX_HELD / 1000 + 2 {
            out += &stream.push(&"v".repeat(1000));
        }
        assert!(stream.is_stopped());
        out += &stream.push("\" after");
        out += &stream.finish();
        assert_eq!(out, "before ");
    }

    #[test]
    fn what_is_held_can_be_dropped() {
        let mut stream = StreamMasker::new(Some(masker()), "bash");
        assert_eq!(stream.push("a hunter2-"), "a ");
        assert_eq!(stream.discard(), "hunter2-".len());
        assert_eq!(stream.push("new\n"), "new\n");
    }
}
