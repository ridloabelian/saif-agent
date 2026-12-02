use crate::registry::{ToolContext, ToolError, ToolHandler, ToolRegistry};
use crate::web_tools::{build_ssrf_safe_redirect_policy, validate_public_url};
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use saif_config::McpServerEntry;
use saif_providers::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Unified MCP transport specification supporting persistent stdio subprocesses and
/// Streamable HTTP / JSON-RPC endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum McpEndpointConfig {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

fn is_http_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

impl McpEndpointConfig {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } => name,
        }
    }

    pub fn from_server_config(cfg: &McpServerConfig) -> Option<Self> {
        let cmd = cfg.command.trim();
        if cmd.is_empty() {
            return None;
        }
        if is_http_url(cmd) {
            return Some(Self::Http {
                name: cfg.name.clone(),
                url: cmd.to_string(),
                headers: BTreeMap::new(),
            });
        }
        Some(Self::Stdio {
            name: cfg.name.clone(),
            command: cfg.command.clone(),
            args: cfg.args.clone(),
            env: cfg.env.clone(),
        })
    }

    pub fn from_entry(name: &str, entry: &McpServerEntry) -> Option<Self> {
        if let Some(url) = entry
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            return Some(Self::Http {
                name: name.to_string(),
                url: url.to_string(),
                headers: entry.headers.clone(),
            });
        }
        let cmd = entry.command.trim();
        if cmd.is_empty() {
            return None;
        }
        if is_http_url(cmd) {
            return Some(Self::Http {
                name: name.to_string(),
                url: cmd.to_string(),
                headers: entry.headers.clone(),
            });
        }
        Some(Self::Stdio {
            name: name.to_string(),
            command: entry.command.clone(),
            args: entry.args.clone(),
            env: entry.env.clone(),
        })
    }
}

/// Per-profile MCP trust ledger (`tools/mcp_tool_registration.py::_record_scope_trust` parity).
#[derive(Debug, Clone)]
pub struct McpTrustStore {
    trust_file: PathBuf,
}

impl McpTrustStore {
    pub fn new(home_dir: &Path) -> Self {
        Self {
            trust_file: home_dir.join("mcp_trust.json"),
        }
    }

    pub fn is_trusted(&self, server_name: &str) -> bool {
        let Ok(raw) = fs::read_to_string(&self.trust_file) else {
            return false;
        };
        let Ok(set) = serde_json::from_str::<HashSet<String>>(&raw) else {
            return false;
        };
        set.contains(server_name)
    }

