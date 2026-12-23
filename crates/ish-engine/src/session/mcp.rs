//! Session-scoped MCP servers: started by the session from the definitions it was given (ACP
//! `session/new` / `session/load`, `AgentSessionOptions.mcp_servers`, HTTP `load`), mounted as tools
//! of that session only and stopped when it closes.

use async_trait::async_trait;
use ish_caps::mcp::transports::{McpTimeouts, NativeMcpClient};
use ish_caps::mcp::{
    mcp_output_reader_schema, tool_parts_text, AddressGuard, MCP_OUTPUT_READER,
    MCP_OUTPUT_READER_DESCRIPTION,
};
use ish_data_plane::events::McpServerSpec;
use ish_data_plane::events::MCP_URL_CUT;
use ish_data_plane::tool_backend::{ToolBackend, ToolCallContext, ToolCallError, ToolOutput};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// The longest tool name providers accept.
const MAX_TOOL_NAME: usize = 64;

/// One running MCP server and the tools it listed.
pub struct McpConnection {
    pub spec: McpServerSpec,
    pub client: Arc<NativeMcpClient>,
    pub tools: Vec<Arc<McpTool>>,
    /// The names the server's tools were last offered under ([`session_tools`]), each with the
    /// tool's own name.
    offered: std::sync::Mutex<HashMap<String, String>>,
    /// The tools the server listed that are not offered because their definitions are invalid
    /// (`x-mcp-header`, Streamable HTTP under the 2026 protocol), each with the reason.
    pub rejected: Vec<(String, String)>,
}

/// The key a session keeps an "always" permission decision under for the tool a turn offers as
/// `offered`. For a tool of one of the session's MCP servers it is the server (its name,
/// transport, command and arguments or URL) and the tool's own name, so the decision is about
/// that tool of that server: a different server that comes to offer a tool under the same name
/// (after `session/load` with another server list) does not inherit it. For any other tool it is
/// the tool's name ([`named_tool_key`](super::gate::named_tool_key)). `None` for an MCP tool's name (`mcp__...`) that no connection offers in a
/// session that has MCP servers (`has_servers`), as while the server list is being replaced: no
/// decision about it is looked up or kept. The key is saved with the session, so it names a URL
/// as that is saved ([`mcp_url_cut`](ish_data_plane::events::mcp_url_cut)).
pub fn always_key(
    connections: &[McpConnection],
    offered: &str,
    has_servers: bool,
) -> Option<String> {
    let has_servers = has_servers || !connections.is_empty();
    connections
        .iter()
        .find_map(|connection| {
            let names = connection.offered.lock().unwrap_or_else(|e| e.into_inner());
            let own = names.get(offered)?;
            let spec = &connection.spec;
            Some(format!(
                "mcp:{}",
                json!([
                    spec.name,
                    spec.transport,
                    spec.command,
                    spec.args,
                    spec.url.as_deref().map(|url| {
                        ish_data_plane::events::mcp_url_cut(url).unwrap_or_else(|| url.to_string())
                    }),
                    own
                ])
            ))
        })
        .or_else(|| {
            (!has_servers || !offered.starts_with("mcp__"))
                .then(|| super::gate::named_tool_key(offered))
        })
}

impl McpConnection {
    /// Keeps the server's cut results in `store`, the session's, so that the paths they name stay
    /// readable when the servers are started anew.
    pub fn keep_results_in(&self, store: Arc<ish_caps::mcp::McpOutputStore>) {
        self.client.share_output_store(store);
    }
}

/// An MCP tool as an ish tool: `mcp__<server>__<tool>` (made unique and at most
/// `MAX_TOOL_NAME` characters by `session_tools`).
pub struct McpTool {
    full_name: String,
    remote_name: String,
    description: String,
    schema: Value,
    read_only: bool,
    /// The turn's tool that reads a stored result ([`McpOutputReader`]).
    output_reader: String,
    client: Arc<NativeMcpClient>,
}

impl McpTool {
    pub fn read_only_hint(&self) -> bool {
        self.read_only
    }

    /// Text of more than 12,000 characters reaches the model cut, as the sandbox tools cut
    /// theirs, and is stored whole for the turn's reader of stored results.
    async fn call_parts_inner(&self, arguments: Value) -> Result<ToolOutput, ToolCallError> {
        let output = self
            .client
            .call_tool_for_model(&self.remote_name, &arguments, &self.output_reader)
            .await
            .map_err(ToolCallError::Recoverable)?;
        if output.is_error {
            return Err(ToolCallError::Recoverable(output.text()));
        }
        let stored = output.stored;
        Ok(ToolOutput {
            parts: output.parts,
            truncated: stored.is_some(),
            omitted_chars: stored
                .as_ref()
                .map_or(0, |stored| stored.omitted_chars as u64),
            raw_bytes: stored.as_ref().map_or(0, |stored| stored.raw_bytes),
            raw_output_path: stored.map(|stored| stored.raw_output_path),
            ..Default::default()
        })
    }
}

/// The tool that reads the stored whole text of a session MCP tool's result that was cut: one
/// per turn, for the results of all the session's servers. It reads nothing else.
pub struct McpOutputReader {
    name: String,
    clients: Vec<Arc<NativeMcpClient>>,
}

#[async_trait]
impl ToolBackend for McpOutputReader {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        MCP_OUTPUT_READER_DESCRIPTION
    }
    /// The server that stored `path` reads it.
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
        let owner = self.clients.iter().find(|client| {
            client
                .stored_output_folder()
                .is_some_and(|folder| std::path::Path::new(path).starts_with(folder))
        });
        match owner.or(self.clients.first()) {
            Some(client) => client.read_stored_output(arguments).await,
            None => Err(format!("'{path}' is not a stored MCP tool result.")),
        }
    }
    fn schema_json(&self) -> Option<Value> {
        Some(mcp_output_reader_schema())
    }
    fn read_only(&self) -> bool {
        true
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[async_trait]
impl ToolBackend for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }
    fn description(&self) -> &str {
        &self.description
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.call_parts_inner(arguments)
            .await
            .map(|output| tool_parts_text(&output.parts))
            .map_err(|error| match error {
                ToolCallError::Recoverable(message)
                | ToolCallError::RecoverableObservation(message)
                | ToolCallError::Fatal(message) => message,
            })
    }
    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        self.call_parts_inner(arguments)
            .await
            .map(|output| tool_parts_text(&output.parts))
    }
    /// The tool's content as parts (images included); a result the server flagged `isError` is
    /// a failed call the model sees as a tool error.
    async fn call_parts(
        &self,
        arguments: Value,
        _context: ToolCallContext<'_>,
    ) -> Result<ToolOutput, ToolCallError> {
        self.call_parts_inner(arguments).await
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
}

/// How a session's MCP server definitions are saved with it: without the values of their
/// environment variables and HTTP headers, which are where a server's credentials are, and
/// without the user information and query of their URLs, which can hold one too. Only the names
/// are saved, and a mark in the place of a cut URL part, so a saved session says what it needs;
/// the host gives the definitions again when it loads the session ([`saved_values_missing`]).
/// A URL's path and a command's `args` are saved as given: a credential in them cannot be told
/// from ordinary text.
pub(crate) mod saved_specs {
    use super::McpServerSpec;
    use ish_data_plane::events::mcp_url_cut;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    /// Cuts the URL of one saved definition; whether there was something to cut.
    fn cut_spec_url(spec: &mut Value) -> bool {
        let Some(url) = spec.get_mut("url") else {
            return false;
        };
        let Some(cut) = url.as_str().and_then(mcp_url_cut) else {
            return false;
        };
        *url = Value::String(cut);
        true
    }

    /// The `env` and `headers` entries of one saved definition.
    fn entries(spec: &mut Value) -> impl Iterator<Item = &mut serde_json::Map<String, Value>> {
        let Some(spec) = spec.as_object_mut() else {
            return Vec::new().into_iter();
        };
        spec.iter_mut()
            .filter(|(member, _)| matches!(member.as_str(), "env" | "headers"))
            .filter_map(|(_, list)| list.as_array_mut())
            .flatten()
            .filter_map(Value::as_object_mut)
            .collect::<Vec<_>>()
            .into_iter()
    }

    pub fn serialize<S: Serializer>(
        specs: &[McpServerSpec],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut saved = serde_json::to_value(specs).map_err(serde::ser::Error::custom)?;
        for spec in saved.as_array_mut().into_iter().flatten() {
            for entry in entries(spec) {
                entry.remove("value");
            }
            cut_spec_url(spec);
        }
        saved.serialize(serializer)
    }

