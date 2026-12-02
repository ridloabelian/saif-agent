use saif_core::{AgentError, AgentEvent, AgentRunner, TurnOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct AcpRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct AcpResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

impl AcpResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(json!({ "code": code, "message": message.into() })),
        }
    }
}

/// Sessions the client created or loaded over this connection (id -> working directory).
type SessionMap = Arc<Mutex<HashMap<String, PathBuf>>>;
/// In-flight `session/prompt` turns, keyed by session id, cancellable via `session/cancel`.
type ActiveTurns = Arc<Mutex<HashMap<String, CancellationToken>>>;

async fn write_json<W: AsyncWrite + Unpin>(writer: &Arc<Mutex<W>>, value: &Value) {
    let mut out = writer.lock().await;
    let mut line = value.to_string();
    line.push('\n');
    let _ = out.write_all(line.as_bytes()).await;
    let _ = out.flush().await;
}

async fn write_response<W: AsyncWrite + Unpin>(writer: &Arc<Mutex<W>>, resp: &AcpResponse) {
    if let Ok(value) = serde_json::to_value(resp) {
        write_json(writer, &value).await;
    }
}

/// Builds a `session/update` JSON-RPC notification (ACP agent -> client streaming frame).
fn session_update(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update }
    })
}

fn text_chunk_update(kind: &str, text: String) -> Value {
    json!({
        "sessionUpdate": kind,
        "content": { "type": "text", "text": text }
    })
}