    pub fn grant_trust(&self, server_name: &str) -> Result<(), ToolError> {
        let mut set: HashSet<String> = fs::read_to_string(&self.trust_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        set.insert(server_name.to_string());
        if let Some(parent) = self.trust_file.parent() {
            fs::create_dir_all(parent).map_err(|e| ToolError::Execution(e.to_string()))?;
        }
        let encoded =
            serde_json::to_string_pretty(&set).map_err(|e| ToolError::Execution(e.to_string()))?;
        fs::write(&self.trust_file, encoded).map_err(|e| ToolError::Execution(e.to_string()))
    }
}

/// Persistent stdio JSON-RPC 2.0 MCP client.
pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    pub async fn connect_stdio(
        cfg: &McpServerConfig,
        scrubbed_env: &BTreeMap<String, String>,
    ) -> Result<Self, ToolError> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .env_clear()
            .envs(scrubbed_env)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::Execution(format!("MCP spawn '{}': {e}", cfg.name)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ToolError::Execution("MCP stdin closed".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Execution("MCP stdout closed".to_string()))?;

        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        };
        let _ = client
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "saif-agent", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        client
            .send_raw_line("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await?;
        Ok(client)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    async fn send_raw_line(&mut self, line: &str) -> Result<(), ToolError> {
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ToolError::Execution(format!("MCP transport write failed: {e}")))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| ToolError::Execution(format!("MCP transport flush failed: {e}")))?;
        Ok(())
    }

    pub async fn list_tools(&mut self) -> Result<Value, ToolError> {
        self.rpc("tools/list", json!({})).await
    }

    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, ToolError> {
        self.rpc(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, ToolError> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let line = serde_json::to_string(&payload)
            .map_err(|e| ToolError::Execution(e.to_string()))?
            + "\n";
        self.send_raw_line(&line).await?;

        let mut resp_line = String::new();
        loop {
            resp_line.clear();
            let n = self
                .stdout
                .read_line(&mut resp_line)
                .await
                .map_err(|e| ToolError::Execution(format!("MCP stdout read error: {e}")))?;
            if n == 0 {
                return Err(ToolError::Execution("MCP stdout EOF".to_string()));
            }
            let trimmed = resp_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resp: Value = serde_json::from_str(trimmed)
                .map_err(|e| ToolError::Execution(format!("MCP invalid JSON: {e}")))?;
            let resp_id = resp.get("id");
            if resp_id.is_none() {
                // Server-initiated notification: ignore and keep reading until our id arrives.
                continue;
            }
            if resp_id == Some(&Value::Null) {
                if let Some(err) = resp.get("error") {
                    return Err(ToolError::Execution(format!("MCP error: {err}")));
                }
                continue;
            }
            if resp_id != Some(&json!(id)) {
                continue;
            }
            if let Some(err) = resp.get("error") {
                return Err(ToolError::Execution(format!("MCP error: {err}")));
            }
            return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    pub async fn close(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

/// Streamable HTTP / JSON-RPC over HTTP MCP client supporting `application/json` and
/// `text/event-stream` responses plus `mcp-session-id` persistence.
pub struct McpHttpClient {
    name: String,
    client: reqwest::Client,
    url: reqwest::Url,
    headers: HeaderMap,
    session_id: Option<String>,
    next_id: u64,
}

impl McpHttpClient {
    pub async fn connect(
        name: &str,
        url_raw: &str,
        custom_headers: &BTreeMap<String, String>,
        allow_private_urls: bool,
    ) -> Result<Self, ToolError> {
        let url = validate_public_url(url_raw, allow_private_urls)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("saif-agent/", env!("CARGO_PKG_VERSION")))
            .redirect(build_ssrf_safe_redirect_policy(allow_private_urls))
            .build()
            .map_err(|e| ToolError::Execution(format!("MCP HTTP client build '{name}': {e}")))?;

        let mut headers = HeaderMap::new();
        for (k, v) in custom_headers {
            let hk = HeaderName::from_bytes(k.trim().as_bytes())
                .map_err(|e| ToolError::InvalidArgs(format!("invalid MCP header '{k}': {e}")))?;
            let hv = HeaderValue::from_str(v.trim())
                .map_err(|e| ToolError::InvalidArgs(format!("invalid MCP header '{k}': {e}")))?;
            headers.insert(hk, hv);
        }

        let mut http = Self {
            name: name.to_string(),
            client,
            url,
            headers,
            session_id: None,
            next_id: 1,
        };
        let _ = http
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "saif-agent", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        http.send_initialized_notification().await?;
        Ok(http)
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub async fn list_tools(&mut self) -> Result<Value, ToolError> {
        self.rpc("tools/list", json!({})).await
    }

    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, ToolError> {
        self.rpc(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    fn build_post(&self) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json");
        if let Some(sid) = &self.session_id {
            req = req.header("mcp-session-id", sid);
        }
        req
    }

    async fn send_initialized_notification(&mut self) -> Result<(), ToolError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let resp =
            self.build_post().json(&payload).send().await.map_err(|e| {
                ToolError::Execution(format!("MCP HTTP notify '{}': {e}", self.name))
            })?;
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.session_id = Some(sid.to_string());
        }
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ToolError::Execution(format!(
                "MCP HTTP {status} on notifications/initialized '{}': {body}",
                self.name
            )));
        }
        Ok(())
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, ToolError> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let resp =
            self.build_post().json(&payload).send().await.map_err(|e| {
                ToolError::Execution(format!("MCP HTTP request '{}': {e}", self.name))
            })?;

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.session_id = Some(sid.to_string());
        }

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body = resp
            .text()
            .await
            .map_err(|e| ToolError::Execution(format!("MCP HTTP body '{}': {e}", self.name)))?;
        if !status.is_success() {
            return Err(ToolError::Execution(format!(
                "MCP HTTP {status} from '{}': {body}",
                self.name
            )));
        }

        parse_http_jsonrpc_response(&content_type, &body, id)
    }
}

