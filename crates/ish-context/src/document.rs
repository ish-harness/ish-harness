//! Modality-aware, bounded retrieval over JSON, YAML, code, Markdown, and text.
//!
//! This lives in the shared Rust context crate so every language binding uses
//! identical parsing, indexing, ranking, and output limits.

use crate::search::Bm25Index;
use crate::store::{normalize_json_path, ContextError};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Longest document tool output, in characters, when none is requested.
pub const DEFAULT_DOCUMENT_MAX_OUTPUT_CHARS: usize = 9_000;
const MAX_SNIPPET_CHARS: usize = MAX_INDEX_CHARS;
const MAX_INDEX_CHARS: usize = 1_800;
const INDEX_OVERLAP_CHARS: usize = 240;
const MAX_COMPARE_QUERIES: usize = 8;
/// The most passages one document is indexed as; past it the document is indexed by its lines.
const MAX_PASSAGES: usize = 20_000;
/// The lines a symbol's passage goes on into the next one's.
const SYMBOL_OVERLAP_LINES: usize = 3;
const MAX_SEARCH_QUERY_CHARS: usize = 2_000;
/// The most characters of a passage's location (a heading, a symbol or a path) that are kept.
const MAX_LOCATION_CHARS: usize = 500;
/// Most lines one document read returns when none is requested.
pub const DEFAULT_DOCUMENT_MAX_READ_LINES: usize = 80;
/// Largest source, in characters, a read without a range returns whole when none is requested.
pub const DEFAULT_DOCUMENT_FULL_READ_CHARS: usize = 12_000;

/// Output caps of the document tools (`context.create` / `document_index.create` fields). `None`
/// keeps the Rust default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentLimits {
    pub max_output_chars: Option<usize>,
    pub max_read_lines: Option<usize>,
    pub full_read_chars: Option<usize>,
}

impl DocumentLimits {
    pub fn max_output_chars(&self) -> usize {
        self.max_output_chars
            .unwrap_or(DEFAULT_DOCUMENT_MAX_OUTPUT_CHARS)
            .max(1)
    }

    pub fn max_read_lines(&self) -> usize {
        self.max_read_lines
            .unwrap_or(DEFAULT_DOCUMENT_MAX_READ_LINES)
            .max(1)
    }

    pub fn full_read_chars(&self) -> usize {
        self.full_read_chars
            .unwrap_or(DEFAULT_DOCUMENT_FULL_READ_CHARS)
    }
}

#[derive(Clone, Debug)]
struct Passage {
    location: String,
    text: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
}

#[derive(Default)]
struct RetrievalStats {
    inspect_calls: AtomicU64,
    search_calls: AtomicU64,
    search_no_hits: AtomicU64,
    read_calls: AtomicU64,
    full_read_calls: AtomicU64,
    full_read_chars: AtomicU64,
    returned_chars: AtomicU64,
}

#[derive(Clone)]
pub struct DocumentIndex {
    source: Arc<String>,
    lines: Arc<Vec<String>>,
    format: Arc<String>,
    parsed: Option<Arc<Value>>,
    passages: Arc<Vec<Passage>>,
    bm25: Bm25Index,
    stats: Arc<RetrievalStats>,
    limits: DocumentLimits,
}

impl DocumentIndex {
    /// An index whose tool outputs use `limits` instead of the Rust defaults.
    pub fn with_limits(source: &str, format_hint: Option<&str>, limits: DocumentLimits) -> Self {
        let mut index = Self::new(source, format_hint);
        index.limits = limits;
        index
    }

    /// The output caps this index applies.
    pub fn limits(&self) -> DocumentLimits {
        self.limits
    }