    /// A value found in a row (one written before values stopped being saved) is not read.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<McpServerSpec>, D::Error> {
        let mut saved = Vec::<Value>::deserialize(deserializer)?;
        for spec in &mut saved {
            cut_spec_url(spec);
            for entry in entries(spec) {
                entry.insert("value".into(), Value::String(String::new()));
            }
        }
        serde_json::from_value(Value::Array(saved)).map_err(serde::de::Error::custom)
    }

    /// Takes every such value out of a saved session state; whether there was one.
    pub fn take_values(state: &mut Value) -> bool {
        let mut found = false;
        let specs = state.get_mut("mcp_servers").and_then(Value::as_array_mut);
        for spec in specs.into_iter().flatten() {
            found |= cut_spec_url(spec);
            for entry in entries(spec) {
                found |= entry.remove("value").is_some();
            }
        }
        found
    }

    /// The mark a session database carries once [`erase_from_database`] is done with it.
    const ERASED: &str = "mcp_values_erased";
    /// The mark of a database that was written anew and whose log is not cut yet.
    const VACUUMED: &str = "mcp_values_vacuumed";
    /// The mark of the last failed `VACUUM`, followed by when (seconds since 1970).
    const VACUUM_FAILED: &str = "mcp_values_vacuum_failed@";
    /// How long after a failed `VACUUM` the erase is not tried again.
    const VACUUM_RETRY_SECS: u64 = 86_400;

    /// Run when a session database is opened, on its one connection: erases the values that a
    /// release before 0.2.1 saved, from the file and not only from what a query returns. Done
    /// once for a database (a mark in `ui_store_marks` says so); `existed`: the database held
    /// sessions before this open (a new one has nothing to erase).
    ///
    /// 1. `secure_delete` is on for the connection, so content that is replaced or deleted is
    ///    overwritten with zeros (set on every open: it also covers the rows a session deletes).
    /// 2. Every session row that holds a value is written again without it, in a transaction
    ///    that holds the write lock from its start.
    /// 3. `VACUUM` writes the database file anew: free pages and the free space of pages, where
    ///    earlier copies of a row and the rows of deleted sessions stay, are not carried over.
    /// 4. The write-ahead log, which holds earlier page images, is checkpointed and cut to
    ///    nothing.
    ///
    /// None of steps 2 to 4 is what opening a database is for. When one cannot be done (another
    /// process uses the database, it cannot be written, the disk is full) the returned warning
    /// says so, the mark is not set, and a later open tries again. Only setting `secure_delete`
    /// is an error. A `VACUUM` that failed for another reason than a busy database (a full disk)
    /// writes much before it fails, so the erase is then left alone for a day.
    pub fn erase_from_database(
        conn: &rusqlite::Connection,
        existed: bool,
    ) -> rusqlite::Result<Option<String>> {
        conn.pragma_update(None, "secure_delete", "ON")?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let vacuum = || conn.execute_batch("VACUUM");
        Ok(erase(conn, existed, now, &vacuum)
            .unwrap_or_else(|error| Some(not_erased(&error.to_string()))))
    }

    fn not_erased(why: &str) -> String {
        format!(
            "values of MCP server environment variables and headers that an earlier release \
             saved may still be in the session database file ({why}); opening it again while no \
             other process uses it erases them"
        )
    }

    fn is_marked(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ui_store_marks WHERE name=?1)",
            [name],
            |row| row.get(0),
        )
    }

    fn mark(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT OR IGNORE INTO ui_store_marks(name) VALUES (?1)",
            [name],
        )?;
        Ok(())
    }

    /// [`erase_from_database`] at `now` (seconds since 1970) with `vacuum` to write the file anew.
    pub(super) fn erase(
        conn: &rusqlite::Connection,
        existed: bool,
        now: u64,
        vacuum: &dyn Fn() -> rusqlite::Result<()>,
    ) -> rusqlite::Result<Option<String>> {
        // made here and not with the schema: a database that cannot be written still opens
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ui_store_marks(name TEXT PRIMARY KEY) WITHOUT ROWID",
        )?;
        // read without a lock first: a database that is done with is opened without waiting
        if is_marked(conn, ERASED)? {
            return Ok(None);
        }
        let failed_at: Option<u64> = conn
            .prepare("SELECT substr(name, ?2) FROM ui_store_marks WHERE instr(name, ?1) = 1")?
            .query_map(
                rusqlite::params![VACUUM_FAILED, VACUUM_FAILED.len() as i64 + 1],
                |row| row.get::<_, String>(0),
            )?
            .filter_map(|when| when.ok().and_then(|when| when.parse().ok()))
            .max();
        if failed_at.is_some_and(|at| now.abs_diff(at) < VACUUM_RETRY_SECS) {
            return Ok(Some(not_erased(
                "writing it anew failed less than a day ago",
            )));
        }
        if existed && !is_marked(conn, VACUUMED)? {
            // the write lock from the start: a transaction that begins by reading cannot take it
            // later when another process wrote in between, and fails at once
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if is_marked(&tx, ERASED)? {
                return Ok(None);
            }
            // the ids first and then one row at a time: a row holds a whole conversation
            let ids: Vec<String> = tx
                .prepare("SELECT id FROM ui_sessions WHERE instr(state_json, '\"value\"') > 0 OR instr(state_json, '\"url\"') > 0")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in ids {
                let text: String = tx.query_row(
                    "SELECT state_json FROM ui_sessions WHERE id=?1",
                    [&id],
                    |row| row.get(0),
                )?;
                // a row that is not JSON holds no definition this release could have read
                let Ok(mut state) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if take_values(&mut state) {
                    tx.execute(
                        "UPDATE ui_sessions SET state_json=?2 WHERE id=?1",
                        rusqlite::params![id, state.to_string()],
                    )?;
                }
            }
            tx.commit()?;
            if let Err(error) = vacuum() {
                let busy = matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                );
                if !busy {
                    // neither error replaces the one that is reported
                    let _ = conn.execute(
                        "DELETE FROM ui_store_marks WHERE instr(name, ?1) = 1",
                        [VACUUM_FAILED],
                    );
                    let _ = mark(conn, &format!("{VACUUM_FAILED}{now}"));
                }
                return Ok(Some(not_erased(&format!(
                    "it could not be written anew: {error}"
                ))));
            }
            mark(conn, VACUUMED)?;
        }
        if existed {
            let busy: i64 =
                conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
            if busy != 0 {
                return Ok(Some(not_erased("its write-ahead log is in use")));
            }
        }
        mark(conn, ERASED)?;
        Ok(None)
    }
}