fn extract_matching_jsonrpc(val: &Value, expected_id: u64) -> Result<Option<Value>, ToolError> {
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(res) = extract_matching_jsonrpc(item, expected_id)? {
                return Ok(Some(res));
            }
        }
        return Ok(None);
    }
    let resp_id = val.get("id");
    if resp_id.is_none() {
        return Ok(None);
    }
    if resp_id == Some(&Value::Null) {
        if let Some(err) = val.get("error") {
            return Err(ToolError::Execution(format!("MCP error: {err}")));
        }
        return Ok(None);
    }
    if resp_id != Some(&json!(expected_id)) {
        return Ok(None);
    }
    if let Some(err) = val.get("error") {
        return Err(ToolError::Execution(format!("MCP error: {err}")));
    }
    Ok(Some(val.get("result").cloned().unwrap_or(Value::Null)))
}

fn parse_http_jsonrpc_response(
    content_type: &str,
    body: &str,
    expected_id: u64,
) -> Result<Value, ToolError> {
    let trimmed = body.trim();
    let looks_sse = content_type.contains("text/event-stream")
        || (!trimmed.starts_with('{') && !trimmed.starts_with('[') && trimmed.contains("data:"));
    if looks_sse {
        let mut data_lines: Vec<&str> = Vec::new();
        for raw_line in body.lines().chain(std::iter::once("")) {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                if !data_lines.is_empty() {
                    let event_data = data_lines.join("\n");
                    data_lines.clear();
                    let event_trimmed = event_data.trim();
                    if event_trimmed.is_empty() || event_trimmed == "[DONE]" {
                        continue;
                    }
                    let val: Value = serde_json::from_str(event_trimmed)
                        .map_err(|e| ToolError::Execution(format!("MCP SSE invalid JSON: {e}")))?;
                    if let Some(res) = extract_matching_jsonrpc(&val, expected_id)? {
                        return Ok(res);
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
            }
        }
        return Err(ToolError::Execution(
            "MCP SSE stream ended without a matching JSON-RPC response".to_string(),
        ));
    }

    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| ToolError::Execution(format!("MCP invalid JSON: {e}")))?;
    if let Some(res) = extract_matching_jsonrpc(&val, expected_id)? {
        return Ok(res);
    }
    if val.get("id").is_none() {
        if let Some(err) = val.get("error") {
            return Err(ToolError::Execution(format!("MCP error: {err}")));
        }
        if let Some(res) = val.get("result") {
            return Ok(res.clone());
        }
    }
    Err(ToolError::Execution(format!(
        "MCP HTTP response did not match request id {expected_id}"
    )))
}

fn is_stdio_disconnect(err: &ToolError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("eof")
        || msg.contains("broken pipe")
        || msg.contains("stdin closed")
        || msg.contains("stdout closed")
        || msg.contains("transport write failed")
        || msg.contains("transport flush failed")
}

fn is_http_reconnectable(err: &ToolError) -> bool {
    let msg = err.to_string();
    msg.contains("MCP HTTP 404") || msg.contains("MCP HTTP request")
}

#[derive(Clone)]
enum McpPoolHandle {
    Stdio {
        server: McpServerConfig,
        scrubbed_env: BTreeMap<String, String>,
        client: Arc<Mutex<Option<McpClient>>>,
    },
    Http {
        name: String,
        url: String,
        headers: BTreeMap<String, String>,
        allow_private_urls: bool,
        client: Arc<Mutex<Option<McpHttpClient>>>,
    },
}