    pub fn new(source: &str, format_hint: Option<&str>) -> Self {
        let source = source.to_string();
        let lines = source.lines().map(str::to_string).collect::<Vec<_>>();
        let lines = if lines.is_empty() {
            vec![String::new()]
        } else {
            lines
        };

        let (format, parsed) = detect_format(&source, format_hint);
        let passages = match parsed.as_ref() {
            Some(value) => {
                let mut passages = Vec::new();
                flatten_value(value, "$", 0, &mut passages);
                passages
            }
            None if format == "markdown" => markdown_passages(&lines),
            None if format == "code" => code_passages(&lines),
            None => line_passages(&lines),
        };
        let passages = if passages.len() > MAX_PASSAGES {
            line_passages(&lines)
        } else {
            passages
        };
        let bm25 = Bm25Index::new(1.5, 0.75);
        for passage in &passages {
            bm25.add_document(&format!("{} {}", passage.location, passage.text));
        }

        Self {
            source: Arc::new(source),
            lines: Arc::new(lines),
            format: Arc::new(format),
            parsed: parsed.map(Arc::new),
            passages: Arc::new(passages),
            bm25,
            stats: Arc::new(RetrievalStats::default()),
            limits: DocumentLimits::default(),
        }
    }

    pub fn format(&self) -> &str {
        self.format.as_str()
    }

    pub fn inspect(&self) -> String {
        self.stats.inspect_calls.fetch_add(1, Ordering::Relaxed);
        let mut details = vec![
            format!("format={}", self.format),
            format!("characters={}", self.source.chars().count()),
            format!("lines={}", self.lines.len()),
            format!("indexed_passages={}", self.passages.len()),
        ];
        if let Some(Value::Object(map)) = self.parsed.as_deref() {
            let keys = map.keys().take(40).cloned().collect::<Vec<_>>();
            details.push(format!("top_level_keys={}", keys.join(", ")));
        } else if let Some(Value::Array(items)) = self.parsed.as_deref() {
            details.push(format!("top_level_items={}", items.len()));
        } else if self.format.as_str() == "code" {
            let symbols = self
                .passages
                .iter()
                .map(|p| p.location.as_str())
                .take(40)
                .collect::<Vec<_>>();
            details.push(format!("symbols={}", symbols.join(", ")));
        } else if self.format.as_str() == "markdown" {
            let sections = self
                .passages
                .iter()
                .map(|p| p.location.as_str())
                .take(40)
                .collect::<Vec<_>>();
            details.push(format!("sections={}", sections.join(", ")));
        }
        details.push(format!(
            "preview={:?}",
            self.source.chars().take(500).collect::<String>()
        ));
        self.finish(details.join("\n"))
    }

    pub fn search(&self, query: &str, limit: usize) -> String {
        self.stats.search_calls.fetch_add(1, Ordering::Relaxed);
        let output = self.search_output(query, limit, self.limits.max_output_chars());
        self.finish(output)
    }

    fn search_output(&self, query: &str, limit: usize, output_limit: usize) -> String {
        if query.trim().is_empty() {
            return "Provide at least one search term.".to_string();
        }
        let query = query
            .chars()
            .take(MAX_SEARCH_QUERY_CHARS)
            .collect::<String>();
        let matches = self.bm25.search(&query, limit.clamp(1, 12));
        if matches.is_empty() {
            self.stats.search_no_hits.fetch_add(1, Ordering::Relaxed);
            return bounded(&format!(
                "No indexed passages matched {query:?}. Try shorter terms, a structural key/path, or inspect the source format."
            ), output_limit);
        }
        let mut output = Vec::new();
        for (idx, score) in matches {
            let Some(passage) = self.passages.get(idx) else {
                continue;
            };
            let location = match (passage.start_line, passage.end_line) {
                (Some(start), Some(end)) if !passage.location.contains("lines:") => {
                    format!("{}; lines:{start}-{end}", passage.location)
                }
                _ => passage.location.clone(),
            };
            output.push(format!(
                "[{}; relevance={score:.3}]\n{}",
                location,
                bounded(&passage.text, MAX_SNIPPET_CHARS)
            ));
        }
        bounded(&output.join("\n\n"), output_limit)
    }

