//! Hiding secrets in what a session stores, shows and gives to its model.
//!
//! A [`Redactor`] knows some values (the agent's keys, the values of its secret variables) and the
//! forms every secret of a kind has. What it finds becomes `[redacted]`, or, in a file whose
//! positions must stay valid, a `*` for each byte. Nothing can be turned back.
//!
//! [`StreamRedactor`] does the same for a text that arrives in pieces. A piece may end inside a
//! secret, and masking each piece by itself would show both halves. It therefore holds back the
//! end of what it was given from the first place where a secret may have begun and not ended: the
//! start of a known value, or an unfinished match of one of the forms. What it lets through is what
//! masking the whole text gives, wherever the pieces were cut. (One thing no stream can do: a value
//! first seen bare and only later recognised by its form was already shown the first time.)

use crate::mask_budget::{MaskBudget, OverBudget};
use crate::masking::{
    beside_a_name, half_masked, hits, inside_a_word, joined, names_a_secret, names_a_value,
    open_named_value, secret_forms, stands_as_name, SecretMasker,
};
use aho_corasick::AhoCorasick;
use parking_lot::RwLock;
use regex::Regex;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

/// What a secret is replaced with.
pub const REDACTED: &str = "[redacted]";

/// A learnt value shorter than this is ignored: it would hide ordinary words. One that a
/// [`SecretMasker`] was given is hidden whatever its length.
pub const MIN_KNOWN: usize = 8;

/// The shortest value hidden in all of a payload ([`Redactor::mask_value`]), which also holds ids, times
/// and words with a meaning.
const MIN_IN_VALUES: usize = 6;

/// The most that is held back. A text that needs more (an unclosed quote after `token =`) is
/// not shown from there on: what is held may be a secret, so it is never let go for its size.
pub const MAX_HELD: usize = 64 * 1024;

/// A known value this long tells a file that holds it from one that holds the same word.
const TELLING: usize = 16;

/// Which of [`open_patterns`] begins with a name that is not secret itself.
const NAMED: usize = 4;

/// Which of [`open_patterns`] waits for the end of a private key.
const KEY_BLOCK: usize = 5;

/// The longest text from the beginning of a private key that may still turn out to be one because its end
/// follows: more than twice the largest keys in use. What is longer, and is not the text of a key, only
/// mentions the beginning of one.
const LONGEST_KEY: usize = MAX_HELD / 2;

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
                r#"(?i)(?:(?:api[_-]?key|secret|password|token)['"]?\s*(?:[:=]\s*)?"#,
                r"|api[_-]?(?:ke?)?|ap?",
                r"|secre|secr|sec|se|s",
                r"|passwor|passwo|passw|pass|pas|pa|p",
                r"|toke|tok|to|t)\z",
            ),
            concat!(
                r"(?:-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----(?:-{0,4}[^-])*",
                r"(?:-{0,4}|-----(?:E|EN|END|END [A-Z0-9 ]*-{0,4})?)",
                r"|-----(?:B|BE|BEG|BEGI|BEGIN|BEGIN [A-Z0-9 ]*-{0,4})|-{1,5})\z",
            ),
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("a constant pattern"))
        .collect()
    })
}

/// Where the unfinished form `index` of [`open_patterns`] begins in `text`.
fn open_at(index: usize, text: &str) -> Option<usize> {
    static BODY: OnceLock<Regex> = OnceLock::new();
    let body = BODY.get_or_init(|| {
        Regex::new(concat!(
            r"\A-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----",
            r"(?:\\[rn]|[A-Za-z0-9+/=\s])*[A-Za-z0-9+/=]{40}(?:\\[rn]|[A-Za-z0-9+/=\s])*",
            r"(?:-{0,5}|-----(?:E|EN|END|END [A-Z0-9 ]*-{0,4}))\z",
        ))
        .expect("a constant pattern")
    });
    let open = &open_patterns()[index];
    // A quoted value goes on to the quote of its kind, whatever stands in it.
    if index == NAMED {
        let value = open_named_value(text).map(|(name, _)| name);
        let name = open.find(text).map(|name| name.start());
        return value.into_iter().chain(name).min();
    }
    let mut begun = open.find(text)?;
    // A block this long with other text in it is no key: a later beginning may be.
    while index == KEY_BLOCK && begun.len() > LONGEST_KEY && !body.is_match(begun.as_str()) {
        begun = open.find_at(text, begun.start() + 1)?;
    }
    Some(begun.start())
}

/// Up to this many values are searched one by one.
const UNINDEXED: usize = 32;

/// As many values times bytes of text are searched one by one before an index is worth building.
const ONE_BY_ONE: usize = 1 << 16;

/// Calls `found` with every place [`str::match_indices`] gives for each of `values`, none of them empty. With
/// an `index` of `values` the text is read once, however many they are.
fn each_place<S: AsRef<str>>(
    values: &[S],
    index: Option<&AhoCorasick>,
    text: &str,
    budget: &MaskBudget,
    mut found: impl FnMut(usize, usize, usize),
) {
    let Some(index) = index else {
        for (value, one) in values.iter().map(AsRef::as_ref).enumerate() {
            if one.is_empty() || !budget.charge(text.len() + 1) {
                continue;
            }
            for (at, one) in text.match_indices(one) {
                found(value, at, at + one.len());
            }
        }
        return;
    };
    if !budget.charge(text.len() + 1) {
        return;
    }
    // Where the last place of a value ended: a value is not found overlapping itself.
    let mut ends: HashMap<usize, usize> = HashMap::new();
    for one in index.find_overlapping_iter(text) {
        if !budget.charge(1) {
            return;
        }
        let value = one.pattern().as_usize();
        let end = ends.entry(value).or_default();
        if one.start() >= *end {
            *end = one.end();
            found(value, one.start(), one.end());
        }
    }
}

/// The index of `values`, where searching a text of `length` bytes for each of them would cost more.
fn index_for<S: AsRef<str>>(values: &[S], length: usize) -> Option<AhoCorasick> {
    let many = values.len() > UNINDEXED && values.len().saturating_mul(length) > ONE_BY_ONE;
    // One that cannot be built leaves the values to be searched one by one.
    let values = values.iter().map(AsRef::as_ref);
    many.then(|| AhoCorasick::new(values).ok()).flatten()
}

/// The places of many values in one text, those that overlap kept as one as they are found: their number
/// may be far greater than the text is long.
#[derive(Default)]
struct Spans {
    /// Where one begins, where the first of its places ends, and where it ends. [`hidden`] asks no more.
    spans: Vec<(usize, usize, usize)>,
}

impl Spans {
    /// Add a place. None may end before one added earlier, or each is kept by itself.
    fn add(&mut self, from: usize, to: usize) {
        let (mut from, mut first, mut to) = (from, to, to);
        while let Some(&(start, one, end)) = self.spans.last() {
            if end <= from || to <= start {
                break;
            }
            self.spans.pop();
            (from, first) = (from, first).min((start, one));
            to = to.max(end);
        }
        self.spans.push((from, first, to));
    }