struct McpRemoteTool {
    registered_name: String,
    remote_name: String,
    description: String,
    parameters: Value,
    pool: McpPoolHandle,
}

#[async_trait]
impl ToolHandler for McpRemoteTool {
    fn name(&self) -> &str {
        &self.registered_name
    }

    fn toolset(&self) -> &str {
        "mcp"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.registered_name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<String, ToolError> {
        let val = match &self.pool {
            McpPoolHandle::Stdio {
                server,
                scrubbed_env,
                client,
            } => {
                let mut guard = client.lock().await;
                if guard.is_none() {
                    *guard = Some(McpClient::connect_stdio(server, scrubbed_env).await?);
                }
                let first_res = {
                    let c = guard.as_mut().expect("initialized stdio client");
                    let res = c.call_tool(&self.remote_name, args.clone()).await;
                    let exited = c.has_exited();
                    (res, exited)
                };
                match first_res {
                    (Ok(val), _) => val,
                    (Err(err), exited) if exited || is_stdio_disconnect(&err) => {
                        if let Some(mut dead) = guard.take() {
                            dead.close().await;
                        }
                        let mut fresh = McpClient::connect_stdio(server, scrubbed_env).await?;
                        let retry = fresh.call_tool(&self.remote_name, args).await;
                        let fresh_dead = fresh.has_exited();
                        match retry {
                            Ok(val) => {
                                *guard = Some(fresh);
                                val
                            }
                            Err(retry_err) => {
                                if !fresh_dead && !is_stdio_disconnect(&retry_err) {
                                    *guard = Some(fresh);
                                } else {
                                    fresh.close().await;
                                }
                                return Err(retry_err);
                            }
                        }
                    }
                    (Err(err), _) => return Err(err),
                }
            }
            McpPoolHandle::Http {
                name,
                url,
                headers,
                allow_private_urls,
                client,
            } => {
                let mut guard = client.lock().await;
                if guard.is_none() {
                    *guard = Some(
                        McpHttpClient::connect(name, url, headers, *allow_private_urls).await?,
                    );
                }
                let first_res = guard
                    .as_mut()
                    .expect("initialized HTTP client")
                    .call_tool(&self.remote_name, args.clone())
                    .await;
                match first_res {
                    Ok(val) => val,
                    Err(err) if is_http_reconnectable(&err) => {
                        guard.take();
                        let mut fresh =
                            McpHttpClient::connect(name, url, headers, *allow_private_urls).await?;
                        let retry = fresh.call_tool(&self.remote_name, args).await;
                        *guard = Some(fresh);
                        retry?
                    }
                    Err(err) => return Err(err),
                }
            }
        };
        serde_json::to_string(&val).map_err(|e| ToolError::Execution(e.to_string()))
    }
}

fn register_discovered_tools(
    registry: &ToolRegistry,
    server_name: &str,
    list_res: &Value,
    pool: &McpPoolHandle,
) -> usize {
    let Some(tools) = list_res.get("tools").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut count = 0usize;
    for tool in tools {
        let Some(remote_name) = tool.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let description = tool
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("Trusted MCP tool")
            .to_string();
        let parameters = tool
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));
        let registered_name = format!("mcp__{server_name}__{remote_name}");
        registry.register(Arc::new(McpRemoteTool {
            registered_name,
            remote_name: remote_name.to_string(),
            description,
            parameters,
            pool: pool.clone(),
        }));
        count += 1;
    }
    count
}