    /// Search several labeled alternatives against the same index in one retrieval step.
    pub fn compare(&self, queries: &[(String, String)], limit_each: usize) -> String {
        if queries.is_empty() {
            return self.finish("Provide at least one labeled query to compare.");
        }

        let selected = queries.iter().take(MAX_COMPARE_QUERIES).collect::<Vec<_>>();
        let label_overhead = 40usize;
        let per_query_limit =
            (self.limits.max_output_chars() / selected.len()).saturating_sub(label_overhead);
        let per_query_limit = per_query_limit.max(256);
        let limit_each = limit_each.clamp(1, 3);
        self.stats
            .search_calls
            .fetch_add(selected.len() as u64, Ordering::Relaxed);

        let mut output = selected
            .iter()
            .map(|(label, query)| {
                let label = bounded(label, 80);
                format!(
                    "{label}:\n{}",
                    self.search_output(query, limit_each, per_query_limit)
                )
            })
            .collect::<Vec<_>>();
        if queries.len() > MAX_COMPARE_QUERIES {
            output.push(format!(
                "Only the first {MAX_COMPARE_QUERIES} of {} labeled queries were compared.",
                queries.len()
            ));
        }
        self.finish(bounded(
            &output.join("\n\n"),
            self.limits.max_output_chars(),
        ))
    }

    pub fn read(
        &self,
        start_line: usize,
        end_line: Option<usize>,
        path: Option<&str>,
        full: bool,
    ) -> Result<String, ContextError> {
        self.stats.read_calls.fetch_add(1, Ordering::Relaxed);
        if let Some(path) = path.filter(|path| !path.trim().is_empty()) {
            let Some(root) = self.parsed.as_deref() else {
                return Ok(self.finish("Path reads require a parsed JSON or YAML source; use a bounded line range or search."));
            };
            let segments = normalize_json_path(path);
            let mut current = root;
            for segment in segments {
                current = match current {
                    Value::Object(map) => map.get(&segment),
                    Value::Array(values) => {
                        segment.parse::<usize>().ok().and_then(|i| values.get(i))
                    }
                    _ => None,
                }
                .ok_or_else(|| ContextError::JsonPathError {
                    path: path.to_string(),
                    message: format!("Path component '{segment}' was not found"),
                })?;
            }
            return Ok(self.finish(format!(
                "path={path}\n{}",
                bounded(&current.to_string(), self.limits.max_output_chars())
            )));
        }

        let total_chars = self.source.chars().count();
        if full {
            self.stats.full_read_calls.fetch_add(1, Ordering::Relaxed);
            self.stats
                .full_read_chars
                .fetch_add(total_chars as u64, Ordering::Relaxed);
            self.stats
                .returned_chars
                .fetch_add(total_chars as u64, Ordering::Relaxed);
            return Ok(self.source.as_str().to_string());
        }
        if !full
            && total_chars > self.limits.full_read_chars()
            && start_line <= 1
            && end_line.is_none()
        {
            return Ok(self.finish(format!(
                "This source has {total_chars} characters; large reads are progressive by default. Use search, a JSON/YAML path, or a bounded line range. Set full=true only when a deliberate complete read is necessary."
            )));
        }

        let start = start_line.max(1);
        let requested_end =
            end_line.unwrap_or(start.saturating_add(self.limits.max_read_lines() - 1));
        let end = requested_end
            .min(self.lines.len())
            .min(start.saturating_add(self.limits.max_read_lines() - 1));
        if start > self.lines.len() || start > end {
            return Ok(self.finish(format!(
                "Requested line range {start}-{requested_end} is outside the source ({} lines).",
                self.lines.len()
            )));
        }
        let body = self.lines[start - 1..end]
            .iter()
            .enumerate()
            .map(|(offset, line)| format!("{} | {line}", start + offset))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(self.finish(bounded(
            &format!(
                "lines={start}-{end} of {}; format={}\n{body}",
                self.lines.len(),
                self.format
            ),
            self.limits.max_output_chars(),
        )))
    }