/// Concatenates every text block of an ACP `prompt` param (plain string or content-block array).
fn extract_prompt_text(params: &Value) -> String {
    match params.get("prompt") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn session_id_param(params: &Value) -> Option<String> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn cwd_param(params: &Value) -> Option<PathBuf> {
    params
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

/// Agent Client Protocol stdio JSON-RPC server (`acp_adapter/` parity).
pub async fn run_acp_stdio(agent: AgentRunner, cwd: PathBuf) -> anyhow::Result<()> {
    run_acp_io(
        agent,
        cwd,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

/// Transport-agnostic core of [`run_acp_stdio`] (stdin/stdout in production, duplex pipes in tests).
///
/// `session/prompt` runs concurrently so `session/cancel` can interrupt it mid-turn, and
/// `AgentEvent::ContentDelta` chunks stream out as `session/update` notifications.
pub async fn run_acp_io<R, W>(
    agent: AgentRunner,
    cwd: PathBuf,
    reader: R,
    writer: W,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let stdout = Arc::new(Mutex::new(writer));
    let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
    let active: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
    let mut in_flight: JoinSet<()> = JoinSet::new();
    let mut lines = reader.lines();

    while let Ok(Some(line)) = lines.next_line().await {
        while in_flight.try_join_next().is_some() {}

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<AcpRequest>(trimmed) else {
            continue;
        };

        // Notifications (no id): only `session/cancel` is meaningful; others are ignored.
        let Some(id) = req.id.clone() else {
            if req.method == "session/cancel" {
                if let Some(sid) = session_id_param(&req.params) {
                    if let Some(tok) = active.lock().await.get(&sid) {
                        tok.cancel();
                    }
                }
            }
            continue;
        };

        let resp = match req.method.as_str() {
            "initialize" => AcpResponse::ok(
                id,
                json!({
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "saif-acp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {
                        "loadSession": true,
                        "promptCapabilities": { "embeddedContext": true }
                    }
                }),
            ),
            "session/new" => {
                let sid = format!("acp-{}", &Uuid::new_v4().to_string()[..12]);
                let session_cwd = cwd_param(&req.params).unwrap_or_else(|| cwd.clone());
                sessions.lock().await.insert(sid.clone(), session_cwd);
                AcpResponse::ok(id, json!({ "sessionId": sid }))
            }
            "session/load" => match session_id_param(&req.params) {
                Some(sid) => {
                    // Persisted history is re-hydrated by the runner from `sid` on the next prompt,
                    // so loading only needs to (re)register the session for this connection.
                    let session_cwd = cwd_param(&req.params).unwrap_or_else(|| cwd.clone());
                    sessions
                        .lock()
                        .await
                        .entry(sid.clone())
                        .and_modify(|c| *c = session_cwd.clone())
                        .or_insert(session_cwd);
                    AcpResponse::ok(id, json!({ "sessionId": sid }))
                }
                None => AcpResponse::err(id, -32602, "session/load requires params.sessionId"),
            },
            "session/cancel" => {
                let cancelled = match session_id_param(&req.params) {
                    Some(sid) => match active.lock().await.get(&sid) {
                        Some(tok) => {
                            tok.cancel();
                            true
                        }
                        None => false,
                    },
                    None => false,
                };
                AcpResponse::ok(id, json!({ "cancelled": cancelled }))
            }
            "session/prompt" => {
                let prompt = extract_prompt_text(&req.params);
                let sid = session_id_param(&req.params)
                    .unwrap_or_else(|| format!("acp-{}", &Uuid::new_v4().to_string()[..12]));
                let session_cwd = {
                    let mut map = sessions.lock().await;
                    map.entry(sid.clone())
                        .or_insert_with(|| cwd.clone())
                        .clone()
                };

                let cancel = CancellationToken::new();
                {
                    let mut turns = active.lock().await;
                    if turns.contains_key(&sid) {
                        drop(turns);
                        write_response(
                            &stdout,
                            &AcpResponse::err(
                                id,
                                -32001,
                                "a prompt is already running for this session",
                            ),
                        )
                        .await;
                        continue;
                    }
                    turns.insert(sid.clone(), cancel.clone());
                }

                in_flight.spawn(run_prompt(
                    agent.clone(),
                    Arc::clone(&stdout),
                    Arc::clone(&active),
                    id,
                    sid,
                    prompt,
                    session_cwd,
                    cancel,
                ));
                continue;
            }
            other => AcpResponse::err(id, -32601, format!("unsupported method: {other}")),
        };
        write_response(&stdout, &resp).await;
    }

    // Client closed stdin: let in-flight prompts finish and flush their responses.
    while in_flight.join_next().await.is_some() {}
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_prompt<W>(
    agent: AgentRunner,
    stdout: Arc<Mutex<W>>,
    active: ActiveTurns,
    id: Value,
    sid: String,
    prompt: String,
    cwd: PathBuf,
    cancel: CancellationToken,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let out = Arc::clone(&stdout);
    let sid_ev = sid.clone();
    let pump = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            let update = match ev {
                AgentEvent::ContentDelta(delta) => {
                    Some(text_chunk_update("agent_message_chunk", delta))
                }
                AgentEvent::ThinkingDelta(delta) => {
                    Some(text_chunk_update("agent_thought_chunk", delta))
                }
                AgentEvent::ToolStart { name, arguments } => Some(json!({
                    "sessionUpdate": "tool_call",
                    "title": name,
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": arguments
                })),
                AgentEvent::ToolComplete {
                    name,
                    output_preview,
                    ok,
                } => Some(json!({
                    "sessionUpdate": "tool_call_update",
                    "title": name,
                    "status": if ok { "completed" } else { "failed" },
                    "content": [{
                        "type": "content",
                        "content": { "type": "text", "text": output_preview }
                    }]
                })),
                _ => None,
            };
            if let Some(update) = update {
                write_json(&out, &session_update(&sid_ev, update)).await;
            }
        }
    });

    let opts = TurnOptions {
        session_id: Some(sid.clone()),
        source: "acp".to_string(),
        cwd,
        ..TurnOptions::default()
    };
    let res = agent
        .run_conversation(&prompt, None, opts, Some(ev_tx), cancel, None)
        .await;
    let _ = pump.await;
    active.lock().await.remove(&sid);

    let resp = match res {
        Ok(out) => AcpResponse::ok(
            id,
            json!({
                "sessionId": out.session_id,
                "stopReason": "end_turn",
                "text": out.final_response
            }),
        ),
        Err(AgentError::Interrupted) => AcpResponse::ok(
            id,
            json!({ "sessionId": sid, "stopReason": "cancelled", "text": "" }),
        ),
        Err(e) => AcpResponse::err(id, -32000, e.to_string()),
    };
    write_response(&stdout, &resp).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use saif_config::{ProfileScope, SaifConfig};
    use saif_plugins::HookRegistry;
    use saif_tools::ToolRegistry;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{duplex, DuplexStream};

    #[derive(Clone, Copy)]
    enum Llm {
        Plain,
        Sse,
        Slow,
    }

    struct Harness {
        to_server: DuplexStream,
        from_server: tokio::io::Lines<BufReader<DuplexStream>>,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
        llm_hits: Arc<Mutex<usize>>,
        _tmp: TempDir,
    }

    impl Harness {
        async fn send(&mut self, v: Value) {
            self.to_server
                .write_all(format!("{v}\n").as_bytes())
                .await
                .unwrap();
        }

        async fn read_until(&mut self, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
            let mut seen = Vec::new();
            loop {
                let line =
                    tokio::time::timeout(Duration::from_secs(10), self.from_server.next_line())
                        .await
                        .expect("timed out waiting for ACP output")
                        .unwrap()
                        .expect("ACP server closed stdout");
                let v: Value = serde_json::from_str(&line).unwrap();
                let done = pred(&v);
                seen.push(v);
                if done {
                    return seen;
                }
            }
        }

        async fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
            self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
                .await;
            self.read_until(|v| v.get("id") == Some(&json!(id)))
                .await
                .pop()
                .unwrap()
        }
    }

    async fn start(kind: Llm) -> Harness {
        let hits = Arc::new(Mutex::new(0usize));
        let hits_srv = Arc::clone(&hits);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let hits_srv = Arc::clone(&hits_srv);
                async move {
                    *hits_srv.lock().await += 1;
                    match kind {
                        Llm::Plain if req["stream"] == true => (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"acp-reply\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
                        )
                            .into_response(),
                        Llm::Plain => Json(json!({
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "acp-reply" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                        }))
                        .into_response(),
                        Llm::Sse => (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chunkA \"},\"finish_reason\":null}]}\n\n\
                             data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chunkB\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":2}}\n\n\
                             data: [DONE]\n\n",
                        )
                            .into_response(),
                        Llm::Slow => {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            Json(json!({ "choices": [] })).into_response()
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let profile = Arc::new(ProfileScope::for_root(root.clone(), false));
        profile.ensure_layout().unwrap();
        let cfg = Arc::new(SaifConfig {
            provider: "custom".into(),
            model: "m".into(),
            base_url: Some(format!("http://{addr}/v1")),
            ..SaifConfig::default()
        });
        let agent = AgentRunner::new(profile, cfg, ToolRegistry::new(), None, HookRegistry::new());

        let (client_w, server_r) = duplex(1 << 16);
        let (server_w, client_r) = duplex(1 << 16);
        let server = tokio::spawn(run_acp_io(agent, root, BufReader::new(server_r), server_w));
        Harness {
            to_server: client_w,
            from_server: BufReader::new(client_r).lines(),
            server,
            llm_hits: hits,
            _tmp: tmp,
        }
    }

    #[test]
    fn extract_prompt_text_handles_string_and_block_arrays() {
        assert_eq!(extract_prompt_text(&json!({ "prompt": "plain" })), "plain");
        assert_eq!(
            extract_prompt_text(&json!({
                "prompt": [
                    { "type": "text", "text": "one" },
                    { "type": "image", "data": "x" },
                    { "type": "text", "text": "two" }
                ]
            })),
            "one\ntwo"
        );
        assert_eq!(extract_prompt_text(&json!({})), "");
    }

    #[tokio::test]
    async fn initialize_new_and_load_roundtrip() {
        let mut h = start(Llm::Plain).await;
        let init = h.rpc(1, "initialize", json!({})).await;
        assert_eq!(init["result"]["capabilities"]["loadSession"], true);

        let new = h.rpc(2, "session/new", json!({})).await;
        let sid = new["result"]["sessionId"].as_str().unwrap().to_string();
        assert!(sid.starts_with("acp-"));

        let load = h.rpc(3, "session/load", json!({ "sessionId": sid })).await;
        assert_eq!(load["result"]["sessionId"], sid.as_str());

        let bad = h.rpc(4, "session/load", json!({})).await;
        assert_eq!(bad["error"]["code"], -32602);

        let unknown = h.rpc(5, "session/nope", json!({})).await;
        assert_eq!(unknown["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn prompt_streams_content_deltas_as_session_update_before_response() {
        let mut h = start(Llm::Sse).await;
        let new = h.rpc(1, "session/new", json!({})).await;
        let sid = new["result"]["sessionId"].as_str().unwrap().to_string();

        h.send(json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "stream" }] }
        }))
        .await;
        let frames = h.read_until(|v| v.get("id") == Some(&json!(2))).await;
        let (resp, updates) = frames.split_last().unwrap();
        let texts: Vec<&str> = updates
            .iter()
            .filter(|u| u["method"] == "session/update")
            .map(|u| {
                assert_eq!(u["jsonrpc"], "2.0");
                assert!(u.get("id").is_none());
                assert_eq!(u["params"]["sessionId"], sid.as_str());
                assert_eq!(
                    u["params"]["update"]["sessionUpdate"],
                    "agent_message_chunk"
                );
                u["params"]["update"]["content"]["text"].as_str().unwrap()
            })
            .collect();
        assert_eq!(texts, vec!["chunkA ", "chunkB"]);
        assert_eq!(resp["result"]["stopReason"], "end_turn");
        assert_eq!(resp["result"]["text"], "chunkA chunkB");
    }

    #[tokio::test]
    async fn session_cancel_notification_interrupts_running_prompt() {
        let mut h = start(Llm::Slow).await;
        let new = h.rpc(1, "session/new", json!({})).await;
        let sid = new["result"]["sessionId"].as_str().unwrap().to_string();

        h.send(json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": "slow" }
        }))
        .await;
        for _ in 0..100 {
            if *h.llm_hits.lock().await > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(*h.llm_hits.lock().await > 0);

        // A second prompt on the same busy session is refused.
        let busy = h
            .rpc(
                3,
                "session/prompt",
                json!({ "sessionId": sid, "prompt": "again" }),
            )
            .await;
        assert_eq!(busy["error"]["code"], -32001);

        // ACP `session/cancel` is a notification (no id).
        h.send(json!({
            "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid }
        }))
        .await;
        let frames = h.read_until(|v| v.get("id") == Some(&json!(2))).await;
        let resp = frames.last().unwrap();
        assert_eq!(resp["result"]["stopReason"], "cancelled");

        // Request-form cancel reports nothing in flight afterwards.
        let again = h
            .rpc(4, "session/cancel", json!({ "sessionId": sid }))
            .await;
        assert_eq!(again["result"]["cancelled"], false);
    }

    #[tokio::test]
    async fn eof_waits_for_in_flight_prompt_and_prompt_without_session_gets_one() {
        let mut h = start(Llm::Plain).await;
        h.send(json!({
            "jsonrpc": "2.0", "id": 9, "method": "session/prompt",
            "params": { "prompt": "no session yet" }
        }))
        .await;
        h.to_server.shutdown().await.unwrap();
        let frames = h.read_until(|v| v.get("id") == Some(&json!(9))).await;
        let resp = frames.last().unwrap();
        assert_eq!(resp["result"]["text"], "acp-reply");
        assert!(resp["result"]["sessionId"].as_str().is_some());
        assert!(h.server.await.unwrap().is_ok());
    }
}