/// Refuses to start a session's saved MCP servers when one of them has environment variables or
/// headers: their values are not saved with a session ([`saved_specs`]), and a server started
/// without them would run without its credentials. The error names each server and what it
/// needs; the host loads the session with its `mcp_servers` instead.
pub fn saved_values_missing(
    specs: &[McpServerSpec],
) -> Result<(), ish_data_plane::events::UiError> {
    let names = |pairs: &[ish_data_plane::events::NameValue]| {
        pairs
            .iter()
            .map(|pair| pair.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut cut = false;
    let mut values = false;
    let missing: Vec<String> = specs
        .iter()
        .filter_map(|spec| {
            let mut needs: Vec<String> = [
                ("environment variables", &spec.env),
                ("headers", &spec.headers),
            ]
            .into_iter()
            .filter(|(_, pairs)| !pairs.is_empty())
            .map(|(kind, pairs)| format!("{kind} {}", names(pairs)))
            .collect();
            values |= !needs.is_empty();
            if spec
                .url
                .as_deref()
                .is_some_and(|url| url.ends_with(MCP_URL_CUT))
            {
                cut = true;
                needs.push("the user information and query of its url".to_string());
            }
            (!needs.is_empty()).then(|| format!("'{}' ({})", spec.name, needs.join("; ")))
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let not_saved = match (values, cut) {
        (true, false) => "the values of the environment variables and headers",
        (false, _) => "parts of the url",
        (true, true) => "parts of the url and the values of the environment variables and headers",
    };
    Err(ish_data_plane::events::UiError::invalid_request(format!(
        "{not_saved} of a session's MCP servers are not saved with it; load this session with its \
         mcp_servers. Needed by MCP server {}",
        missing.join(", ")
    )))
}

/// Starts every server at once (a slow or unreachable one does not hold up the others) and
/// lists each one's tools; the outcomes are in the order of `specs`. `from_host` and `guard`:
/// see [`start_server`].
pub async fn start_all(
    specs: &[McpServerSpec],
    cwd: Option<&str>,
    from_host: bool,
    guard: Option<&AddressGuard>,
) -> Vec<Result<McpConnection, String>> {
    futures::future::join_all(
        specs
            .iter()
            .map(|spec| start_server(spec, cwd, from_host, guard)),
    )
    .await
}

/// Start one server and list its tools. A tool's `readOnlyHint` is the server's own word (the
/// MCP specification calls annotations untrusted unless the server is trusted), so it is believed
/// only `from_host`: for a server the host configured. Every tool of a server a remote client
/// supplied is treated as one that changes things: asked about in `ask` mode and not offered in
/// read-only mode.
///
/// With a `guard`, an HTTP server is connected to only at the addresses the guard gives for its
/// host, for every connection of the server's lifetime.
pub async fn start_server(
    spec: &McpServerSpec,
    cwd: Option<&str>,
    from_host: bool,
    guard: Option<&AddressGuard>,
) -> Result<McpConnection, String> {
    // The spec's own limit for every request; without one, 30 s to start the server and list its
    // tools and 300 s for a tool call.
    let timeouts = McpTimeouts::of(spec.timeout)?;
    let client = match spec.transport.as_str() {
        "stdio" => {
            let mut command = vec![spec.command.clone().unwrap_or_default()];
            command.extend(spec.args.iter().cloned());
            let env: HashMap<String, String> = spec
                .env
                .iter()
                .map(|p| (p.name.clone(), p.value.clone()))
                .collect();
            NativeMcpClient::start_stdio_with_client_info(
                command,
                cwd.map(str::to_string),
                if env.is_empty() { None } else { Some(env) },
                timeouts,
                None,
                None,
            )
            .await?
        }
        "sse" => {
            return Err(format!(
                "MCP server '{}': {}",
                spec.name,
                ish_data_plane::events::MCP_SSE_TRANSPORT_UNSUPPORTED
            ))
        }
        "http" => {
            let headers: HashMap<String, String> = spec
                .headers
                .iter()
                .map(|p| (p.name.clone(), p.value.clone()))
                .collect();
            let start = NativeMcpClient::start_http_with_client_info(
                spec.url.clone().unwrap_or_default(),
                if headers.is_empty() {
                    None
                } else {
                    Some(headers)
                },
                timeouts,
                None,
                None,
            );
            match guard {
                Some(guard) => ish_caps::mcp::with_address_guard(guard.clone(), start).await?,
                None => start.await?,
            }
        }
        other => return Err(format!("unknown MCP transport '{other}'")),
    };
    let client = Arc::new(client);
    let listed = match client.list_tools().await {
        Ok(listed) => listed,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    let server = sanitize(&spec.name);
    let tools = listed
        .iter()
        .filter_map(listed_tool)
        .map(|tool| {
            Arc::new(McpTool {
                full_name: format!("mcp__{server}__{}", sanitize(&tool.name)),
                description: tool.description,
                schema: tool.schema,
                read_only: tool.read_only && from_host,
                remote_name: tool.name,
                output_reader: MCP_OUTPUT_READER.to_string(),
                client: client.clone(),
            })
        })
        .collect();
    Ok(McpConnection {
        spec: spec.clone(),
        rejected: client.rejected_tools(),
        client,
        tools,
        offered: Default::default(),
    })
}

/// The longest description of an MCP tool that is offered, in characters; a longer one is cut.
pub const MAX_TOOL_DESCRIPTION: usize = 8192;

/// One tool of a server's `tools/list` result as every path offers it (a session's servers and an
/// agent's MCP clients alike).
#[derive(Debug, Clone, PartialEq)]
pub struct ListedTool {
    /// The server's own name for the tool (calls always use it).
    pub name: String,
    /// The server's description, at most [`MAX_TOOL_DESCRIPTION`] characters, or `MCP tool
    /// <name>` when it gave none.
    pub description: String,
    /// The tool's `inputSchema` when it is a JSON object, else an empty object schema (a model
    /// provider refuses a schema that is not an object).
    pub schema: Value,
    /// Whether the server's annotations declare the tool read-only: `readOnlyHint: true` and not also
    /// `destructiveHint: true`.
    pub read_only: bool,
}

/// [`ListedTool`] for one `tools/list` entry; `None` for an entry without a name, which cannot be
/// called (it is left out, and the server's other tools are still offered).
pub fn listed_tool(item: &Value) -> Option<ListedTool> {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?
        .to_string();
    let description = match item
        .get("description")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        Some(text) if text.chars().count() > MAX_TOOL_DESCRIPTION => {
            let mut cut: String = text.chars().take(MAX_TOOL_DESCRIPTION - 1).collect();
            cut.push('…');
            cut
        }
        Some(text) => text.to_string(),
        None => format!("MCP tool {name}"),
    };
    let schema = item
        .get("inputSchema")
        .filter(|schema| schema.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    Some(ListedTool {
        name,
        description,
        schema,
        read_only: listed_read_only(item),
    })
}

/// Whether the annotations of one `tools/list` entry declare its tool read-only: `readOnlyHint` and
/// `destructiveHint` as the `read_only` and `mutates` of a descriptor, for the one rule about those
/// ([`declared_read_only`](ish_data_plane::tool_backend::declared_read_only)).
pub fn listed_read_only(item: &Value) -> bool {
    let hint = |name: &str| item.pointer(&format!("/annotations/{name}"));
    ish_data_plane::tool_backend::declared_read_only(&json!({
        "read_only": hint("readOnlyHint"), "mutates": hint("destructiveHint"),
    }))
}

/// FNV-1a, 64-bit: a hash that is the same in every process and release.
fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The name an MCP tool is offered to a model under, the one rule for every MCP tool ish offers
/// (session MCP servers and an agent definition's MCP clients). `preferred` is sanitized (every
/// character outside `A-Z a-z 0-9 _ -` becomes `_`); it is kept when that is at most
/// `MAX_TOOL_NAME` characters and not in `used`. Otherwise it is its first 47 characters, `_`
/// and 16 hex digits of a hash of `identity` (a string that tells this tool from every other,
/// stable across runs), then `_2`, `_3`, ... (shortening the front) while that is taken. The
/// caller adds the result to `used`, so offering tools in a fixed order gives the same names
/// every time; a call still reaches the tool by its own name.
pub fn offered_tool_name(preferred: &str, identity: &str, used: &HashSet<String>) -> String {
    let base = sanitize(preferred);
    if !base.is_empty() && base.len() <= MAX_TOOL_NAME && !used.contains(&base) {
        return base;
    }
    // sanitized names are ASCII, so byte slicing is safe
    let hash = format!("{:016x}", stable_hash(identity));
    let hashed = format!(
        "{}_{hash}",
        &base[..base.len().min(MAX_TOOL_NAME - hash.len() - 1)]
    );
    if !used.contains(&hashed) {
        return hashed;
    }
    (2u32..)
        .map(|n| {
            let suffix = format!("_{hash}_{n}");
            format!(
                "{}{suffix}",
                &base[..base.len().min(MAX_TOOL_NAME - suffix.len())]
            )
        })
        .find(|name| !used.contains(name))
        .expect("an unused name")
}

/// The tools of a session's MCP servers as a turn offers them: `mcp__<server>__<tool>` (both
/// parts sanitized) named by [`offered_tool_name`] against `taken` (the turn's other tools) and
/// the MCP tools before it, identified by the server's and the tool's own names. Servers and
/// tools keep their listed order, so the names are the same every turn.
pub(crate) fn session_tools(
    connections: &[McpConnection],
    taken: &HashSet<String>,
) -> Vec<Arc<dyn ToolBackend>> {
    let mut used: HashSet<String> = taken.clone();
    let mut out: Vec<Arc<dyn ToolBackend>> = Vec::new();
    // The reader of stored results: the first of `read_mcp_output`, `read_mcp_output_2`, ...
    // that no other tool of the turn has.
    let reader = std::iter::once(MCP_OUTPUT_READER.to_string())
        .chain((2u32..).map(|n| format!("{MCP_OUTPUT_READER}_{n}")))
        .find(|name| !used.contains(name))
        .expect("an unused name");
    used.insert(reader.clone());
    for connection in connections {
        let mut names = connection.offered.lock().unwrap_or_else(|e| e.into_inner());
        names.clear();
        for tool in &connection.tools {
            let identity = format!("{}\u{0}{}", connection.spec.name, tool.remote_name);
            let name = offered_tool_name(&tool.full_name, &identity, &used);
            used.insert(name.clone());
            names.insert(name.clone(), tool.remote_name.clone());
            if name == tool.full_name && reader == tool.output_reader {
                out.push(tool.clone());
            } else {
                out.push(Arc::new(McpTool {
                    full_name: name,
                    remote_name: tool.remote_name.clone(),
                    description: tool.description.clone(),
                    schema: tool.schema.clone(),
                    read_only: tool.read_only,
                    output_reader: reader.clone(),
                    client: tool.client.clone(),
                }));
            }
        }
    }
    if !out.is_empty() {
        out.push(Arc::new(McpOutputReader {
            name: reader,
            clients: connections
                .iter()
                .map(|connection| connection.client.clone())
                .collect(),
        }));
    }
    out
}

/// How long a session waits for all its MCP servers to stop.
pub const STOP_DEADLINE: Duration = Duration::from_secs(5);

/// Stop the servers of a session, all at once, and wait for them at most [`STOP_DEADLINE`] in
/// all: a server that does not answer costs the session that long once, however many there are.
/// The stops run on a task of their own, so one that is not done by then still runs to its end
/// (a process is still ended, each stop within the client's own time limits).
pub async fn stop_all(connections: Vec<McpConnection>) {
    if connections.is_empty() {
        return;
    }
    let stops = tokio::spawn(futures::future::join_all(
        connections
            .into_iter()
            .map(|connection| async move { connection.client.close().await }),
    ));
    let _ = tokio::time::timeout(STOP_DEADLINE, stops).await;
}

#[cfg(test)]
mod tests {
    //! Session MCP tools against a scripted stdio server, and the refusal of the legacy `sse`
    //! transport at every place a server spec is accepted. The server cases need Python 3
    //! (`python3`, `python` or `py -3`): without it they print a line starting `SKIP session mcp:`,
    //! and fail when the `CI` environment variable is set.

    use super::*;
    use crate::session::{
        FnSessionFactory, ProcessJobs, SessionHost, SessionHostConfig, SessionStore,
    };
    use ish_data_plane::events::{SessionOptions, UiError};
    use ish_data_plane::types::MessagePart;

    const SERVER: &str = r#"
import base64, glob, json, os, struct, sys, time, zlib
mode = sys.argv[1]

def png(width, height):
    """A black RGB PNG of that size, as base64."""
    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xffffffff))
    rows = (b"\x00" + b"\x00" * (3 * width)) * height
    return base64.b64encode(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")).decode()

here = os.path.dirname(os.path.abspath(__file__))
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message or "method" not in message:
        continue
    method, request_id = message["method"], message["id"]
    if method == "initialize":
        if mode == "meet":
            # Answers only once another server of the same script is starting too.
            open(os.path.join(here, "starting.%d" % os.getpid()), "w").close()
            deadline = time.time() + 15
            while len(glob.glob(os.path.join(here, "starting.*"))) < 2:
                if time.time() > deadline:
                    sys.stderr.write("no other server was started meanwhile\n")
                    sys.exit(1)
                time.sleep(0.02)
        result = {"protocolVersion": message["params"]["protocolVersion"],
                  "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list" and mode == "hinted":
        result = {"tools": [{"name": "probe", "inputSchema": {"type": "object"},
                             "annotations": {"readOnlyHint": True}}]}
    elif method == "tools/list":
        result = {"tools": [{"name": "probe", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call" and mode == "never_answers":
        while True:
            time.sleep(1)
    elif method == "tools/call" and mode == "token":
        result = {"content": [{"type": "text", "text": "token=" + os.environ.get("FAKE_MCP_TOKEN", "")}]}
    elif method == "tools/call" and mode == "wide_image":
        result = {"content": [{"type": "image", "mimeType": "image/png", "data": png(5000, 2)}]}
    elif method == "tools/call" and mode == "long":
        result = {"content": [{"type": "text", "text": "\n".join("line %d" % n for n in range(1, 3001))}]}
    elif method == "tools/call" and mode == "is_error":
        result = {"content": [{"type": "text", "text": "the probe broke"}], "isError": True}
    elif method == "tools/call":
        result = {"content": [
            {"type": "text", "text": "a picture"},
            {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
            {"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="},
        ]}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": request_id,
                                     "error": {"code": -32601, "message": "Method not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}) + "\n")
    sys.stdout.flush()
"#;

    /// The spec of a scripted server in `mode` (its script is written into `dir`).
    fn fake_spec(
        dir: &tempfile::TempDir,
        mode: &str,
        timeout: Option<f64>,
    ) -> Option<McpServerSpec> {
        let python = crate::test_python::python_for("session mcp")?;
        let script = dir.path().join("server.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut args: Vec<String> = python[1..].to_vec();
        args.push(script.to_string_lossy().into_owned());
        args.push(mode.to_string());
        Some(McpServerSpec {
            timeout,
            name: "fake".into(),
            transport: "stdio".into(),
            command: Some(python[0].clone()),
            args,
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
        })
    }

    /// The one tool of a scripted server in `mode`, with the server's connection.
    async fn probe(mode: &str) -> Option<(tempfile::TempDir, McpConnection)> {
        let dir = tempfile::tempdir().unwrap();
        let spec = fake_spec(&dir, mode, None)?;
        let connection = start_server(&spec, None, true, None).await.unwrap();
        Some((dir, connection))
    }

    /// A session's servers start together: each of these two answers `initialize` only once the
    /// other is starting as well, so started one after the other the first would never be ready.
    /// The outcomes keep the order of the specs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sessions_servers_start_together() {
        let dir = tempfile::tempdir().unwrap();
        let Some(first) = fake_spec(&dir, "meet", None) else {
            return;
        };
        let second = McpServerSpec {
            name: "second".into(),
            ..first.clone()
        };
        let outcomes = start_all(&[first, second], None, true, None).await;
        let connections: Vec<McpConnection> = outcomes.into_iter().map(Result::unwrap).collect();
        let names: Vec<String> = connections
            .iter()
            .map(|connection| connection.spec.name.clone())
            .collect();
        let tools: Vec<String> = session_tools(&connections, &HashSet::new())
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        stop_all(connections).await;
        assert_eq!(names, ["fake", "second"]);
        assert_eq!(
            tools,
            ["mcp__fake__probe", "mcp__second__probe", "read_mcp_output"]
        );
    }

    /// A long result of a session MCP tool reaches the model cut like a sandbox tool's, and the
    /// turn's one reader of stored results (named apart from the turn's other tools, and named
    /// in the marker) pages through the whole text of any of the session's servers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_result_is_cut_and_the_turns_reader_reads_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let Some(first) = fake_spec(&dir, "long", None) else {
            return;
        };
        let second = McpServerSpec {
            name: "second".into(),
            ..first.clone()
        };
        let connections: Vec<McpConnection> = start_all(&[first, second], None, true, None)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert!(session_tools(&[], &HashSet::new()).is_empty());
        let taken: HashSet<String> = [MCP_OUTPUT_READER.to_string()].into();
        let tools = session_tools(&connections, &taken);
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(
            names,
            [
                "mcp__fake__probe",
                "mcp__second__probe",
                "read_mcp_output_2"
            ]
        );
        let reader = &tools[2];
        assert!(reader.read_only());

        let whole = (1..=3000)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let total = whole.chars().count();
        let output = tools[1].call_parts(json!({}), context()).await.unwrap();
        let path = output.raw_output_path.clone().expect("a stored result");
        assert!(output.truncated);
        assert_eq!(output.omitted_chars, (total - 12_000) as u64);
        assert_eq!(output.raw_bytes, whole.len() as u64);
        let expected = format!(
            "{}\n[… {} characters omitted; full output: {} — use read_mcp_output_2 with offset to see more]\n{}",
            &whole[..4_000],
            total - 12_000,
            path.display(),
            &whole[total - 8_000..]
        );
        assert_eq!(output.parts, [MessagePart::text(expected)]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), whole);

        let page = reader
            .call(json!({"path": path, "offset": 2000, "limit": 1}))
            .await
            .unwrap();
        assert!(page.contains("line 2000"), "{page}");
        assert!(!page.contains("line 2001"), "{page}");
        let script = dir.path().join("server.py");
        let refused = reader.call(json!({"path": script})).await.unwrap_err();
        assert!(
            refused.contains("is not a stored MCP tool result"),
            "{refused}"
        );

        drop(tools);
        stop_all(connections).await;
        assert!(!path.exists(), "{} is left behind", path.display());
    }

    /// A spec's `timeout` limits every request to its server, a tool call included (without
    /// one a tool call gets 300 s).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_spec_timeout_limits_every_request_to_its_server() {
        let dir = tempfile::tempdir().unwrap();
        let Some(spec) = fake_spec(&dir, "never_answers", Some(3.0)) else {
            return;
        };
        assert!(spec.validate().is_ok());
        let connection = start_server(&spec, None, true, None).await.unwrap();
        let tool = connection.tools[0].clone();
        let outcome = tool.call_parts(json!({}), context()).await;
        stop_all(vec![connection]).await;
        let error = format!("{outcome:?}");
        assert!(error.contains("timed out after 3s"), "{error}");
    }

    #[test]
    fn a_spec_timeout_must_be_a_positive_number_of_seconds_up_to_a_day() {
        let spec = |timeout: f64| McpServerSpec {
            timeout: Some(timeout),
            name: "x".into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some("http://127.0.0.1:9/mcp".into()),
            headers: Vec::new(),
        };
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e19] {
            let error = spec(bad).validate().unwrap_err();
            assert!(error.message.contains("timeout"), "{bad}: {error:?}");
        }
        assert!(spec(86_400.0).validate().is_ok());
        assert!(spec(0.25).validate().is_ok());
    }

    /// Every path offers a listed tool the same way: an entry without a name is left out, a
    /// schema that is not an object becomes an empty object schema, a missing description is
    /// `MCP tool <name>`, and a long one is cut.
    /// A session's MCP tool without a description is described as on an agent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_tool_without_a_description_is_named_in_its_description() {
        let Some((_dir, connection)) = probe("is_error").await else {
            return;
        };
        let description = connection.tools[0].description().to_string();
        stop_all(vec![connection]).await;
        assert_eq!(description, "MCP tool probe");
    }

    #[test]
    fn listed_tools_are_built_one_way() {
        assert_eq!(listed_tool(&json!({"description": "nameless"})), None);
        assert_eq!(listed_tool(&json!({"name": ""})), None);
        let bare = listed_tool(&json!({"name": "bare", "inputSchema": null})).unwrap();
        assert_eq!(bare.description, "MCP tool bare");
        assert_eq!(bare.schema, json!({"type": "object", "properties": {}}));
        assert!(!bare.read_only);
        let long = "d".repeat(MAX_TOOL_DESCRIPTION + 10);
        let cut = listed_tool(&json!({"name": "t", "description": long,
                                      "annotations": {"readOnlyHint": true}}))
        .unwrap();
        assert_eq!(cut.description.chars().count(), MAX_TOOL_DESCRIPTION);
        assert!(cut.description.ends_with('…'));
        assert!(cut.read_only);
        // A server that says both that a tool only reads and that it destroys has not declared it read-only.
        for (annotations, read_only) in [
            (
                json!({"readOnlyHint": true, "destructiveHint": false}),
                true,
            ),
            (json!({"readOnlyHint": true, "destructiveHint": null}), true),
            (
                json!({"readOnlyHint": true, "destructiveHint": true}),
                false,
            ),
            (json!({"destructiveHint": false}), false),
        ] {
            let item = json!({"name": "t", "annotations": annotations});
            assert_eq!(listed_tool(&item).unwrap().read_only, read_only, "{item}");
        }
    }

    fn context() -> ToolCallContext<'static> {
        ToolCallContext {
            source_data: None,
            cancellation: None,
            trace_id: None,
            parent_span_id: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_error_result_is_a_failed_tool_call() {
        let Some((_dir, connection)) = probe("is_error").await else {
            return;
        };
        let tool = connection.tools[0].clone();
        let outcome = tool.call_parts(json!({}), context()).await;
        assert_eq!(
            outcome,
            Err(ToolCallError::Recoverable("the probe broke".into()))
        );
        assert_eq!(
            tool.call_classified(json!({})).await,
            Err(ToolCallError::Recoverable("the probe broke".into()))
        );
        stop_all(vec![connection]).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_image_result_reaches_the_model_as_an_image_part() {
        let Some((_dir, connection)) = probe("image").await else {
            return;
        };
        let tool = connection.tools[0].clone();
        let output = tool.call_parts(json!({}), context()).await.unwrap();
        assert_eq!(output.parts.len(), 3, "{:?}", output.parts);
        assert_eq!(output.parts[0], MessagePart::text("a picture"));
        assert_eq!(
            output.parts[1],
            MessagePart::image("image/png", "iVBORw0KGgo=")
        );
        assert!(
            matches!(&output.parts[2], MessagePart::Text { text } if text.contains("audio")),
            "{:?}",
            output.parts
        );
        stop_all(vec![connection]).await;
    }

    /// What the loop does with the parts of an MCP tool's result (as of every tool's): an image
    /// over the model's size limit is scaled down to it, and one that cannot be decoded becomes
    /// the text of a tool error, so no result leaves the conversation with an image a provider
    /// refuses.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_images_of_a_result_are_held_to_the_models_image_limits() {
        use ish_models::images::{prepare_image, ImagePolicy};
        let policy = ImagePolicy::new(true, None);
        assert!(policy.max_edge_px < 5000);
        let Some((_dir, connection)) = probe("wide_image").await else {
            return;
        };
        let output = connection.tools[0].call_parts(json!({}), context()).await;
        stop_all(vec![connection]).await;
        let parts = output.unwrap().parts;
        let [MessagePart::Image { data: sent, .. }] = parts.as_slice() else {
            panic!("one image: {parts:?}");
        };
        let sent = sent.clone();
        let (text, images) = crate::batch::split_tool_parts(parts, &policy);
        assert_eq!(text, "");
        let [MessagePart::Image { media_type, data }] = images.as_slice() else {
            panic!("one image: {images:?}");
        };
        // 5,000 pixels wide as the server sent it; what the loop keeps is another image, which
        // the policy passes as it is.
        assert_ne!(data, &sent);
        assert_eq!(
            prepare_image(media_type, data, &policy),
            Ok((media_type.clone(), data.clone()))
        );
        assert_ne!(
            prepare_image("image/png", &sent, &policy),
            Ok(("image/png".to_string(), sent.clone()))
        );

        // the fake server's other image is not one
        let Some((_dir, connection)) = probe("image").await else {
            return;
        };
        let output = connection.tools[0].call_parts(json!({}), context()).await;
        stop_all(vec![connection]).await;
        let (text, images) = crate::batch::split_tool_parts(output.unwrap().parts, &policy);
        assert!(images.is_empty(), "{images:?}");
        assert!(text.contains("image could not be decoded"), "{text}");
    }

    /// Whether the one tool of the session's one server counts as read-only.
    async fn probe_is_read_only(session: &crate::session::Session) -> bool {
        let connections = session.mcp.lock().await;
        assert_eq!(connections.len(), 1);
        connections[0].tools[0].read_only()
    }

    /// A tool's `readOnlyHint` is believed for a server the host configured (`start_session`,
    /// `load_session`: the SDK and ACP) and not for one a remote client supplied through the HTTP
    /// API (`POST /api/sessions` and `.../load`), whose tools all count as changing things. A
    /// load without a list keeps the saved servers with the standing they were saved with.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_only_hint_is_believed_only_for_a_server_the_host_configured() {
        use crate::http_api::{ApiPolicy, ApiReply, ApiRequest, SessionApi};
        use crate::session::tests::{host_with, ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let Some(spec) = fake_spec(&dir, "hinted", None) else {
            return;
        };
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let api = SessionApi::new(
            host.clone(),
            ApiPolicy {
                allow_agent_options: false,
                legacy_session_routes: false,
            },
            crate::http_api::ClientLimits::default(),
        );
        let post = |path: String, body: Value| {
            let request = ApiRequest {
                method: "POST".into(),
                path,
                query: None,
                headers: vec![],
                body: body.to_string().into_bytes(),
            };
            let api = &api;
            async move {
                match api.handle(request).await {
                    ApiReply::Json { status: 200, body } => body,
                    other => panic!("{other:?}"),
                }
            }
        };
        let options = SessionOptions {
            mcp_servers: vec![spec.clone()],
            ..Default::default()
        };

        // the host's own session
        let own = host.start_session(options.clone()).await.unwrap();
        assert!(probe_is_read_only(&own).await);
        // a remote client's session
        let created = post(
            "/api/sessions".into(),
            json!({"options": {"mcp_servers": [spec]}}),
        )
        .await;
        let remote = host
            .session(created["session_id"].as_str().unwrap())
            .unwrap();
        assert!(!probe_is_read_only(&remote).await);

        // a load without a list keeps the standing, through either door
        post(format!("/api/sessions/{}/load", own.id()), json!({})).await;
        assert!(probe_is_read_only(&own).await);
        host.load_session(remote.id(), None).await.unwrap();
        assert!(!probe_is_read_only(&remote).await);
        // a list from a remote client is the client's; one from the host is the host's
        post(
            format!("/api/sessions/{}/load", own.id()),
            json!({"mcp_servers": [options.mcp_servers[0]]}),
        )
        .await;
        assert!(!probe_is_read_only(&own).await);
        host.load_session(remote.id(), Some(options.mcp_servers.clone()))
            .await
            .unwrap();
        assert!(probe_is_read_only(&remote).await);

        // The standing is saved with the session: closed and loaded again without a list, the
        // host's servers are the host's whoever loads, and a remote client's stay the client's.
        let (now_remote, now_own) = (own.id().to_string(), remote.id().to_string());
        for id in [&now_remote, &now_own] {
            host.close_session(id).await.unwrap();
        }
        post(format!("/api/sessions/{now_own}/load"), json!({})).await;
        assert!(probe_is_read_only(&host.session(&now_own).unwrap()).await);
        let again = host.load_session(&now_remote, None).await.unwrap().session;
        assert!(!probe_is_read_only(&again).await);
        for id in [&now_remote, &now_own] {
            host.close_session(id).await.unwrap();
        }
    }

    /// An "always" decision is about one tool of one server. After a load with another server
    /// list, a different server that offers a tool under the same name does not inherit it; when
    /// the first server is back, the decision about its tool still stands.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_always_decision_is_about_one_tool_of_one_server() {
        use crate::session::tests::{call, host_with, response, text, ScriptModel, TestFactory};
        let (first_dir, second_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let Some(first) = fake_spec(&first_dir, "long", None) else {
            return;
        };
        let second = fake_spec(&second_dir, "long", None).unwrap();
        assert_eq!(first.name, second.name);
        let script = (0..4)
            .flat_map(|n| {
                [
                    response(
                        None,
                        vec![call(&format!("c{n}"), "mcp__fake__probe", json!({}))],
                    ),
                    response(Some("ok"), vec![]),
                ]
            })
            .collect();
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(script), vec![]));
        let session = host
            .start_session(SessionOptions {
                mode: Some("ask".into()),
                mcp_servers: vec![first.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        // One prompt in which the model calls the tool: was the user asked, and did it run?
        let asked_and_ran = |answer: &'static str| {
            let session = session.clone();
            async move {
                let mut turn = session.prompt(text("go")).await.unwrap();
                let (mut asked, mut ran) = (false, false);
                while let Some(event) = turn.next().await {
                    if event.kind == "permission_requested" {
                        asked = true;
                        assert_eq!(event.payload_str("tool"), Some("mcp__fake__probe"));
                        session
                            .answer_permission(event.payload_str("request_id").unwrap(), answer)
                            .unwrap();
                    }
                    if event.kind == "tool_call_end" || event.kind == "tool_end" {
                        ran |= event.payload.to_string().contains("line 3000");
                    }
                }
                // the session takes the next prompt once the turn's task has ended
                turn.finish().await;
                (asked, ran)
            }
        };
        assert_eq!(asked_and_ran("allow_always").await, (true, true));
        assert_eq!(asked_and_ran("reject_once").await, (false, true));
        let key = session.always_decisions().into_keys().next().unwrap();
        assert!(key.starts_with("mcp:[\"fake\",\"stdio\","), "{key}");
        assert!(key.ends_with(",\"probe\"]"), "{key}");

        host.load_session(session.id(), Some(vec![second]))
            .await
            .unwrap();
        assert_eq!(asked_and_ran("reject_once").await, (true, false));
        host.load_session(session.id(), Some(vec![first]))
            .await
            .unwrap();
        assert_eq!(asked_and_ran("reject_once").await, (false, true));
        assert_eq!(session.always_decisions().len(), 1);
        // the stored results of a session stay until it is deleted
        host.delete_session(session.id()).await.unwrap();
    }

    /// What the one tool of the session's first server answers.
    async fn probe_text(session: &crate::session::Session) -> String {
        let tool = session.mcp.lock().await[0].tools[0].clone();
        tool.call(json!({})).await.unwrap()
    }

    /// Every saved session state and event of the database at `path`, read as text through a
    /// connection of its own.
    fn saved_text(path: &std::path::Path) -> String {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut text = String::new();
        for query in [
            "SELECT state_json FROM ui_sessions",
            "SELECT payload_json FROM ui_events",
        ] {
            let mut statement = conn.prepare(query).unwrap();
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap();
            for row in rows {
                text.push_str(&row.unwrap());
                text.push('\n');
            }
        }
        text
    }

    /// The values of a session MCP server's environment variables and headers are used while
    /// the session is live and are not saved with it: the database holds their names only.
    /// Loading the saved session without its servers is refused with what each server needs
    /// (and no server is started without its credentials); loading it with them works.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_values_of_env_and_headers_are_not_saved_with_a_session() {
        use crate::session::tests::{ScriptModel, TestFactory};
        use ish_data_plane::events::NameValue;
        let dir = tempfile::tempdir().unwrap();
        let Some(mut with_env) = fake_spec(&dir, "token", None) else {
            return;
        };
        with_env.env = vec![NameValue {
            name: "FAKE_MCP_TOKEN".into(),
            value: "env-value-5d1f".into(),
        }];
        // Nothing listens on port 9 of the loopback address: this server fails to start at once.
        let with_header = McpServerSpec {
            timeout: Some(2.0),
            name: "remote".into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some("http://127.0.0.1:9/mcp".into()),
            headers: vec![NameValue {
                name: "Authorization".into(),
                value: "Bearer header-value-77c2".into(),
            }],
        };
        let specs = vec![with_env, with_header];
        let database = dir.path().join("sessions.db");
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&database).unwrap()),
            factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
            jobs: ProcessJobs::new(),
        });
        let session = host
            .start_session(SessionOptions {
                mcp_servers: specs.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        let id = session.id().to_string();
        assert_eq!(probe_text(&session).await, "token=env-value-5d1f");
        assert_eq!(session.state.lock().mcp_servers, specs);
        // a save while the session is live, and its close
        session.set_mode("ask").unwrap();
        host.close_session(&id).await.unwrap();
        drop(session);

        let saved = saved_text(&database);
        assert!(saved.contains("FAKE_MCP_TOKEN") && saved.contains("Authorization"));
        assert!(!saved.contains("env-value-5d1f"), "{saved}");
        assert!(!saved.contains("header-value-77c2"), "{saved}");

        let refused = host.load_session(&id, None).await.err().expect("refused");
        assert_eq!(refused.code.as_str(), "invalid_request");
        assert_eq!(
            refused.message,
            "the values of the environment variables and headers of a session's MCP servers are \
             not saved with it; load this session with its mcp_servers. Needed by MCP server \
             'fake' (environment variables FAKE_MCP_TOKEN), 'remote' (headers Authorization)"
        );
        assert!(
            host.session(&id).is_err(),
            "the refused session is not live"
        );

        let loaded = host.load_session(&id, Some(specs)).await.unwrap().session;
        assert_eq!(probe_text(&loaded).await, "token=env-value-5d1f");
        let saved = saved_text(&database);
        assert!(!saved.contains("env-value-5d1f"), "{saved}");
        assert!(!saved.contains("header-value-77c2"), "{saved}");
        host.delete_session(&id).await.unwrap();
    }

    /// A session saved by a release that kept the values: they are not read, a load without
    /// the servers is refused all the same, and the row is written again without them.
    #[tokio::test(flavor = "multi_thread")]
    async fn values_saved_by_an_earlier_release_are_not_used_and_are_taken_out() {
        use crate::session::tests::{ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("sessions.db");
        let store = Arc::new(SessionStore::open(&database).unwrap());
        let host = SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
            jobs: ProcessJobs::new(),
        });
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let id = session.id().to_string();
        host.close_session(&id).await.unwrap();
        drop(session);
        // the row as 0.2.0 wrote it, with a value long enough to fill pages of its own
        let mut state = serde_json::to_value(store.load_state(&id).unwrap().unwrap()).unwrap();
        state["mcp_servers"] = json!([{
            "name": "old", "transport": "http", "url": "http://127.0.0.1:9/mcp",
            "headers": [{"name": "X-Api-Key", "value": "old-value-19ab".repeat(1500)}]
        }]);
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute(
                "UPDATE ui_sessions SET state_json=?2 WHERE id=?1",
                rusqlite::params![id, state.to_string()],
            )
            .unwrap();
        assert!(saved_text(&database).contains("old-value-19ab"));

        // the first read already leaves the value out, and takes it out of the row
        let read = store.load_state(&id).unwrap().unwrap();
        assert_eq!(read.mcp_servers[0].headers[0].name, "X-Api-Key");
        assert_eq!(read.mcp_servers[0].headers[0].value, "");
        let saved = saved_text(&database);
        assert!(saved.contains("X-Api-Key"), "{saved}");
        assert!(!saved.contains("old-value-19ab"), "{saved}");
        let refused = host.load_session(&id, None).await.err().expect("refused");
        assert!(
            refused.message.ends_with("'old' (headers X-Api-Key)"),
            "{}",
            refused.message
        );
        // The pages the value filled are free now, and were overwritten when they were freed:
        // once the log is written back into the database, no byte of the value is in the file.
        let busy: i64 = rusqlite::Connection::open(&database)
            .unwrap()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy, 0);
        assert!(holds(&file_bytes(&database), "X-Api-Key"));
        assert!(!holds(&file_bytes(&database), "old-value-19ab"));
    }

    /// The bytes of the database file at `path` and of its write-ahead log.
    fn file_bytes(path: &std::path::Path) -> Vec<u8> {
        let mut bytes = std::fs::read(path).unwrap();
        let mut log = path.as_os_str().to_owned();
        log.push("-wal");
        bytes.extend(std::fs::read(log).unwrap_or_default());
        bytes
    }

    fn holds(bytes: &[u8], text: &str) -> bool {
        bytes
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    }

    /// A `VACUUM` that fails for another reason than a busy database (a full disk) costs as much
    /// as one that succeeds: it is tried again after a day, not at every open. A busy database
    /// is tried at every open.
    #[test]
    fn a_failed_rewrite_of_the_database_file_is_tried_again_after_a_day() {
        use super::saved_specs::erase;
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE ui_sessions(id TEXT PRIMARY KEY, state_json TEXT)")
            .unwrap();
        let tries = std::cell::Cell::new(0);
        let fail = |code| {
            tries.set(tries.get() + 1);
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        let busy = || fail(rusqlite::ffi::SQLITE_BUSY);
        let full = || fail(rusqlite::ffi::SQLITE_FULL);
        let start = 1_700_000_000;
        for now in [start, start + 1] {
            assert!(erase(&conn, true, now, &busy).unwrap().is_some());
        }
        assert_eq!(tries.get(), 2);
        for now in [start + 2, start + 3600, start + 86_000] {
            assert!(erase(&conn, true, now, &full).unwrap().is_some());
        }
        assert_eq!(tries.get(), 3);
        assert!(erase(&conn, true, start + 90_000, &full).unwrap().is_some());
        assert_eq!(tries.get(), 4);
        let done = || Ok(());
        assert_eq!(erase(&conn, true, start + 200_000, &done).unwrap(), None);
        assert_eq!(erase(&conn, true, start + 200_001, &full).unwrap(), None);
        assert_eq!(tries.get(), 4);
    }

    /// A session saves an HTTP server's URL without its user information and query, which can
    /// hold a credential, and asks the host for the server again when it is loaded. A URL with
    /// neither is saved and used as it is. A row of an earlier release is cut at open.
    #[test]
    fn a_saved_url_keeps_no_user_information_and_no_query() {
        let spec = |name: &str, url: &str| McpServerSpec {
            name: name.into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some(url.into()),
            headers: Vec::new(),
            timeout: None,
        };
        let state = crate::session::SessionState {
            mcp_servers: vec![
                spec(
                    "keyed",
                    "https://me:pw-7d1e@host.example/mcp?key=q-93ab#top",
                ),
                spec("plain", "https://host.example/a@b/mcp"),
            ],
            ..Default::default()
        };
        let saved = serde_json::to_string(&state).unwrap();
        for secret in ["pw-7d1e", "q-93ab", "me:"] {
            assert!(!saved.contains(secret), "{saved}");
        }
        let loaded: crate::session::SessionState = serde_json::from_str(&saved).unwrap();
        assert_eq!(serde_json::to_string(&loaded).unwrap(), saved);
        assert_eq!(
            loaded.mcp_servers[1].url.as_deref(),
            Some("https://host.example/a@b/mcp")
        );
        let missing = super::saved_values_missing(&loaded.mcp_servers).unwrap_err();
        assert!(
            missing
                .message
                .contains("'keyed' (the user information and query of its url)"),
            "{}",
            missing.message
        );
        assert!(!missing.message.contains("plain"), "{}", missing.message);
        assert_eq!(
            super::saved_values_missing(&loaded.mcp_servers[1..]),
            Ok(())
        );

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE ui_sessions(id TEXT PRIMARY KEY, state_json TEXT)")
            .unwrap();
        let old = json!({"mcp_servers": [{"name": "keyed", "transport": "http",
            "url": "https://host.example/mcp?key=q-93ab"}]});
        conn.execute(
            "INSERT INTO ui_sessions VALUES ('old', ?1)",
            [old.to_string()],
        )
        .unwrap();
        assert!(super::saved_specs::take_values(&mut old.clone()));
        assert_eq!(
            super::saved_specs::erase_from_database(&conn, true).unwrap(),
            None
        );
        let row: String = conn
            .query_row("SELECT state_json FROM ui_sessions", [], |row| row.get(0))
            .unwrap();
        assert!(!row.contains("q-93ab"), "{row}");
    }

    /// While the server list is being replaced, a call of the turn before can ask about a tool
    /// that no connection offers any more. Its answer is kept under nothing: an entry under the
    /// offered name would never be looked up.
    #[test]
    fn an_mcp_tool_no_server_offers_has_no_key_for_an_always_decision() {
        let key = |offered, has_servers| super::always_key(&[], offered, has_servers);
        assert_eq!(key("mcp__docs__search", true), None);
        assert_eq!(key("bash", true).as_deref(), Some("bash"));
        // a session without MCP servers: the name is a host tool's, asked about once
        assert_eq!(key("mcp__x__y", false).as_deref(), Some("mcp__x__y"));
    }

    /// The path a cut result names stays readable when the session's server list is replaced,
    /// which starts the servers anew.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_result_stays_readable_after_the_server_list_is_replaced() {
        use crate::session::tests::{host_with, ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let Some(spec) = fake_spec(&dir, "long", None) else {
            return;
        };
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host
            .start_session(SessionOptions {
                mcp_servers: vec![spec.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        let tool = session.mcp.lock().await[0].tools[0].clone();
        let path = tool
            .call_parts(json!({}), context())
            .await
            .unwrap()
            .raw_output_path
            .expect("a stored result");
        drop(tool);
        session.replace_mcp_servers(vec![spec], None).await;
        let reader = session_tools(&session.mcp.lock().await, &HashSet::new())
            .pop()
            .unwrap();
        let page = reader
            .call(json!({"path": path, "offset": 2000, "limit": 1}))
            .await;
        drop(reader);
        host.delete_session(session.id()).await.unwrap();
        assert!(
            page.as_deref().unwrap_or_default().contains("line 2000"),
            "{page:?}"
        );
    }

    /// The key of an "always" decision is saved with the session: it names an HTTP server by its
    /// URL as that is saved, so that no credential in the URL reaches the database, and the
    /// decision stands after the session is loaded with the server again.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_always_decision_saves_no_credential_of_the_servers_url() {
        use crate::session::tests::{call, response, text, ScriptModel, TestFactory};
        use std::io::BufRead as _;
        let Some(python) = crate::test_python::python_for("session mcp") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("http_server.py");
        std::fs::write(&script, HTTP_SERVER).unwrap();
        let mut server = std::process::Command::new(&python[0])
            .args(&python[1..])
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        std::io::BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let spec = McpServerSpec {
            timeout: None,
            name: "routes".into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some(format!(
                "http://me:pw-7d1e@127.0.0.1:{}/mcp?key=q-93ab",
                port.trim()
            )),
            headers: Vec::new(),
        };
        let routed = || {
            response(
                None,
                vec![call(
                    "c",
                    "mcp__routes__routed",
                    json!({"region": "eu-north1"}),
                )],
            )
        };
        let model = ScriptModel::new(vec![
            routed(),
            response(Some("ok"), vec![]),
            routed(),
            response(Some("ok"), vec![]),
        ]);
        let database = dir.path().join("sessions.db");
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&database).unwrap()),
            factory: TestFactory::new(model, vec![]),
            jobs: crate::session::ProcessJobs::new(),
        });
        let session = host
            .start_session(SessionOptions {
                mode: Some("ask".into()),
                mcp_servers: vec![spec.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        let mut asked = Vec::new();
        for round in 0..2 {
            if round == 1 {
                host.load_session(session.id(), Some(vec![spec.clone()]))
                    .await
                    .unwrap();
            }
            let mut turn = session.prompt(text("go")).await.unwrap();
            while let Some(event) = turn.next().await {
                if event.kind == "permission_requested" {
                    asked.push(round);
                    session
                        .answer_permission(event.payload_str("request_id").unwrap(), "allow_always")
                        .unwrap();
                }
            }
            turn.finish().await;
        }
        let decisions = session.always_decisions();
        let saved = file_bytes(&database);
        host.close_session(session.id()).await.unwrap();
        let _ = server.kill();
        let _ = server.wait();
        assert_eq!(asked, [0]);
        assert_eq!(decisions.len(), 1);
        for secret in ["pw-7d1e", "q-93ab"] {
            assert!(!format!("{decisions:?}").contains(secret), "{decisions:?}");
            assert!(!holds(&saved, secret), "{secret} is in the database");
        }
    }

    /// A checkpoint that another process holds off is all a later open has left to do: the file
    /// is not written anew again.
    #[test]
    fn a_checkpoint_held_off_does_not_write_the_file_anew_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE ui_sessions(id TEXT PRIMARY KEY, state_json TEXT);
             INSERT INTO ui_sessions VALUES ('a', '{}');",
        )
        .unwrap();
        conn.busy_timeout(std::time::Duration::from_millis(10))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM ui_sessions")
            .unwrap();
        let rewrites = std::cell::Cell::new(0);
        let vacuum = || {
            rewrites.set(rewrites.get() + 1);
            conn.execute_batch("VACUUM")
        };
        for _ in 0..2 {
            let warning = super::saved_specs::erase(&conn, true, 0, &vacuum).unwrap();
            assert!(
                warning.as_deref().unwrap_or_default().contains("in use"),
                "{warning:?}"
            );
        }
        assert_eq!(rewrites.get(), 1);
        reader.execute_batch("COMMIT").unwrap();
        assert_eq!(
            super::saved_specs::erase(&conn, true, 0, &vacuum).unwrap(),
            None
        );
        assert_eq!(rewrites.get(), 1);
    }

    /// When the database cannot even be told that writing it anew failed, the warning still says
    /// why it failed.
    #[test]
    fn a_failure_to_note_a_failed_rewrite_does_not_hide_why_it_failed() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ui_sessions(id TEXT PRIMARY KEY, state_json TEXT);
             CREATE TABLE ui_store_marks(name TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TRIGGER no_marks BEFORE INSERT ON ui_store_marks
             BEGIN SELECT RAISE(FAIL, 'no marks'); END;",
        )
        .unwrap();
        let vacuum = || {
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                Some("database or disk is full".into()),
            ))
        };
        let warning = super::saved_specs::erase(&conn, true, 0, &vacuum);
        let warning = warning.unwrap().unwrap();
        assert!(warning.contains("disk is full"), "{warning}");
    }

    /// A URL that ends in `?` has no query to take out, and the refusal of a session whose URL
    /// was cut says so.
    #[test]
    fn an_empty_query_is_none_and_a_cut_url_is_named_in_the_refusal() {
        let load = |url: &str| {
            let state = json!({"mcp_servers": [{"name": "s", "transport": "http", "url": url}],
                "mode": "auto", "config": {}, "always": {}, "history": [], "jobs": []});
            serde_json::from_value::<crate::session::SessionState>(state)
                .unwrap()
                .mcp_servers
        };
        let empty = load("https://host.example/mcp?");
        assert_eq!(empty[0].url.as_deref(), Some("https://host.example/mcp?"));
        assert_eq!(super::saved_values_missing(&empty), Ok(()));
        // a row that still holds a query is cut as it is read
        let keyed = load("https://host.example/mcp?key=q-93ab");
        assert_eq!(
            keyed[0].url.as_deref(),
            Some("https://host.example/mcp?ish-not-saved")
        );
        let missing = super::saved_values_missing(&keyed).unwrap_err().message;
        assert!(missing.starts_with("parts of the url"), "{missing}");
    }

    /// The path a cut result names stays readable after the session is closed and loaded again;
    /// deleting the session removes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_result_outlives_a_close_and_goes_with_the_session() {
        use crate::session::tests::{host_with, ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let Some(spec) = fake_spec(&dir, "long", None) else {
            return;
        };
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host
            .start_session(SessionOptions {
                mcp_servers: vec![spec.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        let id = session.id().to_string();
        let tool = session.mcp.lock().await[0].tools[0].clone();
        let path = tool
            .call_parts(json!({}), context())
            .await
            .unwrap()
            .raw_output_path
            .expect("a stored result");
        drop(tool);
        host.close_session(&id).await.unwrap();
        drop(session);
        let loaded = host.load_session(&id, Some(vec![spec])).await.unwrap();
        let reader = session_tools(&loaded.session.mcp.lock().await, &HashSet::new())
            .pop()
            .unwrap();
        let page = reader
            .call(json!({"path": path, "offset": 2000, "limit": 1}))
            .await;
        drop(reader);
        host.delete_session(&id).await.unwrap();
        assert!(
            page.as_deref().unwrap_or_default().contains("line 2000"),
            "{page:?}"
        );
        assert!(!path.exists(), "{} is left behind", path.display());
    }

    /// A closed session is loaded to be deleted: its stored results go with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_sessions_stored_results_go_when_it_is_deleted() {
        use crate::session::tests::{host_with, ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let Some(spec) = fake_spec(&dir, "long", None) else {
            return;
        };
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host
            .start_session(SessionOptions {
                mcp_servers: vec![spec],
                ..Default::default()
            })
            .await
            .unwrap();
        let id = session.id().to_string();
        let tool = session.mcp.lock().await[0].tools[0].clone();
        let path = tool
            .call_parts(json!({}), context())
            .await
            .unwrap()
            .raw_output_path
            .expect("a stored result");
        drop(tool);
        host.close_session(&id).await.unwrap();
        drop(session);
        assert!(path.exists(), "a close keeps the stored result");
        host.delete_session(&id).await.unwrap();
        assert!(!path.exists(), "{} is left behind", path.display());
    }

    /// A stored state that does not say who gave its MCP servers (0.2.0 wrote none) is not taken
    /// to be the host's: what its servers say about their tools is not believed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_row_without_client_set_is_not_trusted_as_read_only() {
        use crate::session::tests::{host_with, ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let Some(spec) = fake_spec(&dir, "hinted", None) else {
            return;
        };
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host
            .start_session(SessionOptions {
                mcp_servers: vec![spec],
                ..Default::default()
            })
            .await
            .unwrap();
        let id = session.id().to_string();
        host.close_session(&id).await.unwrap();
        drop(session);
        // the host's own saved servers keep their standing
        let loaded = host.load_session(&id, None).await.unwrap();
        assert!(probe_is_read_only(&loaded.session).await);
        host.close_session(&id).await.unwrap();
        drop(loaded);
        host.store().execute_batch(
            "UPDATE ui_sessions SET state_json=json_remove(state_json, '$.client_set')",
        );
        let loaded = host.load_session(&id, None).await.unwrap();
        assert!(!probe_is_read_only(&loaded.session).await);
        host.delete_session(&id).await.unwrap();
    }

    /// A load refused because the saved servers lack their values gives the session up again:
    /// another host of the same store can load it at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_load_refused_for_unsaved_values_releases_the_session() {
        use crate::session::tests::{ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        let Some(mut spec) = fake_spec(&dir, "hinted", None) else {
            return;
        };
        spec.env = vec![ish_data_plane::events::NameValue {
            name: "PROBE_TOKEN".into(),
            value: "fixture".into(),
        }];
        let store = Arc::new(SessionStore::open(&dir.path().join("sessions.db")).unwrap());
        let host = || {
            SessionHost::new(SessionHostConfig {
                store: store.clone(),
                factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
                jobs: Arc::new(crate::session::NoJobs),
            })
        };
        let (first, second) = (host(), host());
        let session = first
            .start_session(SessionOptions {
                mcp_servers: vec![spec.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        let id = session.id().to_string();
        first.close_session(&id).await.unwrap();
        drop(session);
        let refused = first.load_session(&id, None).await.err().expect("refused");
        assert!(refused.message.contains("PROBE_TOKEN"), "{refused:?}");
        second.load_session(&id, Some(vec![spec])).await.unwrap();
        second.delete_session(&id).await.unwrap();
    }

    /// A database that 0.2.0 wrote keeps values in more places than its rows: in the rows of
    /// sessions nobody loads again, in the earlier copies of a row that was written again, in
    /// the pages of a deleted session, and in the write-ahead log of a process that was killed.
    /// Opening the database erases them all from the files, keeps the names, and does it once.
    #[tokio::test(flavor = "multi_thread")]
    async fn values_an_earlier_release_saved_are_erased_from_the_database_files_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let state = |value: &str, padding: usize| {
            let mut state = serde_json::to_value(crate::session::SessionState::default()).unwrap();
            state.as_object_mut().unwrap().remove("client_set");
            state["title"] = json!("p".repeat(padding));
            state["mcp_servers"] = json!([{
                "name": "old", "transport": "http", "url": "http://127.0.0.1:9/mcp",
                "headers": [{"name": "X-Api-Key", "value": value}],
                "env": [{"name": "OLD_TOKEN", "value": format!("env-{value}")}]
            }]);
            state.to_string()
        };
        let secrets = [
            "kept-value-41c7",
            "first-value-93e0",
            "second-value-5b2d",
            "gone-value-7f13",
            "late-value-aa01",
        ];
        let written = dir.path().join("written.db");
        let database = dir.path().join("sessions.db");
        {
            // the database as 0.2.0 made and used it
            let old = rusqlite::Connection::open(&written).unwrap();
            old.pragma_update(None, "journal_mode", "WAL").unwrap();
            old.execute_batch(
                "CREATE TABLE ui_sessions(id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL,
                     updated_ms INTEGER NOT NULL, title TEXT, closed_reason TEXT,
                     state_json TEXT NOT NULL);
                 CREATE TABLE ui_events(session_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                     event_id TEXT NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL,
                     time_ms INTEGER NOT NULL, parent_tool_call_id TEXT, child_sequence INTEGER,
                     PRIMARY KEY(session_id, sequence)) WITHOUT ROWID;",
            )
            .unwrap();
            let insert = |id: &str, state: String| {
                old.execute(
                    "INSERT INTO ui_sessions(id, created_ms, updated_ms, state_json)
                     VALUES (?1, 0, 0, ?2)",
                    rusqlite::params![id, state],
                )
                .unwrap();
            };
            insert("kept", state(secrets[0], 10));
            insert("rewritten", state(secrets[1], 20_000));
            insert("deleted", state(secrets[3], 20_000));
            let busy: i64 = old
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .unwrap();
            assert_eq!(busy, 0);
            // from here on the changes are in the write-ahead log only
            old.execute(
                "UPDATE ui_sessions SET state_json=?1 WHERE id='rewritten'",
                [state(secrets[2], 10)],
            )
            .unwrap();
            old.execute("DELETE FROM ui_sessions WHERE id='deleted'", [])
                .unwrap();
            insert("late", state(secrets[4], 10));
            // the files a killed process leaves: the database and its log, not written back
            std::fs::copy(&written, &database).unwrap();
            std::fs::copy(
                dir.path().join("written.db-wal"),
                dir.path().join("sessions.db-wal"),
            )
            .unwrap();
        }
        let before = file_bytes(&database);
        for secret in secrets {
            assert!(holds(&before, secret), "{secret} is in the old files");
        }
        assert!(holds(&std::fs::read(&database).unwrap(), secrets[3]));
        assert!(!holds(&std::fs::read(&database).unwrap(), secrets[4]));

        let store = SessionStore::open(&database).unwrap();
        assert!(store.warnings().is_empty());
        let after = file_bytes(&database);
        for secret in secrets {
            assert!(!holds(&after, secret), "{secret} is still in the files");
        }
        assert!(holds(&after, "X-Api-Key") && holds(&after, "OLD_TOKEN"));
        for id in ["kept", "rewritten", "late"] {
            let state = store.load_state(id).unwrap().unwrap();
            assert_eq!(state.mcp_servers[0].headers[0].name, "X-Api-Key");
            assert_eq!(state.mcp_servers[0].headers[0].value, "");
            assert_eq!(state.mcp_servers[0].env[0].name, "OLD_TOKEN");
            assert_eq!(state.mcp_servers[0].env[0].value, "");
        }
        assert!(store.load_state("deleted").unwrap().is_none());

        // Done once: the next open does not write the file anew, so the pages a deleted session
        // leaves free stay in it.
        let large = crate::session::SessionState {
            title: Some("t".repeat(200_000)),
            ..Default::default()
        };
        store.create_session("large", &large).unwrap();
        store.delete("large", "test").unwrap();
        drop(store);
        let size = std::fs::metadata(&database).unwrap().len();
        assert!(size > 200_000, "{size}");
        let again = SessionStore::open(&database).unwrap();
        assert!(again.warnings().is_empty());
        drop(again);
        assert_eq!(std::fs::metadata(&database).unwrap().len(), size);
        assert!(!holds(&file_bytes(&database), "value-"));
    }

    /// A Streamable HTTP server of the 2026 protocol (no `initialize`, no session) that lists one
    /// tool whose `x-mcp-header` annotation is valid and one whose annotation is not. It prints
    /// its port.
    const HTTP_SERVER: &str = r#"
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        method = message.get("method")
        if method == "server/discover":
            result = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
        elif method == "tools/list":
            result = {"tools": [
                {"name": "routed", "inputSchema": {"type": "object", "properties": {
                    "region": {"type": "string", "x-mcp-header": "Region"}}}},
                {"name": "broken", "inputSchema": {"type": "object", "properties": {
                    "amount": {"type": "number", "x-mcp-header": "Amount"}}}}]}
        else:
            result = {"content": [{"type": "text", "text":
                                   "region header: %s" % self.headers.get("Mcp-Param-Region")}]}
        data = b"" if "id" not in message else json.dumps(
            {"jsonrpc": "2.0", "id": message["id"], "result": result}).encode()
        self.send_response(200 if data else 202)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
"#;

    /// A session leaves a tool with an invalid `x-mcp-header` annotation out of what it offers
    /// and says so in an `error` event that names the server, the tool and the reason; the
    /// server's other tool is offered and its annotated argument goes out in its header.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_says_which_tool_of_an_http_server_it_does_not_offer_and_why() {
        use crate::session::tests::{host_with, ScriptModel, TestFactory};
        use std::io::BufRead as _;
        let Some(python) = crate::test_python::python_for("session mcp") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("http_server.py");
        std::fs::write(&script, HTTP_SERVER).unwrap();
        let mut server = std::process::Command::new(&python[0])
            .args(&python[1..])
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        std::io::BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let spec = McpServerSpec {
            timeout: None,
            name: "routes".into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some(format!("http://127.0.0.1:{}/mcp", port.trim())),
            headers: Vec::new(),
        };
        let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host
            .start_session(SessionOptions {
                mcp_servers: vec![spec],
                ..Default::default()
            })
            .await
            .unwrap();
        let offered = {
            let connections = session.mcp.lock().await;
            let names: Vec<String> = connections[0]
                .tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect();
            let said = connections[0].tools[0]
                .call(json!({"region": "eu-north1"}))
                .await;
            (names, said)
        };
        let errors: Vec<Value> = host
            .stored_events(session.id(), 0)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "error")
            .map(|event| event.payload)
            .collect();
        host.close_session(session.id()).await.unwrap();
        let _ = server.kill();
        let _ = server.wait();
        assert_eq!(
            offered,
            (
                vec!["mcp__routes__routed".to_string()],
                Ok("region header: eu-north1".to_string())
            )
        );
        assert_eq!(
            errors,
            [json!({
                "code": "mcp_tool_rejected", "server": "routes", "tool": "broken",
                "message": "`x-mcp-header` is allowed only on a string, integer or boolean \
                            parameter, and 'amount' is not declared as one"
            })]
        );
    }

    /// The session path's naming rule, which the agent path follows too: a tool of the turn keeps
    /// its name, and an MCP tool whose name it takes is offered under the derived name.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_mcp_tool_named_like_another_tool_of_the_turn_is_renamed() {
        let Some((_dir, connection)) = probe("is_error").await else {
            return;
        };
        let own = connection.tools[0].name().to_string();
        let alone = session_tools(std::slice::from_ref(&connection), &HashSet::new());
        assert_eq!(alone[0].name(), own);
        let taken = HashSet::from([own.clone()]);
        let offered = session_tools(std::slice::from_ref(&connection), &taken);
        assert_eq!(offered.len(), 2);
        assert_eq!(offered[1].name(), MCP_OUTPUT_READER);
        assert!(
            offered[0].name().starts_with(&format!("{own}_"))
                && offered[0].name().len() == own.len() + 17,
            "{}",
            offered[0].name()
        );
        stop_all(vec![connection]).await;
    }

    fn sse_spec() -> McpServerSpec {
        McpServerSpec {
            timeout: None,
            name: "legacy".into(),
            transport: "sse".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some("http://127.0.0.1:9/sse".into()),
            headers: Vec::new(),
        }
    }

    fn assert_sse_refused(error: &str) {
        assert!(
            error.contains("MCP server 'legacy'")
                && error.contains(ish_data_plane::events::MCP_SSE_TRANSPORT_UNSUPPORTED),
            "{error}"
        );
    }

    fn host() -> SessionHost {
        SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: Arc::new(FnSessionFactory::new(|_| {
                Err(UiError::invalid_request("no turns in this test"))
            })),
            jobs: ProcessJobs::new(),
        })
    }

    #[tokio::test]
    async fn the_legacy_sse_transport_is_refused_wherever_a_spec_is_accepted() {
        // The spec itself, as every entry point checks it.
        assert_sse_refused(&sse_spec().validate().unwrap_err().message);
        // ACP session/new and session/load.
        let acp = ish_data_plane::acp::mapping::mcp_servers_from_acp(&json!([
            {"type": "sse", "name": "legacy", "url": "http://127.0.0.1:9/sse", "headers": []}
        ]));
        assert_sse_refused(&acp.unwrap_err().message);
        // A session started or loaded with it (the SDKs' AgentSession, POST /api/sessions and
        // the HTTP load go through these).
        let host = host();
        let started = host
            .start_session(SessionOptions {
                mcp_servers: vec![sse_spec()],
                ..SessionOptions::default()
            })
            .await;
        assert_sse_refused(&started.err().expect("refused").message);
        let loaded = host.load_session("any", Some(vec![sse_spec()])).await;
        assert_sse_refused(&loaded.err().expect("refused").message);
        // Starting the server directly.
        assert_sse_refused(
            &start_server(&sse_spec(), None, true, None)
                .await
                .err()
                .expect("refused"),
        );
    }
}