    pub fn stats_json(&self) -> String {
        serde_json::json!({
            "format": self.format.as_str(),
            "source_characters": self.source.chars().count(),
            "inspect_calls": self.stats.inspect_calls.load(Ordering::Relaxed),
            "search_calls": self.stats.search_calls.load(Ordering::Relaxed),
            "search_no_hits": self.stats.search_no_hits.load(Ordering::Relaxed),
            "read_calls": self.stats.read_calls.load(Ordering::Relaxed),
            "full_read_calls": self.stats.full_read_calls.load(Ordering::Relaxed),
            "full_read_characters": self.stats.full_read_chars.load(Ordering::Relaxed),
            "returned_characters": self.stats.returned_chars.load(Ordering::Relaxed),
            "indexed_passages": self.passages.len(),
        })
        .to_string()
    }

    fn finish(&self, output: impl Into<String>) -> String {
        let output = bounded(&output.into(), self.limits.max_output_chars());
        self.record_return(&output);
        output
    }

    fn record_return(&self, output: &str) {
        self.stats
            .returned_chars
            .fetch_add(output.chars().count() as u64, Ordering::Relaxed);
    }
}

fn detect_format(source: &str, hint: Option<&str>) -> (String, Option<Value>) {
    if let Ok(value) = serde_json::from_str::<Value>(source) {
        return ("json".to_string(), Some(value));
    }
    if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(source) {
        if matches!(
            yaml,
            serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
        ) {
            if let Ok(value) = serde_json::to_value(yaml) {
                return ("yaml".to_string(), Some(value));
            }
        }
    }
    let hint = hint.unwrap_or("").trim_start_matches('.').to_lowercase();
    if matches!(hint.as_str(), "json" | "yaml" | "yml") {
        return ("text".to_string(), None);
    }
    if matches!(
        hint.as_str(),
        "py" | "python"
            | "rs"
            | "rust"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "java"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "cs"
    ) {
        return ("code".to_string(), None);
    }
    if looks_like_code(source, &hint) {
        return ("code".to_string(), None);
    }
    if source.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("# ") || trimmed.starts_with("## ") || trimmed.starts_with("### ")
    }) {
        return ("markdown".to_string(), None);
    }
    ("text".to_string(), None)
}

fn looks_like_code(source: &str, hint: &str) -> bool {
    if matches!(
        hint,
        "py" | "python"
            | "rs"
            | "rust"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "java"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "cs"
    ) {
        return true;
    }
    let declarations = code_declaration_regexes();
    let declaration_count = declarations
        .iter()
        .map(|declaration| declaration.find_iter(source).count())
        .sum::<usize>();
    if declaration_count == 0 {
        return false;
    }
    let lines = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    // Real source repositories often contain Markdown headings (README files,
    // docstrings) and relatively few semicolons. Dense, syntactically valid
    // declarations distinguish those corpora from manuals that merely discuss
    // APIs or include a handful of examples.
    if declaration_count >= 5 && declaration_count * 100 >= lines.len() {
        return true;
    }
    if lines.len() <= 5 {
        return true;
    }
    let syntax_lines = lines
        .iter()
        .filter(|line| {
            matches!(**line, "{" | "}" | "};")
                || line.ends_with(';')
                || line.contains("=>")
                || [
                    "return ", "import ", "from ", "const ", "let ", "var ", "use ",
                ]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .count();
    if syntax_lines < 2 {
        return false;
    }
    if declaration_count >= 2 {
        return syntax_lines * 40 >= lines.len() * 3;
    }
    lines.len() <= 5 || syntax_lines * 3 >= lines.len()
}

fn code_declaration_regexes() -> [regex::Regex; 4] {
    [
        regex::Regex::new(
            r"(?m)^[ \t]*(?:(?:pub|export|async|static|public|private|protected|default)\s+)*(?:fn|func|def|function)\s+([A-Za-z_][\w]*)[ \t]*(?:<[^>\n]*>)?[ \t]*\([^\n)]*\)[ \t]*(?:->[^{\n]+)?(?:\{|:|=>|;|$)",
        )
        .expect("function declaration regex is valid"),
        regex::Regex::new(
            r"(?m)^[ \t]*(?:(?:pub|export|public|private|protected|abstract|static)\s+)*class\s+([A-Za-z_][\w]*)[ \t]*(?:\([^\n)]*\))?[ \t]*(?:\{|:)",
        )
        .expect("class declaration regex is valid"),
        regex::Regex::new(
            r"(?m)^[ \t]*(?:(?:pub|export|public|private|protected)\s+)*(?:struct|enum|interface|trait|namespace)\s+([A-Za-z_][\w]*)[ \t]*(?:<[^>\n]*>)?[ \t]*\{",
        )
        .expect("aggregate type declaration regex is valid"),
        regex::Regex::new(
            r"(?m)^[ \t]*(?:(?:public|private|protected|static|async)\s+)*(?:void|int|bool|char|float|double|String|string|byte|short|long)[ \t]+([A-Za-z_][\w]*)[ \t]*\([^\n)]*\)[ \t]*(?:\{|;|$)",
        )
        .expect("typed function declaration regex is valid"),
    ]
}

/// Add the passages of `value`, stopping once there are more than a document may have.
fn flatten_value(value: &Value, path: &str, depth: usize, passages: &mut Vec<Passage>) {
    if passages.len() > MAX_PASSAGES {
        return;
    }
    if depth > 40 {
        passages.extend(chunk_passages(path, &value.to_string(), None, None));
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let child_path = short_location(&format!("{path}/{escaped}"));
                flatten_value(child, &child_path, depth + 1, passages);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                flatten_value(child, &format!("{path}/{index}"), depth + 1, passages);
            }
        }
        _ => {
            let text = value
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| value.to_string());
            passages.extend(chunk_passages(path, &text, None, None));
        }
    }
}

