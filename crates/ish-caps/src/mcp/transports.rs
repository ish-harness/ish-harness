use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use super::{
    client_catalog_continue_bounded, client_catalog_page, client_notification, client_request,
    client_result_for_id, client_route_response, client_tool_text, MCP_LEGACY_VERSION,
    MCP_MAX_CATALOG_PAGES, MCP_MODERN_VERSION,
};
use crate::os_sandbox::configure_child_environment;

type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

struct PendingRequestGuard {
    pending: PendingRequests,
    request_id: u64,
}

impl PendingRequestGuard {
    fn new(pending: PendingRequests, request_id: u64) -> Self {
        Self {
            pending,
            request_id,
        }
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.request_id);
    }
}

enum TransportBackend {
    Stdio {
        stdin: Arc<AsyncMutex<tokio::process::ChildStdin>>,
        pending: PendingRequests,
        child: Arc<AsyncMutex<tokio::process::Child>>,
    },
    Http {
        client: reqwest::Client,
        url: String,
        headers: Option<HashMap<String, String>>,
    },
}

pub struct NativeMcpClient {
    backend: TransportBackend,
    req_id: AtomicU64,
    protocol_version: AsyncMutex<String>,
    timeout: Duration,
    client_name: String,
    client_version: String,
    /// Most catalog pages one list request follows.
    max_catalog_pages: AtomicUsize,
}

impl NativeMcpClient {
    pub async fn start_stdio(
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeout_secs: f64,
    ) -> Result<Self, String> {
        Self::start_stdio_with_client_info(command, cwd, env, timeout_secs, None, None).await
    }