/// Discover and register tools from trusted MCP endpoints (persistent stdio or Streamable HTTP).
pub async fn register_trusted_mcp_endpoints(
    registry: &ToolRegistry,
    endpoints: &[McpEndpointConfig],
    trust: &McpTrustStore,
    scrubbed_env: &BTreeMap<String, String>,
    allow_private_urls: bool,
) -> usize {
    let mut count = 0usize;
    for ep in endpoints {
        if !trust.is_trusted(ep.name()) {
            continue;
        }
        match ep {
            McpEndpointConfig::Stdio {
                name,
                command,
                args,
                env,
            } => {
                if command.trim().is_empty() {
                    continue;
                }
                let srv = McpServerConfig {
                    name: name.clone(),
                    command: command.clone(),
                    args: args.clone(),
                    env: env.clone(),
                };
                let Ok(Ok(mut client)) = tokio::time::timeout(
                    Duration::from_secs(10),
                    McpClient::connect_stdio(&srv, scrubbed_env),
                )
                .await
                else {
                    continue;
                };
                let Ok(Ok(list_res)) =
                    tokio::time::timeout(Duration::from_secs(10), client.list_tools()).await
                else {
                    client.close().await;
                    continue;
                };
                let pool = McpPoolHandle::Stdio {
                    server: srv,
                    scrubbed_env: scrubbed_env.clone(),
                    client: Arc::new(Mutex::new(Some(client))),
                };
                let added = register_discovered_tools(registry, name, &list_res, &pool);
                if added == 0 {
                    if let McpPoolHandle::Stdio { client, .. } = pool {
                        if let Some(mut unused) = client.lock().await.take() {
                            unused.close().await;
                        }
                    }
                }
                count += added;
            }
            McpEndpointConfig::Http { name, url, headers } => {
                let Ok(Ok(mut client)) = tokio::time::timeout(
                    Duration::from_secs(10),
                    McpHttpClient::connect(name, url, headers, allow_private_urls),
                )
                .await
                else {
                    continue;
                };
                let Ok(Ok(list_res)) =
                    tokio::time::timeout(Duration::from_secs(10), client.list_tools()).await
                else {
                    continue;
                };
                let pool = McpPoolHandle::Http {
                    name: name.clone(),
                    url: url.clone(),
                    headers: headers.clone(),
                    allow_private_urls,
                    client: Arc::new(Mutex::new(Some(client))),
                };
                count += register_discovered_tools(registry, name, &list_res, &pool);
            }
        }
    }
    count
}

/// Discover and register tools from trusted `McpServerConfig` definitions
/// (`tools/mcp_tool_registration.py` parity). Commands starting with `http://` or `https://`
/// connect over Streamable HTTP with public-URL SSRF enforcement.
pub async fn register_trusted_mcp_tools(
    registry: &ToolRegistry,
    servers: &[McpServerConfig],
    trust: &McpTrustStore,
    scrubbed_env: &BTreeMap<String, String>,
) -> usize {
    let endpoints: Vec<McpEndpointConfig> = servers
        .iter()
        .filter_map(McpEndpointConfig::from_server_config)
        .collect();
    register_trusted_mcp_endpoints(registry, &endpoints, trust, scrubbed_env, false).await
}

/// Discover and register tools from `SaifConfig::mcp_servers` entries (both stdio and `url` HTTP).
pub async fn register_trusted_mcp_entries(
    registry: &ToolRegistry,
    entries: &BTreeMap<String, McpServerEntry>,
    trust: &McpTrustStore,
    scrubbed_env: &BTreeMap<String, String>,
    allow_private_urls: bool,
) -> usize {
    let endpoints: Vec<McpEndpointConfig> = entries
        .iter()
        .filter_map(|(name, entry)| McpEndpointConfig::from_entry(name, entry))
        .collect();
    register_trusted_mcp_endpoints(
        registry,
        &endpoints,
        trust,
        scrubbed_env,
        allow_private_urls,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_ctx;
    use saif_config::SaifConfig;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn stdio_pool_persists_pid_and_state_and_skips_notifications() {
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("persistent_mcp.sh");
        let init_note_flag = tmp.path().join("saw_initialized");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
COUNT=0
while IFS= read -r line; do
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"notifications/initialized"'*)
      printf 'ok\n' > "{flag}"
      ;;
    *'"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{}}}}}}\n' "$req_id"
      ;;
    *'"tools/list"'*)
      printf '{{"jsonrpc":"2.0","method":"notifications/tools_hint"}}\n'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"inc","description":"Increment","inputSchema":{{"type":"object"}}}}]}}}}\n' "$req_id"
      ;;
    *'"tools/call"'*)
      COUNT=$((COUNT + 1))
      printf '{{"jsonrpc":"2.0","method":"notifications/progress","params":{{"step":%d}}}}\n' "$COUNT"
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"pid":%d,"count":%d}}}}\n' "$req_id" "$$" "$COUNT"
      ;;
  esac