fn line_passages(lines: &[String]) -> Vec<Passage> {
    // more lines to a block in a document of very many short ones
    let block_lines = lines.len().div_ceil(MAX_PASSAGES / 4).max(4);
    let mut passages = Vec::new();
    let mut block = Vec::new();
    let mut block_chars = 0;
    let mut block_start = 1;
    for (index, line) in lines.iter().enumerate() {
        let line_chars = line.chars().count();
        if line_chars > MAX_INDEX_CHARS {
            if !block.is_empty() {
                passages.extend(chunk_passages(
                    &format!("lines:{block_start}-{index}"),
                    &block.join("\n"),
                    Some(block_start),
                    Some(index),
                ));
                block.clear();
                block_chars = 0;
            }
            passages.extend(chunk_passages(
                &format!("line:{}", index + 1),
                line,
                Some(index + 1),
                Some(index + 1),
            ));
            block_start = index + 2;
            continue;
        }
        if !block.is_empty()
            && (block.len() >= block_lines || block_chars + line_chars > MAX_INDEX_CHARS)
        {
            let block_end = index;
            passages.extend(chunk_passages(
                &format!("lines:{block_start}-{block_end}"),
                &block.join("\n"),
                Some(block_start),
                Some(block_end),
            ));
            block.clear();
            block_chars = 0;
            block_start = index + 1;
        }
        block_chars += line_chars;
        block.push(line.clone());
    }
    if !block.is_empty() {
        let block_end = block_start + block.len() - 1;
        passages.extend(chunk_passages(
            &format!("lines:{block_start}-{block_end}"),
            &block.join("\n"),
            Some(block_start),
            Some(block_end),
        ));
    }
    if passages.is_empty() {
        passages.push(Passage {
            location: "lines:1-1".to_string(),
            text: String::new(),
            start_line: Some(1),
            end_line: Some(1),
        });
    }
    passages
}