    fn places(self) -> impl Iterator<Item = (usize, usize)> {
        self.spans
            .into_iter()
            .flat_map(|(from, first, to)| [(from, first), (from, to)])
    }
}

/// What is looked for in a text.
struct Values {
    /// The longest first.
    all: Vec<String>,
    /// Those of `all` that are hidden everywhere but where they [`stands_as_name`].
    as_names: Vec<String>,
    /// What came before the text, when it is a part of a stream: its last character that says whether a name
    /// follows, and the one after it.
    before: String,
    /// Finds all of `all` in one pass, built when it is first worth it.
    index: OnceLock<Option<AhoCorasick>>,
}

impl Values {
    /// Whether the place `from..to` of `value` in `text` is one to hide.
    fn hides(&self, value: &str, text: &str, from: usize, to: usize) -> bool {
        !self.as_names.iter().any(|one| one == value)
            || !stands_as_name(&self.before, text, from, to)
    }

    /// The places of `values` in `text` that are hidden.
    fn places(&self, text: &str, values: &[&str]) -> Vec<(usize, usize)> {
        let index = index_for(values, text.len());
        let mut spans = Spans::default();
        let mut places = Vec::new();
        let unlimited = MaskBudget::unlimited();
        each_place(
            values,
            index.as_ref(),
            text,
            &unlimited,
            |value, from, to| {
                if inside_a_word(&self.before, text, from, to)
                    || !self.hides(values[value], text, from, to)
                {
                    return;
                }
                match index {
                    Some(_) => spans.add(from, to),
                    None => places.push((from, to)),
                }
            },
        );
        places.extend(spans.places());
        joined(places)
    }

    fn index(&self, length: usize) -> Option<&AhoCorasick> {
        if let Some(built) = self.index.get() {
            return built.as_ref();
        }
        let built = index_for(&self.all, length)?;
        self.index.get_or_init(|| Some(built)).as_ref()
    }
}

impl std::ops::Deref for Values {
    type Target = Vec<String>;

    fn deref(&self) -> &Vec<String> {
        &self.all
    }
}

impl std::ops::DerefMut for Values {
    fn deref_mut(&mut self) -> &mut Vec<String> {
        self.index.take();
        &mut self.all
    }
}

/// Hides secrets. Clones share what they know.
#[derive(Clone, Default)]
pub struct Redactor {
    known: Arc<RwLock<Known>>,
}

#[derive(Clone, Default)]
struct Known {
    values: Vec<String>,
    /// Those of [`names_a_value`] that only a form showed, see [`Values::as_names`].
    shown: Vec<String>,
    /// What these know, now or later, is known too.
    maskers: Vec<SecretMasker>,
}

impl Known {
    /// A secret somebody gave, also one that looks like what stands for one.
    fn add(&mut self, value: String) {
        if !value.is_empty() && !is_placeholder(&value) && !self.values.contains(&value) {
            self.values.push(value);
        }
    }

    /// A value that a form showed.
    fn add_found(&mut self, value: String) {
        if !names_a_value(&value) {
            self.add(value);
        } else if !self.shown.contains(&value) {
            self.shown.push(value);
        }
    }

    /// The secrets of `masker` as it knows them now.
    fn add_of(&mut self, masker: &SecretMasker) {
        let (values, shown) = masker.every_secret();
        values.into_iter().for_each(|value| self.add(value));
        shown.into_iter().for_each(|value| self.add_found(value));
    }

    fn follow(&mut self, masker: &SecretMasker) {
        // One that nobody else has learns nothing more: its secrets are enough.
        let (kept, last) = std::mem::take(&mut self.maskers)
            .into_iter()
            .partition(|one| !one.is_last());
        self.maskers = kept;
        last.iter().for_each(|one| self.add_of(one));
        if !self.maskers.iter().any(|one| one.is_same(masker)) {
            self.maskers.push(masker.clone());
        }
    }

    /// The longest first: one may begin with another.
    fn all(&self) -> Values {
        let mut all = self.values.clone();
        let mut shown = self.shown.clone();
        for (values, found) in self.maskers.iter().map(SecretMasker::every_secret) {
            all.extend(values);
            shown.extend(found);
        }
        // One that somebody registered is hidden wherever it stands.
        shown.retain(|value| !all.contains(value));
        all.extend(shown.iter().cloned());
        all.retain(|value| !value.is_empty() && !is_placeholder(value));
        all.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        all.dedup();
        Values {
            all,
            as_names: shown,
            before: String::new(),
            index: OnceLock::new(),
        }
    }
}

/// One that hides what `masker` knows, now or later.
impl From<&SecretMasker> for Redactor {
    fn from(masker: &SecretMasker) -> Self {
        let new = Self::default();
        new.follow(masker);
        new
    }
}

/// Never what it knows.
impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor").finish_non_exhaustive()
    }
}