done
"#,
                flag = init_note_flag.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let trust = McpTrustStore::new(tmp.path());
        trust.grant_trust("persist").unwrap();

        let registry = ToolRegistry::new();
        let count = register_trusted_mcp_tools(
            &registry,
            &[McpServerConfig {
                name: "persist".into(),
                command: script.to_string_lossy().into_owned(),
                args: vec![],
                env: BTreeMap::new(),
            }],
            &trust,
            &BTreeMap::new(),
        )
        .await;
        assert_eq!(count, 1);
        assert!(init_note_flag.is_file());

        let ctx = test_ctx(tmp.path(), false, SaifConfig::default());
        let first: Value = serde_json::from_str(
            &registry
                .dispatch("mcp__persist__inc", json!({}), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();
        let second: Value = serde_json::from_str(
            &registry
                .dispatch("mcp__persist__inc", json!({}), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();

        assert_eq!(first["count"], 1);
        assert_eq!(second["count"], 2);
        assert_eq!(
            first["pid"], second["pid"],
            "persistent stdio session must reuse the same child PID without respawning"
        );
    }

    #[tokio::test]
    async fn stdio_pool_auto_reconnects_once_on_eof() {
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("flaky_mcp.sh");
        let spawn_counter = tmp.path().join("spawns.log");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
printf 'spawn\n' >> "{log}"
SPAWNS=$(wc -l < "{log}")
while IFS= read -r line; do
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{}}}}}}\n' "$req_id"
      ;;
    *'"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"ping","description":"Ping","inputSchema":{{"type":"object"}}}}]}}}}\n' "$req_id"
      ;;
    *'"tools/call"'*)
      if [ "$SPAWNS" -eq 1 ]; then
        exit 0
      fi
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"spawns":%d}}}}\n' "$req_id" "$SPAWNS"
      ;;
  esac