fn markdown_passages(lines: &[String]) -> Vec<Passage> {
    let heading = regex::Regex::new(r"^\s{0,3}#{1,6}\s+(.+?)\s*#*\s*$").unwrap();
    let starts = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| heading.is_match(line).then_some(idx))
        .collect::<Vec<_>>();
    if starts.is_empty() {
        return line_passages(lines);
    }
    let mut boundaries = vec![0];
    boundaries.extend(starts);
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .iter()
        .enumerate()
        .filter_map(|(idx, start)| {
            let end = boundaries.get(idx + 1).copied().unwrap_or(lines.len());
            let text = lines[*start..end].join("\n").trim().to_string();
            if text.is_empty() {
                return None;
            }
            let title = heading
                .captures(&lines[*start])
                .and_then(|captures| captures.get(1).map(|m| m.as_str().trim().to_string()))
                .unwrap_or_else(|| "preamble".to_string());
            Some(chunk_passages(
                &format!("section:{title}"),
                &text,
                Some(*start + 1),
                Some(end),
            ))
        })
        .flatten()
        .collect()
}

fn code_passages(lines: &[String]) -> Vec<Passage> {
    let declarations = code_declaration_regexes();
    let found: Vec<(usize, String)> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let captures = declarations
                .iter()
                .find_map(|declaration| declaration.captures(line))?;
            let name = captures.get(1).map(|m| m.as_str()).unwrap_or("symbol");
            Some((idx, name.to_string()))
        })
        .collect();
    if found.is_empty() || found.len() > MAX_PASSAGES {
        return line_passages(lines);
    }
    let mut symbols = Vec::new();
    for (position, (idx, name)) in found.iter().enumerate() {
        let start = idx.saturating_sub(1);
        let next = found
            .get(position + 1)
            .map_or(lines.len(), |(next, _)| *next);
        let end = (idx + 39).min(next + SYMBOL_OVERLAP_LINES).min(lines.len());
        symbols.extend(chunk_passages(
            &format!("symbol:{name}; lines:{}-{}", idx + 1, end),
            &lines[start..end].join("\n"),
            Some(start + 1),
            Some(end),
        ));
    }
    symbols
}

fn chunk_passages(
    location: &str,
    text: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Vec<Passage> {
    // every chunk repeats the location
    let location = &short_location(location);
    let chars = text.chars().collect::<Vec<_>>();
    if chars.len() <= MAX_INDEX_CHARS {
        return vec![Passage {
            location: location.to_string(),
            text: text.to_string(),
            start_line,
            end_line,
        }];
    }
    let mut passages = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = (start + MAX_INDEX_CHARS).min(chars.len());
        if end < chars.len() {
            if let Some(relative_break) =
                chars[start..end].iter().rposition(|ch| ch.is_whitespace())
            {
                if relative_break > MAX_INDEX_CHARS / 2 {
                    end = start + relative_break;
                }
            }
        }
        if end <= start {
            end = (start + MAX_INDEX_CHARS).min(chars.len());
        }
        passages.push(Passage {
            location: format!("{location}; chars:{}-{end}", start + 1),
            text: chars[start..end].iter().collect(),
            start_line,
            end_line,
        });
        if end == chars.len() {
            break;
        }
        start = end.saturating_sub(INDEX_OVERLAP_CHARS);
    }
    passages
}

fn short_location(location: &str) -> String {
    match location.char_indices().nth(MAX_LOCATION_CHARS) {
        Some((end, _)) => format!("{}…", &location[..end]),
        None => location.to_string(),
    }
}

fn bounded(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    // too small a limit for the note
    if max_chars < 24 {
        return value.chars().take(max_chars).collect();
    }
    let prefix = value.chars().take(max_chars - 24).collect::<String>();
    format!("{prefix}\n… [bounded output]")
}

#[cfg(test)]
mod tests {
    use super::DocumentIndex;

    #[test]
    fn detects_and_searches_json_and_yaml_with_structural_locations() {
        let json = DocumentIndex::new(
            r#"{"service":{"name":"ledger","retry_count":4},"enabled":true}"#,
            None,
        );
        assert_eq!(json.format(), "json");
        let result = json.search("ledger retry", 4);
        assert!(result.contains("$/service/name"));
        assert!(json
            .read(1, None, Some("$.service.retry_count"), false)
            .unwrap()
            .contains("4"));

        let yaml = DocumentIndex::new("service:\n  name: ledger\n  retries: 4\n", None);
        assert_eq!(yaml.format(), "yaml");
        assert!(yaml.search("ledger", 4).contains("$/service/name"));
        assert!(yaml
            .read(1, None, Some("service.name"), false)
            .unwrap()
            .contains("ledger"));
    }