impl Redactor {
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        let new = Self::default();
        new.learn(values);
        new
    }

    /// Know these values too: secrets somebody gave, each hidden however short it is. A blank one is none.
    pub fn learn(&self, values: impl IntoIterator<Item = String>) {
        let mut known = self.known.write();
        for value in values.into_iter().filter(|v| !v.trim().is_empty()) {
            known.add(value);
        }
    }

    /// Know what `masker` knows too, also what is registered with it later. `masker` learns nothing: what
    /// only this one knows gets no token.
    pub fn follow(&self, masker: &SecretMasker) {
        self.known.write().follow(masker);
    }

    /// Know what `other` knows too.
    pub fn join(&self, other: &Self) {
        let Known {
            values,
            shown,
            maskers,
        } = other.known.read().clone();
        let mut known = self.known.write();
        values.into_iter().for_each(|value| known.add(value));
        shown.into_iter().for_each(|value| known.add_found(value));
        maskers.iter().for_each(|masker| known.follow(masker));
    }

    /// The known values, the longest first.
    pub fn known(&self) -> Vec<String> {
        self.values().all
    }

    fn values(&self) -> Values {
        self.known.read().all()
    }

    /// Know the values that the forms of a text showed.
    fn learn_found(&self, values: Vec<String>) {
        let mut known = self.known.write();
        values.into_iter().for_each(|value| known.add_found(value));
    }

    /// One that knows what this one knows now; what either learns later stays its own.
    pub fn detached(&self) -> Self {
        Self {
            known: Arc::new(RwLock::new(self.known.read().clone())),
        }
    }

    /// `text` with every secret in it replaced by [`REDACTED`].
    pub fn mask(&self, text: &str) -> String {
        replaced(&self.values(), text).0.into_owned()
    }

    /// [`Self::mask`] that gives up once `budget` is spent.
    pub fn mask_within(&self, text: &str, budget: &MaskBudget) -> Result<String, OverBudget> {
        let masked = replaced_within(&self.values(), text, budget).0;
        budget.check().map(|()| masked.into_owned())
    }

    /// [`Self::mask`] for a text whose end was cut off: what a secret had begun with there is hidden too, by its
    /// form or as the start of a known value. Fewer than four bytes are not taken for one.
    pub fn mask_cut(&self, text: &str) -> String {
        let begun = begins(&self.values(), text);
        match text.len() - begun < 4 {
            true => self.mask(text),
            false => self.mask(&text[..begun]) + REDACTED,
        }
    }

    /// Whether [`Self::mask`] would change `text`.
    pub fn finds(&self, text: &str) -> bool {
        replaced(&self.values(), text).0 != text
    }

    /// Mask every text in `value`, but for known values under six bytes: they could be part of an id. A member
    /// whose name says it is a secret (`password`, `api_key`, ...) is hidden whole when its text is eight bytes
    /// or more, and so is the same text elsewhere in `value`. Whether there was something to mask.
    pub fn mask_value(&self, value: &mut Value) -> bool {
        self.mask_members(value, &MaskBudget::unlimited())
    }

    /// [`Self::mask_value`] that gives up once `budget` is spent; `value` is then not to be used.
    pub fn mask_value_within(
        &self,
        value: &mut Value,
        budget: &MaskBudget,
    ) -> Result<bool, OverBudget> {
        let changed = self.mask_members(value, budget);
        budget.check().map(|()| changed)
    }

    fn mask_members(&self, value: &mut Value, budget: &MaskBudget) -> bool {
        fn mask(known: &Values, value: &mut Value, budget: &MaskBudget) -> bool {
            if !budget.charge(1) {
                return false;
            }
            match value {
                Value::String(text) => {
                    let masked = match replaced_within(known, text, budget).0 {
                        Cow::Owned(masked) if masked != *text => masked,
                        _ => return false,
                    };
                    *text = masked;
                    true
                }
                Value::Array(items) => items
                    .iter_mut()
                    .fold(false, |found, item| mask(known, item, budget) | found),
                Value::Object(members) => {
                    let named = mask_names(members, &|name| {
                        replaced_within(known, name, budget).0.into_owned()
                    });
                    members.iter_mut().fold(named, |found, (name, member)| {
                        let changed = match member {
                            Value::String(text) if holds_a_secret(name, text) => {
                                *text = REDACTED.to_string();
                                true
                            }
                            member => mask(known, member, budget),
                        };
                        changed | found
                    })
                }
                _ => false,
            }
        }
        /// The texts of the members that hold a secret by their name.
        fn named_secrets(value: &Value, found: &mut Vec<String>) {
            match value {
                Value::Array(items) => items.iter().for_each(|item| named_secrets(item, found)),
                Value::Object(members) => {
                    for (name, member) in members {
                        match member {
                            Value::String(text) if holds_a_secret(name, text) => {
                                found.push(text.clone())
                            }
                            member => named_secrets(member, found),
                        }
                    }
                }
                _ => {}
            }
        }
        let mut known = self.values();
        known.retain(|one| one.len() >= MIN_IN_VALUES);
        let mut named = Vec::new();
        named_secrets(value, &mut named);
        named.retain(|one| !names_a_value(one));
        if !named.is_empty() {
            known.extend(named);
            known.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            known.dedup();
        }
        mask(&known, value, budget)
    }

    /// `text` with a `*` for each byte of what [`Self::mask`] would replace, so that positions in
    /// it stay those of `text`.
    pub fn mask_in_place(&self, text: &str) -> String {
        self.mask_part(text, &mut Vec::new())
    }

    /// [`Self::mask_in_place`] for one part of a longer text. `found` holds what the parts looked
    /// at so far showed to be secret by its form; it is masked in this part too, and what this
    /// part shows is added.
    pub fn mask_part(&self, text: &str, found: &mut Vec<String>) -> String {
        let mut known = self.values();
        let mut seen: HashSet<String> = found.iter().cloned().collect();
        for (_, hit) in hits(text) {
            if seen.insert(hit.to_string()) {
                found.push(hit.to_string());
            }
        }
        for value in found.iter() {
            if names_a_value(value) && !known.contains(value) {
                known.as_names.push(value.clone());
            }
        }
        let all = known.iter().chain(found.iter()).map(String::as_str);
        let mut places = known.places(text, &all.collect::<Vec<_>>());
        places.extend(half_masked(text, known.iter()));
        let mut masked = String::with_capacity(text.len());
        let mut done = 0;
        for (from, to) in joined(places) {
            masked.push_str(&text[done..from]);
            masked.extend(std::iter::repeat_n('*', to - from));
            done = to;
        }
        masked.push_str(&text[done..]);
        masked
    }

    /// How many bytes at the beginning of `text`, whose own beginning is lost, are the end of a
    /// known value. Fewer than four are not taken for one.
    pub fn cut_secret_at_start(&self, text: &[u8]) -> usize {
        self.cut(|secret, length| text.starts_with(&secret[secret.len() - length..]))
    }

    /// How many bytes at the end of `text`, which goes on later, are the beginning of a known
    /// value. Fewer than four are not taken for one.
    pub fn cut_secret_at_end(&self, text: &[u8]) -> usize {
        self.cut(|secret, length| text.ends_with(&secret[..length]))
    }

    fn cut(&self, there: impl Fn(&[u8], usize) -> bool) -> usize {
        let known = self.known();
        let longest = |secret: &String| {
            let secret = secret.as_bytes();
            (4..secret.len()).rev().find(|size| there(secret, *size))
        };
        known.iter().filter_map(longest).max().unwrap_or(0)
    }

    /// The length of the longest known value.
    pub fn longest_secret(&self) -> usize {
        self.known().first().map_or(0, String::len)
    }

    /// Whether `bytes` hold a known value of 16 bytes or more.
    pub fn holds_known(&self, bytes: &[u8]) -> bool {
        let known = self.known();
        let mut telling = known.iter().take_while(|v| v.len() >= TELLING).peekable();
        if telling.peek().is_none() {
            return false;
        }
        let text = String::from_utf8_lossy(bytes);
        telling.any(|value| text.contains(value.as_str()))
    }

    /// The length of the longest value [`Self::holds_known`] looks for: parts of a file that are
    /// looked at one after another must overlap by one byte less.
    pub fn longest_known(&self) -> usize {
        Some(self.longest_secret())
            .filter(|longest| *longest >= TELLING)
            .unwrap_or(0)
    }
}

/// Whether the member `name` with the text `text` holds a secret by its name.
fn holds_a_secret(name: &str, text: &str) -> bool {
    text.len() >= MIN_KNOWN && !is_masked(text) && names_a_secret(name)
}

/// `members` with `mask` applied to every name, read as the name it is (`name:`). Members whose names become
/// the same are all kept: a later one gets a number. Whether a name changed.
pub fn mask_names(members: &mut Map<String, Value>, mask: &impl Fn(&str) -> String) -> bool {
    let masked = |name: &String| {
        let shown = mask(&format!("{name}:"));
        match shown.strip_suffix(':') {
            Some(name) => name.to_string(),
            None => shown,
        }
    };
    let names: Vec<String> = members.keys().map(masked).collect();
    if members.keys().eq(names.iter()) {
        return false;
    }
    let kept: HashSet<String> = members
        .keys()
        .zip(&names)
        .filter(|(was, is)| was == is)
        .map(|(name, _)| name.clone())
        .collect();
    // The last number given to a name: numbers below it are taken.
    let mut numbers: HashMap<String, usize> = HashMap::new();
    for ((was, member), name) in std::mem::take(members).into_iter().zip(names) {
        let changed = was != name;
        let mut free = name.clone();
        let number = numbers.entry(name.clone()).or_insert(1);
        while members.contains_key(&free) || (changed && kept.contains(&free)) {
            *number += 1;
            free = format!("{name} ({number})");
        }
        members.insert(free, member);
    }
    true
}