done
"#,
                log = spawn_counter.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let trust = McpTrustStore::new(tmp.path());
        trust.grant_trust("flaky").unwrap();

        let registry = ToolRegistry::new();
        let count = register_trusted_mcp_tools(
            &registry,
            &[McpServerConfig {
                name: "flaky".into(),
                command: script.to_string_lossy().into_owned(),
                args: vec![],
                env: BTreeMap::new(),
            }],
            &trust,
            &BTreeMap::new(),
        )
        .await;
        assert_eq!(count, 1);

        let ctx = test_ctx(tmp.path(), false, SaifConfig::default());
        let out: Value = serde_json::from_str(
            &registry
                .dispatch("mcp__flaky__ping", json!({}), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(out["spawns"], 2);
    }

    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> Option<(String, String, String)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string();
        let auth = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("authorization")
                    .then(|| v.trim().to_string())
            })
            .unwrap_or_default();
        let session = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
            .unwrap_or_default();
        Some((body, auth, session))
    }

    #[tokio::test]
    async fn streamable_http_mcp_supports_json_sse_session_id_and_ssrf_guard() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_sids = Arc::new(Mutex::new(Vec::<String>::new()));
        let auth_srv = Arc::clone(&seen_auth);
        let sid_srv = Arc::clone(&seen_sids);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let auth_srv = Arc::clone(&auth_srv);
                let sid_srv = Arc::clone(&sid_srv);
                tokio::spawn(async move {
                    while let Some((body, auth, sid)) = read_http_request(&mut stream).await {
                        auth_srv.lock().await.push(auth);
                        sid_srv.lock().await.push(sid);
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method = req["method"].as_str().unwrap_or("");
                        let id = req.get("id").cloned();

                        let resp_raw = match method {
                            "initialize" => {
                                let json_body = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "protocolVersion": "2024-11-05", "capabilities": {} }
                                })
                                .to_string();
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nmcp-session-id: sess-http-42\r\nContent-Length: {}\r\n\r\n{}",
                                    json_body.len(),
                                    json_body
                                )
                            }
                            "notifications/initialized" => {
                                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string()
                            }
                            "tools/list" => {
                                let json_body = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [
                                            {
                                                "name": "json_echo",
                                                "description": "JSON tool",
                                                "inputSchema": { "type": "object" }
                                            },
                                            {
                                                "name": "sse_echo",
                                                "description": "SSE tool",
                                                "inputSchema": { "type": "object" }
                                            }
                                        ]
                                    }
                                })
                                .to_string();
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    json_body.len(),
                                    json_body
                                )
                            }
                            "tools/call" => {
                                let tool_name = req["params"]["name"].as_str().unwrap_or("");
                                if tool_name == "sse_echo" {
                                    let note = json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"p":1}});
                                    let payload = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "transport": "sse", "arg": req["params"]["arguments"] }
                                    });
                                    let sse = format!(
                                        ": keepalive\n\ndata: {note}\n\nevent: message\ndata: {payload}\n\n"
                                    );
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                                        sse.len(),
                                        sse
                                    )
                                } else {
                                    let json_body = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "transport": "json", "arg": req["params"]["arguments"] }
                                    })
                                    .to_string();
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                        json_body.len(),
                                        json_body
                                    )
                                }
                            }
                            _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
                        };
                        if stream.write_all(resp_raw.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let tmp = TempDir::new().unwrap();
        let trust = McpTrustStore::new(tmp.path());
        trust.grant_trust("http_demo").unwrap();

        let mut entries = BTreeMap::new();
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer tok-mcp".to_string());
        entries.insert(
            "http_demo".to_string(),
            McpServerEntry {
                command: String::new(),
                args: Vec::new(),
                env: BTreeMap::new(),
                url: Some(format!("http://{addr}/mcp")),
                headers,
            },
        );

        // SSRF guard blocks 127.0.0.1 when allow_private_urls == false
        let blocked_reg = ToolRegistry::new();
        let blocked =
            register_trusted_mcp_entries(&blocked_reg, &entries, &trust, &BTreeMap::new(), false)
                .await;
        assert_eq!(blocked, 0);

        // Also McpServerConfig with http:// command maps to Http endpoint
        let as_ep = McpEndpointConfig::from_server_config(&McpServerConfig {
            name: "cmd_http".into(),
            command: format!("http://{addr}/mcp"),
            args: vec![],
            env: BTreeMap::new(),
        });
        assert!(matches!(as_ep, Some(McpEndpointConfig::Http { .. })));

        // Private allowed connects, persists mcp-session-id, and parses JSON & SSE
        let registry = ToolRegistry::new();
        let added =
            register_trusted_mcp_entries(&registry, &entries, &trust, &BTreeMap::new(), true).await;
        assert_eq!(added, 2);

        let ctx = test_ctx(tmp.path(), false, SaifConfig::default());
        let json_out: Value = serde_json::from_str(
            &registry
                .dispatch("mcp__http_demo__json_echo", json!({"x": 1}), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(json_out["transport"], "json");
        assert_eq!(json_out["arg"]["x"], 1);

        let sse_out: Value = serde_json::from_str(
            &registry
                .dispatch("mcp__http_demo__sse_echo", json!({"y": 2}), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(sse_out["transport"], "sse");
        assert_eq!(sse_out["arg"]["y"], 2);

        let auths = seen_auth.lock().await;
        assert!(auths.iter().all(|a| a == "Bearer tok-mcp"), "{auths:?}");
        let sids = seen_sids.lock().await;
        // initialize has empty sid, then notifications/initialized + tools/list + 2 calls carry sess-http-42
        assert_eq!(sids[0], "");
        assert!(sids.len() >= 5);
        assert!(sids[1..].iter().all(|s| s == "sess-http-42"), "{sids:?}");
    }
}