    #[test]
    fn indexes_code_symbols_markdown_sections_and_plain_text() {
        let code = DocumentIndex::new(
            "pub fn calculate_total() {\n    42\n}\n\nstruct Invoice {}\n",
            None,
        );
        assert_eq!(code.format(), "code");
        assert!(code
            .search("calculate_total", 3)
            .contains("symbol:calculate_total"));

        let markdown =
            DocumentIndex::new("# Intro\nwelcome\n## Findings\nimportant result\n", None);
        assert_eq!(markdown.format(), "markdown");
        assert!(markdown
            .search("important result", 3)
            .contains("section:Findings"));

        let text = DocumentIndex::new("first plain line\nsecond useful evidence\n", None);
        assert_eq!(text.format(), "text");
        assert!(text.search("useful evidence", 3).contains("lines:1-2"));
    }

    #[test]
    fn prose_containing_code_keywords_is_not_misclassified_as_source_code() {
        let prose = DocumentIndex::new(
            "This report explains the method.\nfunction to search the site with the keyword artificial intelligence is conducted.\nNew Zealand: national report\nAdvanced Research (CIFAR)\nHDMI Output (Video)\nint\ninterjection\n",
            None,
        );
        assert_eq!(prose.format(), "text");
        let result = prose.search("keyword artificial intelligence", 4);
        assert!(result.contains("keyword artificial intelligence"));
        assert!(!result.contains("symbol:to"));
        assert!(!result.contains("symbol:interjection"));
    }

    #[test]
    fn syntactically_valid_single_function_is_still_detected_as_code() {
        let source = "function calculateTotal(value) {\n    return value;\n}\n";
        let index = DocumentIndex::new(source, None);
        assert_eq!(index.format(), "code");
        assert!(index
            .search("calculateTotal", 2)
            .contains("symbol:calculateTotal"));
    }

    #[test]
    fn prose_with_an_embedded_code_example_keeps_its_document_modality() {
        let source = concat!(
            "This guide explains how the camera processes pictures.\n",
            "The following example is for advanced integrations.\n",
            "function calculateTotal(value) {\n",
            "    return value;\n",
            "}\n",
            "Use this function only when the application needs a custom workflow.\n",
            "The remaining guide describes menus, safety, and image settings.\n"
        );
        let index = DocumentIndex::new(source, None);
        assert_eq!(index.format(), "text");
        assert!(index
            .search("remaining guide menus image settings", 4)
            .contains("remaining guide"));
    }

    #[test]
    fn technical_manual_with_sparse_code_examples_remains_prose() {
        let mut source = String::from(
            "Developer reference manual: explanations with embedded API examples.\n\n",
        );
        for section in 0..48 {
            source.push_str(&format!(
                "Section {section}: this prose explains the behavior, expected inputs, error handling, compatibility, and recommended usage for the library.\n"
            ));
            if section == 4 {
                source.push_str("enum CBLAS_LAYOUT { CblasRowMajor, CblasColMajor };\n");
                source.push_str("int main() { return 0; }\n");
            }
        }

        let index = DocumentIndex::new(&source, None);
        assert_eq!(index.format(), "text");
        let result = index.search("compatibility recommended usage", 4);
        assert!(result.contains("compatibility"));
        assert!(!result.contains("symbol:main"));
    }

    #[test]
    fn markdown_headings_do_not_hide_a_dense_source_repository() {
        let mut source = String::from("# Package source\n\nImplementation details.\n");
        for name in ["alpha", "beta", "gamma", "delta", "epsilon"] {
            source.push_str(&format!("def {name}(value):\n    return value\n\n"));
        }
        let index = DocumentIndex::new(&source, None);
        assert_eq!(index.format(), "code");
        assert!(index.search("gamma", 3).contains("symbol:gamma"));
    }