/// `text` masked, and the values its forms showed to be secret.
fn replaced<'a>(known: &Values, text: &'a str) -> (Cow<'a, str>, Vec<String>) {
    replaced_within(known, text, &MaskBudget::unlimited())
}

/// [`replaced`], unfinished once `budget` is spent.
fn replaced_within<'a>(
    known: &Values,
    text: &'a str,
    budget: &MaskBudget,
) -> (Cow<'a, str>, Vec<String>) {
    let (places, values) = secret_places(known, text, budget);
    match places.is_empty() {
        true => (Cow::Borrowed(text), values),
        false => (Cow::Owned(hidden(text, &places, 0)), values),
    }
}

/// Where the secrets stand in `text`, in order, and the values its forms showed to be secret.
fn secret_places(
    known: &Values,
    text: &str,
    budget: &MaskBudget,
) -> (Vec<(usize, usize)>, Vec<String>) {
    // The forms read the whole text, whatever is known.
    budget.charge(text.len() + 1);
    let replaced = Replaced::within(text, known, budget);
    let mut places: Vec<(usize, usize)> = replaced
        .shifts
        .iter()
        .map(|(_, from, to)| (*from, *to))
        .collect();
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
    // The same value elsewhere in the text, without what showed it to be secret.
    values.sort_by(|a, b| (Reverse(a.len()), a).cmp(&(Reverse(b.len()), b)));
    values.dedup();
    let names: HashSet<usize> = (0..values.len())
        .filter(|at| {
            let value = &values[*at];
            names_a_value(value) && !known.iter().any(|one| one == value)
        })
        .collect();
    let index = index_for(&values, text.len());
    let mut spans = Spans::default();
    each_place(&values, index.as_ref(), text, budget, |value, from, to| {
        if names.contains(&value) && stands_as_name(&known.before, text, from, to) {
            return;
        }
        match index {
            Some(_) => spans.add(from, to),
            None => places.push((from, to)),
        }
    });
    places.extend(spans.places());
    places.sort_unstable();
    (places, values)
}

/// `text` from `start` on, with each of `places` (in order) replaced. Places that overlap are one.
fn hidden(text: &str, places: &[(usize, usize)], start: usize) -> String {
    let mut masked = String::with_capacity(text.len() - start);
    let mut last = start;
    let mut end = 0;
    for &(from, to) in places {
        if to > start && from >= end {
            masked.push_str(&text[last..from.max(last)]);
            masked.push_str(REDACTED);
        }
        end = end.max(to);
        last = last.max(to);
    }
    masked.push_str(&text[last..]);
    masked
}

/// Whether `value` is nothing but what stands for a secret.
fn is_placeholder(value: &str) -> bool {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let token =
        TOKEN.get_or_init(|| Regex::new(r"^\[SECRET:[0-9a-f]{6,}\]$").expect("a constant pattern"));
    value == REDACTED || token.is_match(value) || value.bytes().all(|byte| byte == b'*')
}

/// Whether `text` begins with what a secret was replaced with, here or by a run's own masker, or is what one was
/// overwritten with.
pub(crate) fn is_masked(text: &str) -> bool {
    let overwritten = text.bytes().all(|byte| byte == b'*');
    text.starts_with(REDACTED) || text.starts_with("[SECRET:") || overwritten
}