    pub async fn start_stdio_with_client_info(
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeout_secs: f64,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        if command.is_empty() {
            return Err("MCP stdio command cannot be empty".to_string());
        }

        let mut cmd = tokio::process::Command::new(&command[0]);
        cmd.args(&command[1..]);
        configure_child_environment(&mut cmd);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        if let Some(env) = env {
            cmd.envs(env);
        }
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        crate::os_sandbox::prepare_child_signal();
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn MCP process: {e}"))?;

        let stdin = child.stdin.take().ok_or("Failed to open child stdin")?;
        let stdout = child.stdout.take().ok_or("Failed to open child stdout")?;

        let pending: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = pending.clone();

        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Ok((id_val, result)) = client_route_response(&line) {
                    if let Some(id) = id_val.as_u64() {
                        if let Some(tx) = pending_reader
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&id)
                        {
                            let _ = tx.send(result);
                        }
                    }
                }
            }
            let mut lock = pending_reader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (_, tx) in lock.drain() {
                let _ = tx.send(Err("MCP process closed stdout".into()));
            }
        });

        let client = Self {
            backend: TransportBackend::Stdio {
                stdin: Arc::new(AsyncMutex::new(stdin)),
                pending,
                child: Arc::new(AsyncMutex::new(child)),
            },
            req_id: AtomicU64::new(1),
            protocol_version: AsyncMutex::new(MCP_MODERN_VERSION.to_string()),
            timeout: Duration::from_secs_f64(timeout_secs.max(0.001)),
            client_name: client_name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "ish".to_string()),
            client_version: client_version
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
            max_catalog_pages: AtomicUsize::new(MCP_MAX_CATALOG_PAGES),
        };

        client.initialize().await?;
        Ok(client)
    }

    pub async fn start_http(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeout_secs: f64,
    ) -> Result<Self, String> {
        Self::start_http_with_client_info(url, headers, timeout_secs, None, None).await
    }

    pub async fn start_http_with_client_info(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeout_secs: f64,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        let timeout = Duration::from_secs_f64(timeout_secs.max(0.001));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

        let mcp_client = Self {
            backend: TransportBackend::Http {
                client,
                url: url.trim_end_matches('/').to_string(),
                headers,
            },
            req_id: AtomicU64::new(1),
            protocol_version: AsyncMutex::new(MCP_MODERN_VERSION.to_string()),
            timeout,
            client_name: client_name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "ish".to_string()),
            client_version: client_version
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
            max_catalog_pages: AtomicUsize::new(MCP_MAX_CATALOG_PAGES),
        };

        mcp_client.initialize().await?;
        Ok(mcp_client)
    }

    pub async fn initialize(&self) -> Result<(), String> {
        let discovery = self.send_request("server/discover", &json!({})).await.ok();
        let supported_versions = discovery
            .as_ref()
            .and_then(|v| v.get("supportedVersions"))
            .and_then(Value::as_array);

        let has_modern = supported_versions.is_some_and(|versions| {
            versions
                .iter()
                .any(|v| v.as_str() == Some(MCP_MODERN_VERSION))
        });

        if has_modern {
            *self.protocol_version.lock().await = MCP_MODERN_VERSION.to_string();
            return Ok(());
        }

        *self.protocol_version.lock().await = MCP_LEGACY_VERSION.to_string();
        let init_result = self.send_request("initialize", &json!({})).await?;
        if let Some(negotiated) = init_result.get("protocolVersion").and_then(Value::as_str) {
            *self.protocol_version.lock().await = negotiated.to_string();
        }
        let _ = self
            .send_notification("notifications/initialized", &json!({}))
            .await;
        Ok(())
    }

    pub async fn send_request(&self, method: &str, params: &Value) -> Result<Value, String> {
        let req_id = self.req_id.fetch_add(1, Ordering::SeqCst);
        let proto = self.protocol_version.lock().await.clone();

        match &self.backend {
            TransportBackend::Stdio { stdin, pending, .. } => {
                let (tx, rx) = oneshot::channel();
                pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(req_id, tx);
                let _pending_guard = PendingRequestGuard::new(pending.clone(), req_id);

                let raw_val = client_request(
                    json!(req_id),
                    method,
                    params.clone(),
                    &proto,
                    &self.client_name,
                    &self.client_version,
                );
                let raw_str = serde_json::to_string(&raw_val)
                    .map_err(|e| format!("Failed to serialize MCP request: {e}"))?;
                let mut raw_bytes = raw_str.into_bytes();
                raw_bytes.push(b'\n');

                if let Err(e) = stdin.lock().await.write_all(&raw_bytes).await {
                    return Err(format!("Failed to write to stdin: {e}"));
                }

                match tokio::time::timeout(self.timeout, rx).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => Err("MCP request channel closed".into()),
                    Err(_) => Err(format!("MCP request timed out after {:?}", self.timeout)),
                }
            }
            TransportBackend::Http {
                client,
                url,
                headers,
            } => {
                let raw_val = client_request(
                    json!(req_id),
                    method,
                    params.clone(),
                    &proto,
                    &self.client_name,
                    &self.client_version,
                );
                let raw_str = serde_json::to_string(&raw_val)
                    .map_err(|e| format!("Failed to serialize MCP request: {e}"))?;
                let mut req = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .body(raw_str);

                if proto == MCP_MODERN_VERSION {
                    req = req
                        .header("MCP-Protocol-Version", MCP_MODERN_VERSION)
                        .header("Mcp-Method", method);
                    if let Some(name) = params
                        .get("name")
                        .or_else(|| params.get("uri"))
                        .and_then(Value::as_str)
                    {
                        req = req.header("Mcp-Name", name);
                    }
                }

                if let Some(headers) = headers {
                    for (k, v) in headers {
                        req = req.header(k, v);
                    }
                }

                let resp = req
                    .send()
                    .await
                    .map_err(|e| format!("HTTP request failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("HTTP request returned status {}", resp.status()));
                }
                let text = resp
                    .text()
                    .await
                    .map_err(|e| format!("Failed to read HTTP body: {e}"))?;
                let json_resp: Value = serde_json::from_str(&text)
                    .map_err(|e| format!("Invalid JSON response from HTTP server: {e}"))?;
                client_result_for_id(&json_resp, Some(&json!(req_id)))
            }
        }
    }

    pub async fn send_notification(&self, method: &str, params: &Value) -> Result<(), String> {
        let raw_val = client_notification(method, params.clone());
        let raw_str = serde_json::to_string(&raw_val)
            .map_err(|e| format!("Failed to serialize MCP notification: {e}"))?;
        match &self.backend {
            TransportBackend::Stdio { stdin, .. } => {
                let mut raw_bytes = raw_str.into_bytes();
                raw_bytes.push(b'\n');
                stdin
                    .lock()
                    .await
                    .write_all(&raw_bytes)
                    .await
                    .map_err(|e| format!("Failed to write notification to stdin: {e}"))?;
                Ok(())
            }
            TransportBackend::Http {
                client,
                url,
                headers,
            } => {
                let mut req = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .body(raw_str);
                if let Some(headers) = headers {
                    for (k, v) in headers {
                        req = req.header(k, v);
                    }
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| format!("HTTP notification failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!(
                        "HTTP notification returned status {}",
                        resp.status()
                    ));
                }
                Ok(())
            }
        }
    }

    async fn list_catalog(&self, kind: &str) -> Result<Vec<Value>, String> {
        let method = format!("{kind}/list");
        let mut cursor: Option<String> = None;
        let mut seen_cursors: Vec<String> = Vec::new();
        let mut items: Vec<Value> = Vec::new();
        let mut pages = 0;

        loop {
            let params = if let Some(ref c) = cursor {
                json!({"cursor": c})
            } else {
                json!({})
            };
            let result = self.send_request(&method, &params).await?;
            let (page_items, next_cursor) = client_catalog_page(&result, kind)?;
            items.extend(page_items);
            pages += 1;

            let should_continue = client_catalog_continue_bounded(
                next_cursor.as_deref(),
                &seen_cursors,
                pages,
                self.max_catalog_pages(),
            )?;
            if !should_continue {
                return Ok(items);
            }
            let next = next_cursor.ok_or("Catalog pagination expected cursor")?;
            seen_cursors.push(next.clone());
            cursor = Some(next);
        }
    }

    /// Follow at most `pages` catalog pages per list request (at least 1).
    pub fn set_max_catalog_pages(&self, pages: usize) {
        self.max_catalog_pages
            .store(pages.max(1), Ordering::Relaxed);
    }

    /// Most catalog pages one list request follows.
    pub fn max_catalog_pages(&self) -> usize {
        self.max_catalog_pages.load(Ordering::Relaxed)
    }

    pub async fn list_tools(&self) -> Result<Vec<Value>, String> {
        self.list_catalog("tools").await
    }

    pub async fn call_tool(&self, name: &str, arguments: &Value) -> Result<String, String> {
        let params = json!({"name": name, "arguments": arguments});
        let result = self.send_request("tools/call", &params).await?;
        Ok(client_tool_text(&result))
    }

    pub async fn list_resources(&self) -> Result<Vec<Value>, String> {
        self.list_catalog("resources").await
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value, String> {
        let params = json!({"uri": uri});
        self.send_request("resources/read", &params).await
    }

    pub async fn list_prompts(&self) -> Result<Vec<Value>, String> {
        self.list_catalog("prompts").await
    }

    pub async fn get_prompt(&self, name: &str, arguments: Option<&Value>) -> Result<Value, String> {
        let params = json!({
            "name": name,
            "arguments": arguments.unwrap_or(&json!({})),
        });
        self.send_request("prompts/get", &params).await
    }

    pub async fn close(&self) {
        if let TransportBackend::Stdio { child, .. } = &self.backend {
            let mut child = child.lock().await;
            let _ = child.kill().await;
        }
    }
}

#[cfg(test)]
mod pending_request_tests {
    use super::{PendingRequestGuard, PendingRequests};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;

    #[test]
    fn pending_request_is_removed_when_waiter_is_cancelled() {
        let pending: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = oneshot::channel();
        pending.lock().unwrap().insert(42, tx);

        {
            let _guard = PendingRequestGuard::new(pending.clone(), 42);
            assert_eq!(pending.lock().unwrap().len(), 1);
            // Dropping the request future drops this guard, including on cancellation.
        }

        assert!(pending.lock().unwrap().is_empty());
    }
}