    #[test]
    fn a_document_is_indexed_as_a_bounded_number_of_passages() {
        for source in [
            "fn a() {\n".repeat(100_000),
            "x\n".repeat(200_000),
            format!("[{}0]", "0,".repeat(100_000)),
            "# a\nb\n".repeat(50_000),
        ] {
            let index = DocumentIndex::new(&source, None);
            assert!(
                index.passages.len() <= super::MAX_PASSAGES,
                "{}: {}",
                index.format(),
                index.passages.len()
            );
        }
    }

    #[test]
    fn symbols_close_together_do_not_repeat_each_others_lines() {
        let source = "fn a() {}\n".repeat(2_000);
        let index = DocumentIndex::new(&source, None);
        assert_eq!(index.passages.len(), 2_000);
        let indexed: usize = index.passages.iter().map(|p| p.text.len()).sum();
        assert!(indexed < source.len() * 6, "{indexed} of {}", source.len());
    }

    #[test]
    fn long_single_lines_return_the_matching_window_not_only_the_prefix() {
        let source = format!(
            "{}TARGET_FLOOR is the third floor. {}",
            "irrelevant preamble ".repeat(220),
            "irrelevant ending ".repeat(220)
        );
        let index = DocumentIndex::new(&source, None);
        let result = index.search("TARGET_FLOOR third floor", 2);
        assert!(result.contains("TARGET_FLOOR"));
        assert!(result.contains("chars:"));
        assert!(!result.starts_with("No indexed passages"));

        let json = format!("{{\"body\":{:?}}}", source);
        let structured = DocumentIndex::new(&json, None);
        let json_result = structured.search("TARGET_FLOOR third floor", 2);
        assert!(json_result.contains("TARGET_FLOOR"));
        assert!(json_result.contains("$/body"));
    }

    #[test]
    fn labeled_comparison_bounds_total_output_and_query_fanout() {
        let source = "shared evidence for every query. ".repeat(2_000);
        let index = DocumentIndex::new(&source, Some("text"));
        let queries = (0..12)
            .map(|i| (format!("choice-{i}"), "shared evidence".to_string()))
            .collect::<Vec<_>>();

        let output = index.compare(&queries, 12);

        assert!(output.chars().count() <= 9_000);
        for i in 0..8 {
            assert!(output.contains(&format!("choice-{i}:")));
        }
        assert!(output.contains("Only the first 8 of 12 labeled queries were compared."));
        assert!(!output.contains("choice-8:"));
    }

    #[test]
    fn large_reads_are_progressive_but_full_reads_are_explicit_and_measured() {
        let source = format!("{}\n", "evidence ".repeat(2_000));
        let index = DocumentIndex::new(&source, Some("text"));
        let guarded = index.read(1, None, None, false).unwrap();
        assert!(guarded.contains("progressive by default"));
        let full = index.read(1, None, None, true).unwrap();
        assert_eq!(full, source);
        let stats: serde_json::Value = serde_json::from_str(&index.stats_json()).unwrap();
        assert_eq!(stats["full_read_calls"], 1);
        assert!(stats["returned_characters"].as_u64().unwrap() >= source.chars().count() as u64);
    }

    #[test]
    fn inspect_stays_within_the_output_limit() {
        let huge = "h".repeat(2_000_000);
        for source in [
            format!("{{\"{huge}\": 1}}"),
            format!("# {huge}\ntext\n"),
            format!("fn {huge}() {{}}\n"),
        ] {
            for limit in [1, 60, 9_000] {
                let limits = super::DocumentLimits {
                    max_output_chars: Some(limit),
                    ..Default::default()
                };
                let index = DocumentIndex::with_limits(&source, None, limits);
                let output = index.inspect();
                assert!(output.chars().count() <= limit, "{}", index.format());
                assert!(index
                    .passages
                    .iter()
                    .all(|p| p.location.chars().count() < 600));
            }
        }
    }
}