#[cfg(test)]
thread_local! {
    /// How often a text was read for its placeholders.
    static PLACEHOLDER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Where `text` holds what a secret was replaced with, in order.
fn placeholders(text: &str) -> Vec<(usize, usize)> {
    #[cfg(test)]
    PLACEHOLDER_READS.with(|reads| reads.set(reads.get() + 1));
    static PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
    let placeholder = PLACEHOLDER.get_or_init(|| {
        Regex::new(r"\[redacted\]|\[SECRET:[a-zA-Z0-9_-]+\]").expect("a constant pattern")
    });
    let places = placeholder.find_iter(text);
    places.map(|held| (held.start(), held.end())).collect()
}

/// Whether `from..to` lies in one of `places`.
fn in_placeholder(places: &[(usize, usize)], from: usize, to: usize) -> bool {
    let begun = places.partition_point(|held| held.0 <= from);
    begun > 0 && to <= places[begun - 1].1
}

/// A text with its known values replaced, and the way back to its own offsets.
struct Replaced {
    text: String,
    /// Where a placeholder starts, and the secret's range in the original.
    shifts: Vec<(usize, usize, usize)>,
}

impl Replaced {
    fn new(text: &str, known: &Values) -> Self {
        Self::within(text, known, &MaskBudget::unlimited())
    }

    /// `known`: longest first, the order they are replaced in. Unfinished once `budget` is spent.
    fn within(text: &str, known: &Values, budget: &MaskBudget) -> Self {
        let mut held = None;
        // Whether the place of `secret` at `from..to` is one to replace.
        let mut takes = |secret: &str, from: usize, to: usize| {
            !inside_a_word(&known.before, text, from, to)
                && !(secret.len() < MIN_KNOWN
                    && in_placeholder(held.get_or_insert_with(|| placeholders(text)), from, to))
                && known.hides(secret, text, from, to)
        };
        let found = match known.index(text.len()) {
            Some(index) => Self::found_in_one_pass(text, known, index, budget, takes),
            None => {
                let mut found: Vec<(usize, usize)> = Vec::new();
                let mut gaps = vec![(0, text.len())];
                for secret in known.iter() {
                    if !budget.charge(text.len() + 1) {
                        break;
                    }
                    let mut rest = Vec::with_capacity(gaps.len());
                    for (mut from, to) in gaps {
                        let mut look = from;
                        while let Some(at) = text[look..to].find(secret.as_str()) {
                            let at = look + at;
                            look = at + secret.len();
                            if takes(secret, at, look) {
                                rest.push((from, at));
                                found.push((at, look));
                                from = look;
                            }
                        }
                        rest.push((from, to));
                    }
                    gaps = rest;
                }
                found
            }
        };
        Self::replacing(text, found)
    }

    /// The places [`Self::within`] replaces, from one pass over `text`: of every value's places the earlier
    /// values come first, and none is taken over one taken before it.
    fn found_in_one_pass(
        text: &str,
        known: &Values,
        index: &AhoCorasick,
        budget: &MaskBudget,
        mut takes: impl FnMut(&str, usize, usize) -> bool,
    ) -> Vec<(usize, usize)> {
        let mut places: Vec<(usize, usize)> = Vec::new();
        if !budget.charge(text.len() + 1) {
            return places;
        }
        for one in index.find_overlapping_iter(text) {
            if !budget.charge(1) {
                return Vec::new();
            }
            places.push((one.pattern().as_usize(), one.start()));
        }
        places.sort_unstable();
        let mut taken: BTreeMap<usize, usize> = BTreeMap::new();
        let (mut value, mut look) = (usize::MAX, 0);
        for (of, from) in places {
            if of != value {
                (value, look) = (of, 0);
            }
            let secret = &known[of];
            let to = from + secret.len();
            let free = |taken: &BTreeMap<usize, usize>| {
                taken
                    .range(..to)
                    .next_back()
                    .is_none_or(|(_, end)| *end <= from)
            };
            if from < look || !free(&taken) {
                continue;
            }
            look = to;
            if takes(secret, from, to) {
                taken.insert(from, to);
            }
        }
        taken.into_iter().collect()
    }

    /// `text` with each of `found`, which do not overlap, replaced.
    fn replacing(text: &str, mut found: Vec<(usize, usize)>) -> Self {
        found.sort_unstable();
        let mut replaced = String::with_capacity(text.len());
        let mut shifts = Vec::with_capacity(found.len());
        let mut last = 0;
        for (from, to) in found {
            replaced.push_str(&text[last..from]);
            shifts.push((replaced.len(), from, to));
            replaced.push_str(REDACTED);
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
        let begun = self.shifts.partition_point(|(start, _, _)| *start <= at);
        let shift = begun.checked_sub(1).map(|last| &self.shifts[last]);
        shift.map_or(at, |(start, from, to)| {
            match at.checked_sub(start + REDACTED.len()) {
                Some(after) => to + after,
                None if end && at > *start => *to,
                None => *from,
            }
        })
    }

    /// Where the earliest unfinished pattern begins, in the original.
    fn open(&self) -> Option<usize> {
        (0..open_patterns().len())
            .filter_map(|index| open_at(index, &self.text))
            .map(|begun| self.original(begun, false))
            .min()
    }
}

/// The longest prefix of `text` whose masking no later text can change.
fn settled(known: &Values, text: &str) -> usize {
    let replaced = Replaced::new(text, known);
    let mut cut = replaced.open().unwrap_or(text.len());
    // A word that may be a name is one or not by what follows it.
    for value in &known.as_names {
        for (from, value) in text.match_indices(value.as_str()) {
            let to = from + value.len();
            if to <= cut && text[to..cut].trim_start_matches(beside_a_name).is_empty() {
                cut = from;
            }
        }
    }
    // Every place where a known value may have begun. What stands before it is looked at
    // as a text that goes on with a secret: a quoted value may hold one.
    let mut begun: Vec<usize> = known
        .iter()
        .flat_map(|secret| {
            let sizes = secret.char_indices().map(|(at, _)| at).skip(1);
            // a short one that ends the text is one or a part of a word by what follows it
            let whole = Some(secret.len()).filter(|len| *len < MIN_KNOWN);
            sizes
                .chain(whole)
                .filter(|size| *size <= text.len() && text.ends_with(&secret[..*size]))
                .map(|size| text.len() - size)
        })
        .collect();
    begun.sort_unstable();
    begun.dedup();
    for at in begun {
        cut = cut.min(at);
        if let Some(open) = Replaced::new(&text[..at], known).open() {
            cut = cut.min(open);
        }
    }
    outside(&replaced, cut)
}

/// `cut`, or the start of the finished secret it would cut in two.
fn outside(replaced: &Replaced, mut cut: usize) -> usize {
    let mut whole: Vec<(usize, usize)> = replaced
        .shifts
        .iter()
        .map(|(_, from, to)| (*from, *to))
        .collect();
    whole.extend(secret_forms(&replaced.text).map(|(form, _)| {
        (
            replaced.original(form.start, false),
            replaced.original(form.end, true),
        )
    }));
    while let Some((from, _)) = whole.iter().find(|(from, to)| *from < cut && cut < *to) {
        cut = *from;
    }
    cut
}

/// The longest prefix of `text` in which no secret has begun. Unlike in [`settled`], the name before
/// a secret (`token = "`) is no part of it.
fn begins(known: &Values, text: &str) -> usize {
    // Where a form has begun in `text`. The others are secret from their first letter.
    let form = |text: &str| {
        let replaced = Replaced::new(text, known);
        let text = &replaced.text;
        let value = open_named_value(text).map(|(_, value)| value);
        let value = value.filter(|value| *value < text.len());
        (0..open_patterns().len())
            .filter(|index| *index != NAMED)
            .filter_map(|index| open_at(index, text))
            .chain(value)
            .map(|begun| replaced.original(begun, false))
            .min()
    };
    let mut cut = form(text).unwrap_or(text.len());
    for secret in known.iter() {
        let sizes = secret.char_indices().map(|(at, _)| at).skip(1);
        for size in sizes.filter(|size| *size <= text.len()) {
            if text.ends_with(&secret[..size]) {
                cut = cut.min(text.len() - size);
            }
        }
    }
    // A form may go on over the start of a known value.
    while let Some(earlier) = form(&text[..cut]) {
        cut = earlier;
    }
    outside(&Replaced::new(text, known), cut)
}

/// Masks one stream of text.
pub struct StreamRedactor {
    /// Its own: it also learns what the forms showed in this stream.
    redactor: Redactor,
    held: String,
    /// The end of what left `held`, see [`Values::before`].
    before: String,
    /// The bytes at the start of `held` that [`Self::overdue`] let through.
    early: usize,
    /// More than [`MAX_HELD`] had to be held back: nothing more is let through.
    stopped: bool,
}

impl StreamRedactor {
    pub fn new(redactor: &Redactor) -> Self {
        Self {
            redactor: redactor.detached(),
            held: String::new(),
            before: String::new(),
            early: 0,
            stopped: false,
        }
    }

    /// `ready`, the settled start of what was held, masked and without what was let through early.
    fn let_go(&mut self, ready: &str) -> String {
        let early = self.early.min(ready.len());
        self.early -= early;
        // The places are those of `ready`, as `early` is: what was let through stays as it was shown.
        let (places, values) = secret_places(&self.values(), ready, &MaskBudget::unlimited());
        self.redactor.learn_found(values);
        let shown = hidden(ready, &places, early);
        let gone = std::mem::take(&mut self.before) + ready;
        let telling = gone.trim_end_matches(beside_a_name).chars().next_back();
        let last = gone.chars().next_back().filter(|c| beside_a_name(*c));
        self.before = telling.into_iter().chain(last).collect();
        shown
    }

    fn values(&self) -> Values {
        let mut values = self.redactor.values();
        values.before.clone_from(&self.before);
        values
    }

    /// Take the next piece and return what can be shown now, masked.
    pub fn push(&mut self, text: &str) -> String {
        if self.stopped {
            return String::new();
        }
        self.held.push_str(text);
        let cut = settled(&self.values(), &self.held);
        let rest = self.held.split_off(cut);
        let ready = std::mem::replace(&mut self.held, rest);
        if self.held.len() > MAX_HELD {
            self.held = String::new();
            self.early = 0;
            self.stopped = true;
        }
        self.let_go(&ready)
    }

    /// The text has stood still: the start of what is held back that no later text can turn into
    /// a part of a secret, such as `Password: `. What follows is masked as if it still were held.
    pub fn overdue(&mut self) -> String {
        let known = self.values();
        let cut = begins(&known, &self.held);
        if cut <= self.early || replaced(&known, &self.held[..cut]).0 != self.held[..cut] {
            return String::new();
        }
        let text = self.held[self.early..cut].to_string();
        self.early = cut;
        text
    }

    /// The text ended here: the rest of it, masked.
    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.held);
        self.let_go(&rest)
    }

    /// Forget what is held, because the text goes on elsewhere. Returns how many bytes that was.
    pub fn discard(&mut self) -> usize {
        std::mem::take(&mut self.held).len() - std::mem::take(&mut self.early)
    }

    /// Bytes held back.
    pub fn held(&self) -> usize {
        self.held.len() - self.early
    }

    /// More than [`MAX_HELD`] had to be held back: nothing more is let through.
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// The length of the longest known value.
    pub fn longest_secret(&self) -> usize {
        self.redactor.longest_secret()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_that_only_mentions_a_private_key_goes_on() {
        let none = Redactor::default();
        let mention = "A key file starts with -----BEGIN PRIVATE KEY----- and then base64.\n";
        let text = mention.to_string() + &"The next line of the report.\n".repeat(4_000);
        assert!(text.len() > MAX_HELD);
        let mut stream = StreamRedactor::new(&none);
        let mut shown = String::new();
        for piece in text.as_bytes().chunks(512) {
            shown += &stream.push(std::str::from_utf8(piece).unwrap());
        }
        assert!(!stream.is_stopped(), "{} bytes shown", shown.len());
        shown += &stream.finish();
        assert_eq!(shown, text);

        // A key that follows the mention is not shown, ended or not.
        let line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7\n";
        for end in ["-----END PRIVATE KEY-----\n", ""] {
            let key = format!("-----BEGIN PRIVATE KEY-----\n{}{end}", line.repeat(30));
            let mut stream = StreamRedactor::new(&none);
            let mut shown = String::new();
            for piece in (text.clone() + &key).as_bytes().chunks(100) {
                shown += &stream.push(std::str::from_utf8(piece).unwrap());
            }
            shown += &stream.finish();
            assert!(!shown.contains("MIIEvQ"), "{end}");
            assert!(
                shown.ends_with("[redacted]") || shown.ends_with("[redacted]\n"),
                "{end}"
            );
        }
        // Nor one that goes on for longer than is held.
        let mut stream = StreamRedactor::new(&none);
        let mut shown = stream.push("-----BEGIN PRIVATE KEY-----\n");
        for _ in 0..2_000 {
            shown += &stream.push(line);
        }
        shown += &stream.finish();
        assert!(stream.is_stopped() && !shown.contains("MIIEvQ"), "{shown}");
    }

    #[test]
    fn a_secret_under_a_json_key_is_hidden() {
        let none = Redactor::default();
        let text = r#"{"password": "correct horse battery", "api_key":"abcd1234efgh"}"#;
        let hidden = r#"{"password": "[redacted]", "api_key":"[redacted]"}"#;
        assert_eq!(none.mask(text), hidden);
        let masked = SecretMasker::default().mask(text);
        assert!(
            !masked.contains("horse") && !masked.contains("abcd1234"),
            "{masked}"
        );

        // Cut at every place, a stream shows the same.
        for (at, _) in text.char_indices() {
            let mut stream = StreamRedactor::new(&none);
            let mut shown = stream.push(&text[..at]);
            assert!(
                !shown.contains("correct") && !shown.contains("abcd1"),
                "{at}: {shown}"
            );
            shown += &stream.push(&text[at..]);
            shown += &stream.finish();
            assert_eq!(shown, hidden, "{at}");
        }

        let mut value = serde_json::json!({
            "arguments": {"password": "correct horse battery", "Client-Secret": "s3cr3t-value",
                "items": [{"apiKey": "abcd1234efgh"}]},
            "note": "typed correct horse battery",
            "max_tokens": "12345678", "password_hint": "my first pet", "token": "short",
        });
        assert!(none.mask_value(&mut value));
        assert_eq!(
            value,
            serde_json::json!({
                "arguments": {"password": REDACTED, "Client-Secret": REDACTED,
                    "items": [{"apiKey": REDACTED}]},
                "note": "typed [redacted]",
                "max_tokens": "12345678", "password_hint": "my first pet", "token": "short",
            })
        );
    }

    /// `text` masked as a whole is `hidden`, and so is what a stream shows of it, wherever it is cut.
    fn hidden_whole_and_in_pieces(text: &str, hidden: &str) {
        let none = Redactor::default();
        assert_eq!(none.mask(text), hidden, "{text}");
        for (at, _) in text.char_indices() {
            let mut stream = StreamRedactor::new(&none);
            let mut shown = stream.push(&text[..at]);
            shown += &stream.push(&text[at..]);
            shown += &stream.finish();
            assert_eq!(shown, hidden, "{text} cut at {at}");
        }
        let mut stream = StreamRedactor::new(&none);
        let mut shown = String::new();
        for one in text.chars() {
            shown += &stream.push(&one.to_string());
        }
        shown += &stream.finish();
        assert_eq!(shown, hidden, "{text} one character at a time");
    }

    #[test]
    fn a_quoted_value_ends_at_the_first_quote_of_its_kind_that_is_not_escaped() {
        for (text, hidden) in [
            (
                r#"password="abcdefgh\"rest" done"#,
                r#"password="[redacted]" done"#,
            ),
            (
                r#"{"token":"abcdefgh\"rest","n":1}"#,
                r#"{"token":"[redacted]","n":1}"#,
            ),
            (r"token='abc\'defghij' done", r"token='[redacted]' done"),
            // An even number of backslashes leaves the quote a quote.
            (
                r#"password="abcdefgh\\" then "x""#,
                r#"password="[redacted]" then "x""#,
            ),
            (
                r"token='abcdefgh\\' then 'x'",
                r"token='[redacted]' then 'x'",
            ),
            (
                r#"token="abcdefgh\\\"rest" end"#,
                r#"token="[redacted]" end"#,
            ),
            // A quote of the other kind is a part of the value.
            (r#"password="don't tell" ok"#, r#"password="[redacted]" ok"#),
            (
                r#"secret: 'say "friend" and go' ok"#,
                r#"secret: '[redacted]' ok"#,
            ),
            (r#"password="C:\a\b\cd" ok"#, r#"password="[redacted]" ok"#),
            // A value that no quote of its kind closes ends at the first quote there is.
            (
                r#"password="abcdefgh' and more"#,
                r#"password="[redacted]' and more"#,
            ),
            (
                r#"password="abcdefgh\" and more"#,
                r#"password="[redacted]" and more"#,
            ),
        ] {
            hidden_whole_and_in_pieces(text, hidden);
        }
    }

    #[test]
    fn what_stands_outside_a_quoted_value_stays() {
        for text in [
            "password=\"no quote closes this\nand these lines stay\n",
            "token='short' and the rest",
            r#"password="ab\"cd" x"#,
            // JSON inside JSON: the quotes of the inner text are escaped ones.
            r#"{"body":"{\"token\":\"abcdefghij\"}"}"#,
            r#"{"body":"password=\"abcdefghij\""}"#,
        ] {
            hidden_whole_and_in_pieces(text, text);
        }
    }

    #[test]
    fn a_name_inside_another_value_hides_what_it_names_too() {
        let none = Redactor::default();
        let text = r#"password="abc' token="realsecretvalue" end"#;
        let shown = none.mask(text);
        assert!(
            !shown.contains("realsecret") && shown.ends_with(" end"),
            "{shown}"
        );
        for (at, _) in text.char_indices() {
            let mut stream = StreamRedactor::new(&none);
            let mut pieces = stream.push(&text[..at]);
            pieces += &stream.push(&text[at..]);
            pieces += &stream.finish();
            assert_eq!(pieces, shown, "{at}");
        }
    }

    #[test]
    fn long_runs_of_backslashes_and_of_names_are_read_once() {
        let none = Redactor::default();
        for run in [r"\".repeat(2_000_000), r#"\""#.repeat(1_000_000)] {
            let text = format!(r#"token="{run}" tail"#);
            assert_eq!(none.mask(&text), r#"token="[redacted]" tail"#);
        }
        // One value that nothing closes, before very many that are closed.
        let closed = "secret='abcdefghij' ".repeat(50_000);
        let shown = none.mask(&format!("token=\"abc {closed}"));
        assert!(!shown.contains("abcdefghij"));
    }

    fn redactor() -> Redactor {
        Redactor::new([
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
        "[SECRET:abcdef] password=\"[SECRET:abcdef]\" token='[redacted]'",
        "{\"password\": \"correct horse battery\", \"api_key\":\"abcd1234efgh\"}",
        "a - b -- c\n-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\nabc+/=\n-----END RSA PRIVATE KEY-----\nend",
        "-----BEGIN CERTIFICATE-----\nabc\n-----END CERTIFICATE-----\n--",
    ];

    /// Every text cut at every pair of places.
    /// What a stream shows of `first`, let through early, and then of `rest`.
    fn after_a_pause(first: &str, rest: &str) -> String {
        let mut stream = StreamRedactor::new(&Redactor::default());
        let mut shown = stream.push(first);
        shown.push_str(&stream.overdue());
        shown.push_str(&stream.push(rest));
        shown.push_str(&stream.finish());
        shown
    }

    #[test]
    fn a_value_that_is_the_key_word_is_hidden_as_the_value_only() {
        let text = r#"password = "password""#;
        let masked = r#"password = "[redacted]""#;
        assert_eq!(Redactor::default().mask(text), masked);
        let in_place = Redactor::default().mask_in_place(text);
        assert_eq!(in_place, r#"password = "********""#);
        assert_eq!(after_a_pause("password", r#" = "password""#), masked);
        let wide = after_a_pause("password\u{2003}=", r#" "password""#);
        assert_eq!(wide, "password\u{2003}= \"[redacted]\"");
        let capital = after_a_pause("Password: ", r#""Password" or so"#);
        assert_eq!(capital, r#"Password: "[redacted]" or so"#);
    }

    #[test]
    fn a_key_word_value_is_hidden_in_the_rest_of_its_text_and_of_its_stream() {
        let text = r#"password = "password", sent password"#;
        let masked = r#"password = "[redacted]", sent [redacted]"#;
        assert_eq!(Redactor::default().mask(text), masked);
        assert_eq!(
            Redactor::default().mask_in_place(text),
            r#"password = "********", sent ********"#
        );
        let mut stream = StreamRedactor::new(&Redactor::default());
        let mut shown = stream.push("password = \"password\"\n");
        shown += &stream.push("sent password now");
        shown += &stream.finish();
        assert_eq!(shown, "password = \"[redacted]\"\nsent [redacted] now");
        let masker = SecretMasker::default();
        masker.mask(r#"password = "password""#);
        let redactor = Redactor::from(&masker);
        let text =
            "password: a, my secret is password: b, user:password:c, password\n password = d";
        let whole = redactor.mask(text);
        assert_eq!(
            whole,
            "password: a, my secret is [redacted]: b, user:[redacted]:c, [redacted]\n password = d"
        );
        for first in 0..=text.len() {
            for second in first..=text.len() {
                let mut stream = StreamRedactor::new(&redactor);
                let mut out = stream.push(&text[..first]);
                out += &stream.push(&text[first..second]);
                out += &stream.push(&text[second..]);
                out += &stream.finish();
                assert_eq!(out, whole, "cut at {first} and {second}");
                let mut stream = StreamRedactor::new(&redactor);
                let mut out = stream.push(&text[..first]);
                out += &stream.overdue();
                out += &stream.push(&text[first..second]);
                out += &stream.overdue();
                out += &stream.push(&text[second..]);
                out += &stream.finish();
                assert!(
                    !out.contains("is password") && !out.contains("user:password"),
                    "{out}"
                );
            }
        }
    }

    #[test]
    fn a_given_secret_is_hidden_however_short_and_also_as_a_name() {
        let redactor = Redactor::new(["q7z4m2".into(), "k9".into(), "act".into()]);
        assert_eq!(
            redactor.mask("q7z4m2 and k9."),
            "[redacted] and [redacted]."
        );
        assert_eq!(redactor.mask("[redacted] act"), "[redacted] [redacted]");
        let mut value = serde_json::json!({
            "[redacted]": 1, "q7z4m2": 2, "in": [{"a q7z4m2": 3, "a [redacted]": 4}]
        });
        assert!(redactor.mask_value(&mut value));
        assert_eq!(
            value,
            serde_json::json!({
                "[redacted]": 1, "[redacted] (2)": 2, "in": [{"a [redacted] (2)": 3, "a [redacted]": 4}]
            })
        );
    }

    #[test]
    fn a_given_secret_that_begins_like_a_placeholder_is_hidden() {
        for secret in ["[redacted]-k9q", "[SECRET:k9q]", "***k9q"] {
            let redactor = Redactor::new([secret.to_string()]);
            assert!(
                !redactor.mask(&format!("got {secret}.")).contains("k9q"),
                "{secret}"
            );
            let followed = Redactor::from(&SecretMasker::new(vec![secret.into()]));
            assert!(
                !followed.mask(&format!("got {secret}.")).contains("k9q"),
                "{secret}"
            );
        }
    }

    #[test]
    fn a_text_cut_anywhere_is_masked_as_the_whole_text_is() {
        for text in TEXTS {
            let redactor = redactor();
            let whole = redactor.mask(text);
            let cuts: Vec<usize> = (0..=text.len())
                .filter(|at| text.is_char_boundary(*at))
                .collect();
            for (n, first) in cuts.iter().enumerate() {
                for second in &cuts[n..] {
                    let mut stream = StreamRedactor::new(&redactor);
                    let mut out = stream.push(&text[..*first]);
                    out += &stream.push(&text[*first..*second]);
                    out += &stream.push(&text[*second..]);
                    out += &stream.finish();
                    assert_eq!(out, whole, "cut at {first} and {second}");
                }
            }
        }
    }

    /// A redactor that has not seen the text: no piece of a secret is let through on the way.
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
            let mut stream = StreamRedactor::new(&Redactor::default());
            let mut out = String::new();
            for c in text.chars() {
                out += &stream.push(&c.to_string());
                assert!(!out.contains(&secret[..4]), "{out}");
            }
            out += &stream.finish();
            assert!(!out.contains(secret), "{out}");
            assert!(out.contains(REDACTED) && out.ends_with(" end"), "{out}");
        }
    }

    /// Whatever was let through early, all of it together is what masking the whole text gives.
    #[test]
    fn what_is_let_through_early_is_no_part_of_a_secret() {
        for text in TEXTS {
            let redactor = redactor();
            let whole = redactor.mask(text);
            for at in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                let mut stream = StreamRedactor::new(&redactor);
                let mut out = stream.push(&text[..at]);
                out += &stream.overdue();
                assert_eq!(stream.overdue(), "", "once");
                out += &stream.push(&text[at..]);
                out += &stream.finish();
                assert_eq!(out, whole, "cut at {at}");
            }
        }
        let mut stream = StreamRedactor::new(&Redactor::default());
        for (text, early) in [
            ("Password: ", "Password: "),
            ("'", "'"),
            ("open", ""),
            ("' API_KEY", "API_KEY"),
        ] {
            stream.push(text);
            assert_eq!(stream.overdue(), early, "{text}");
        }
    }

    #[test]
    fn ordinary_text_is_shown_at_once() {
        let mut stream = StreamRedactor::new(&redactor());
        assert_eq!(stream.push("compiling 1 of 9\n"), "compiling 1 of 9\n");
        assert_eq!(stream.held(), 0);
        assert_eq!(stream.longest_secret(), "hunter2-hunter2-long".len());
    }

    #[test]
    fn a_hold_that_grows_too_long_ends_the_stream_and_is_not_let_go() {
        let mut stream = StreamRedactor::new(&redactor());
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
        let mut stream = StreamRedactor::new(&redactor());
        assert_eq!(stream.push("a hunter2-"), "a ");
        assert_eq!(stream.discard(), "hunter2-".len());
        assert_eq!(stream.push("new\n"), "new\n");
    }

    #[test]
    fn what_is_masked_is_not_masked_again() {
        for text in TEXTS {
            let once = redactor().mask(text);
            assert_eq!(redactor().mask(&once), once);
            assert!(!redactor().finds(&once), "{once}");
        }
    }

    #[test]
    fn known_values_and_forms_are_hidden_everywhere_in_a_text() {
        let redactor = Redactor::new(["short".into(), "correct-horse".into()]);
        assert_eq!(
            redactor.mask("short correct-horse password='p4ssw0rd!' p4ssw0rd!"),
            "[redacted] [redacted] password='[redacted]' [redacted]"
        );
        let key = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----";
        assert_eq!(redactor.mask(&format!("a {key} b")), "a [redacted] b");
        let cut = format!("-----BEGIN PRIVATE KEY-----\n{}\n", "Ab1+".repeat(16));
        assert!(!redactor.mask(&cut).contains("Ab1+"));
        let code = "if text.contains(\"-----BEGIN PRIVATE KEY-----\") { found() }";
        assert_eq!(redactor.mask(code), code);
        let mut value = serde_json::json!({"a": ["correct-horse", 1], "b": {"c": "x"}});
        assert!(redactor.mask_value(&mut value));
        assert_eq!(
            value,
            serde_json::json!({"a": [REDACTED, 1], "b": {"c": "x"}})
        );
        assert!(!redactor.mask_value(&mut value));
        assert!(!format!("{redactor:?}").contains("horse"));
    }

    /// What a run's masker is given is hidden from then on, short or long, also when its token is revoked and
    /// when nobody has the masker any more.
    #[test]
    fn what_a_masker_is_given_is_hidden_too() {
        let redactor = Redactor::new(["correct-horse".into()]);
        let masker = SecretMasker::new(vec!["s3cr3t!".into()]);
        redactor.follow(&masker);
        redactor.follow(&masker);
        let mut stream = StreamRedactor::new(&redactor);
        assert_eq!(redactor.mask("a s3cr3t! b"), "a [redacted] b");
        masker.revoke_token(&masker.register("b4ttery"));
        masker.register("pin42");
        let text = "s3cr3t! b4ttery pin42 correct-horse";
        let hidden = "[redacted] [redacted] [redacted] [redacted]";
        assert_eq!(redactor.mask(text), hidden);
        assert_eq!(stream.push(text) + &stream.finish(), hidden);
        // Too short to be looked for in ids.
        let mut value = serde_json::json!({"id": "turn-pin42", "text": "s3cr3t!"});
        redactor.mask_value(&mut value);
        assert_eq!(
            value,
            serde_json::json!({"id": "turn-pin42", "text": REDACTED})
        );
        // The masker learnt nothing: no token stands for what only the session knows.
        assert_eq!(masker.mask("correct-horse"), "correct-horse");
        drop((masker, stream));
        redactor.follow(&SecretMasker::default());
        assert_eq!(redactor.known.read().maskers.len(), 1);
        assert_eq!(redactor.mask(text), hidden);
        assert_eq!(redactor.mask_in_place("a pin42 b"), "a ***** b");
        let all = Redactor::default();
        all.join(&redactor);
        assert_eq!(all.mask(text), hidden);
    }

    #[test]
    fn a_text_masked_in_place_keeps_its_length() {
        let known = "correct-horse";
        let form = format!("sk-{}", "a1".repeat(12));
        let redactor = Redactor::new([known.to_string()]);
        let text = format!("é {known} and {form}, password = 'p4ssw0rd' {known}.");
        assert_eq!(
            redactor.mask_in_place(&text),
            format!(
                "é {k} and {f}, password = '********' {k}.",
                k = "*".repeat(known.len()),
                f = "*".repeat(form.len())
            )
        );
        assert_eq!(redactor.mask_in_place("plain words"), "plain words");
        assert_eq!(redactor.cut_secret_at_start(b"horse and"), 5);
        assert_eq!(redactor.cut_secret_at_end(b"a corr"), 4);
        assert!(!redactor.holds_known(b"correct-horse"));
        redactor.learn(["a-value-of-many-bytes".into()]);
        assert!(redactor.holds_known(b"\xffa-value-of-many-bytes"));
        assert_eq!(redactor.longest_known(), 21);
    }
}

#[cfg(test)]
#[path = "redact_one_pass_tests.rs"]
mod one_pass_tests;
