use saif_config::{ProfileScope, SaifConfig};
use saif_core::{AgentEvent, AgentRunner, TurnOptions};
use saif_persistence::{PersistenceStore, SqliteStore};
use saif_rpc_contract::{
    default_command_catalog, GatewayEvent, PromptSubmitParams, RpcRequest, RpcResponse,
    SessionCreateParams, StatusSnapshot,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Per-session overrides captured from `session.create` (`SessionCreateParams`).
#[derive(Debug, Clone, Default)]
struct SessionSettings {
    cwd: Option<PathBuf>,
    model: Option<String>,
}

type ActiveTurns = Arc<Mutex<HashMap<String, (CancellationToken, mpsc::UnboundedSender<String>)>>>;
type SessionMap = Arc<Mutex<HashMap<String, SessionSettings>>>;

async fn emit_line<W: AsyncWrite + Unpin>(writer: &Arc<Mutex<W>>, line: &str) {
    let mut out = writer.lock().await;
    let _ = out.write_all(line.as_bytes()).await;
    let _ = out.write_all(b"\n").await;
    let _ = out.flush().await;
}

async fn emit_response<W: AsyncWrite + Unpin>(writer: &Arc<Mutex<W>>, resp: &RpcResponse) {
    if let Ok(line) = serde_json::to_string(resp) {
        emit_line(writer, &line).await;
    }
}

fn event_note(event: GatewayEvent) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": event
    })
    .to_string()
}

/// NDJSON JSON-RPC 2.0 backend (`tui_gateway/server.py` wire parity) over stdio.
///
/// `prompt.submit` runs concurrently so `turn.cancel` and `prompt.submit { steer: true }`
/// are honoured while a turn is in flight.
pub async fn run_tui_gateway(
    profile: Arc<ProfileScope>,
    cfg: Arc<SaifConfig>,
    store: Option<SqliteStore>,
    agent: AgentRunner,
    cwd: PathBuf,
) -> anyhow::Result<()> {
    run_tui_gateway_io(
        profile,
        cfg,
        store,
        agent,
        cwd,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

/// Transport-agnostic core of [`run_tui_gateway`] (stdin/stdout in production, duplex pipes in tests).
pub async fn run_tui_gateway_io<R, W>(
    profile: Arc<ProfileScope>,
    cfg: Arc<SaifConfig>,
    store: Option<SqliteStore>,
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
    let active_turns: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
    let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
    let mut in_flight: JoinSet<()> = JoinSet::new();

    emit_line(
        &stdout,
        &event_note(GatewayEvent::GatewayReady {
            version: env!("CARGO_PKG_VERSION").to_string(),
            profile: profile.profile_name.clone(),
            skin_name: cfg.display.skin.clone(),
        }),
    )
    .await;

    let mut lines = reader.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // Reap finished turn tasks so the set does not grow unbounded.
        while in_flight.try_join_next().is_some() {}

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: RpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                emit_response(
                    &stdout,
                    &RpcResponse::err(Value::Null, -32700, e.to_string()),
                )
                .await;
                continue;
            }
        };

        let resp = match req.method.as_str() {
            "commands.catalog" => {
                RpcResponse::ok(req.id, serde_json::to_value(default_command_catalog())?)
            }
            "complete.slash" => {
                let prefix = req
                    .params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim_start_matches('/');
                let matches: Vec<_> = default_command_catalog()
                    .into_iter()
                    .filter(|c| c.name.starts_with(prefix))
                    .collect();
                RpcResponse::ok(req.id, serde_json::to_value(matches)?)
            }
            "session.create" => {
                let params: SessionCreateParams =
                    serde_json::from_value(req.params).unwrap_or(SessionCreateParams {
                        profile: None,
                        cwd: None,
                        model: None,
                    });
                let session_cwd = params
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(PathBuf::from);
                if let Some(dir) = &session_cwd {
                    if !dir.is_dir() {
                        emit_response(
                            &stdout,
                            &RpcResponse::err(
                                req.id,
                                4001,
                                format!("cwd is not a directory: {}", dir.display()),
                            ),
                        )
                        .await;
                        continue;
                    }
                }
                let session_model = params
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToString::to_string);

                let sid = format!("sess-{}", &Uuid::new_v4().to_string()[..12]);
                let effective_cwd = session_cwd.clone().unwrap_or_else(|| cwd.clone());
                let effective_model = session_model
                    .clone()
                    .or_else(|| (!cfg.model.is_empty()).then(|| cfg.model.clone()));
                if let Some(db) = &store {
                    let _ = db
                        .create_session(
                            &sid,
                            "tui_gateway",
                            effective_model.as_deref(),
                            None,
                            Some(&effective_cwd.to_string_lossy()),
                            Some(&profile.profile_name),
                        )
                        .await;
                }
                sessions.lock().await.insert(
                    sid.clone(),
                    SessionSettings {
                        cwd: session_cwd,
                        model: session_model,
                    },
                );
                RpcResponse::ok(
                    req.id,
                    json!({
                        "session_id": sid,
                        "cwd": effective_cwd.to_string_lossy(),
                        "model": effective_model
                    }),
                )
            }
            "session.list" => {
                let limit = req
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(20) as usize;
                let sessions = if let Some(db) = &store {
                    db.list_sessions(limit).await.unwrap_or_default()
                } else {
                    Vec::new()
                };
                RpcResponse::ok(req.id, json!({ "sessions": sessions }))
            }
            "status.get" => {
                let session_count = store
                    .as_ref()
                    .and_then(|db| db.count_sessions().ok())
                    .unwrap_or(0);
                let live_sessions = active_turns.lock().await.len().max(1);
                let snap = StatusSnapshot {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    profile: profile.profile_name.clone(),
                    model: cfg.model.clone(),
                    provider: cfg.provider.clone(),
                    session_count,
                    live_sessions,
                };
                RpcResponse::ok(req.id, serde_json::to_value(snap)?)
            }
            "config.get" => RpcResponse::ok(req.id, serde_json::to_value(cfg.as_ref())?),
            "turn.cancel" => {
                let requested = req
                    .params
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let target = {
                    let mut map = active_turns.lock().await;
                    let sid = match requested {
                        Some(sid) => Some(sid),
                        None if map.len() == 1 => map.keys().next().cloned(),
                        None => None,
                    };
                    sid.and_then(|sid| map.remove(&sid).map(|(tok, _)| (sid, tok)))
                };
                let cancelled = if let Some((sid, tok)) = target {
                    tok.cancel();
                    emit_line(
                        &stdout,
                        &event_note(GatewayEvent::RequestCancel { request_id: sid }),
                    )
                    .await;
                    true
                } else {
                    false
                };
                RpcResponse::ok(req.id, json!({ "cancelled": cancelled }))
            }
            "prompt.submit" => {
                let params: PromptSubmitParams = match serde_json::from_value(req.params) {
                    Ok(p) => p,
                    Err(e) => {
                        emit_response(
                            &stdout,
                            &RpcResponse::err(req.id, 4000, format!("invalid params: {e}")),
                        )
                        .await;
                        continue;
                    }
                };

                if params.steer {
                    let steered = active_turns
                        .lock()
                        .await
                        .get(&params.session_id)
                        .map(|(_, tx)| tx.send(params.prompt.clone()).is_ok())
                        .unwrap_or(false);
                    emit_response(
                        &stdout,
                        &RpcResponse::ok(req.id, json!({ "steered": steered })),
                    )
                    .await;
                    continue;
                }

                let cancel = CancellationToken::new();
                let (steer_tx, steer_rx) = mpsc::unbounded_channel::<String>();
                {
                    let mut map = active_turns.lock().await;
                    if map.contains_key(&params.session_id) {
                        drop(map);
                        emit_response(
                            &stdout,
                            &RpcResponse::err(
                                req.id,
                                -32001,
                                "turn already in progress for this session; use steer:true or turn.cancel",
                            ),
                        )
                        .await;
                        continue;
                    }
                    map.insert(params.session_id.clone(), (cancel.clone(), steer_tx));
                }

                let settings = sessions
                    .lock()
                    .await
                    .get(&params.session_id)
                    .cloned()
                    .unwrap_or_default();
                in_flight.spawn(run_prompt_turn(
                    TurnContext {
                        profile: Arc::clone(&profile),
                        agent: agent.clone(),
                        stdout: Arc::clone(&stdout),
                        active_turns: Arc::clone(&active_turns),
                        cwd: settings.cwd.unwrap_or_else(|| cwd.clone()),
                        model: settings.model,
                    },
                    req.id,
                    params,
                    cancel,
                    steer_rx,
                ));
                continue;
            }
            other => RpcResponse::err(req.id, -32601, format!("method not found: {other}")),
        };
        emit_response(&stdout, &resp).await;
    }

    // stdin closed: let in-flight turns finish and flush their responses before exiting.
    while in_flight.join_next().await.is_some() {}
    Ok(())
}

struct TurnContext<W> {
    profile: Arc<ProfileScope>,
    agent: AgentRunner,
    stdout: Arc<Mutex<W>>,
    active_turns: ActiveTurns,
    cwd: PathBuf,
    model: Option<String>,
}

async fn run_prompt_turn<W>(
    ctx: TurnContext<W>,
    id: Value,
    params: PromptSubmitParams,
    cancel: CancellationToken,
    mut steer_rx: mpsc::UnboundedReceiver<String>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let out_clone = Arc::clone(&ctx.stdout);
    let sid_ev = params.session_id.clone();
    let pump = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            let mapped = match ev {
                AgentEvent::ContentDelta(delta) => Some(GatewayEvent::MessageDelta {
                    session_id: sid_ev.clone(),
                    delta,
                }),
                AgentEvent::ThinkingDelta(delta) => Some(GatewayEvent::ThinkingDelta {
                    session_id: sid_ev.clone(),
                    delta,
                }),
                AgentEvent::ToolStart { name, arguments } => Some(GatewayEvent::ToolStart {
                    session_id: sid_ev.clone(),
                    name,
                    arguments,
                }),
                AgentEvent::ToolComplete {
                    name,
                    output_preview,
                    ok,
                } => Some(GatewayEvent::ToolComplete {
                    session_id: sid_ev.clone(),
                    name,
                    ok,
                    preview: output_preview,
                }),
                AgentEvent::FinalResponse(content) => Some(GatewayEvent::MessageComplete {
                    session_id: sid_ev.clone(),
                    content,
                }),
                _ => None,
            };
            if let Some(ge) = mapped {
                emit_line(&out_clone, &event_note(ge)).await;
            }
        }
    });

    let opts = TurnOptions {
        session_id: Some(params.session_id.clone()),
        source: "tui_gateway".to_string(),
        model_override: ctx.model.clone(),
        cwd: ctx.cwd.clone(),
        ..TurnOptions::default()
    };
    let res = ProfileScope::run_scoped(
        Arc::clone(&ctx.profile),
        ctx.agent.run_conversation(
            &params.prompt,
            None,
            opts,
            Some(ev_tx),
            cancel,
            Some(&mut steer_rx),
        ),
    )
    .await;
    let _ = pump.await;
    ctx.active_turns.lock().await.remove(&params.session_id);

    let resp = match res {
        Ok(outcome) => RpcResponse::ok(
            id,
            json!({
                "session_id": outcome.session_id,
                "final_response": outcome.final_response
            }),
        ),
        Err(e) => RpcResponse::err(id, -32000, e.to_string()),
    };
    emit_response(&ctx.stdout, &resp).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use saif_plugins::HookRegistry;
    use saif_tools::ToolRegistry;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{duplex, AsyncReadExt, DuplexStream};

    struct Harness {
        to_server: DuplexStream,
        from_server: tokio::io::Lines<BufReader<DuplexStream>>,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
        seen_requests: Arc<Mutex<Vec<Value>>>,
        _tmp: TempDir,
        root: PathBuf,
    }

    impl Harness {
        async fn send(&mut self, v: Value) {
            self.to_server
                .write_all(format!("{v}\n").as_bytes())
                .await
                .unwrap();
        }

        async fn next_json(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.from_server.next_line())
                .await
                .expect("timed out waiting for gateway output")
                .unwrap()
                .expect("gateway closed stdout");
            serde_json::from_str(&line).unwrap()
        }

        /// Reads frames until one satisfies `pred`, returning all frames seen (matching one last).
        async fn read_until(&mut self, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
            let mut seen = Vec::new();
            loop {
                let v = self.next_json().await;
                let done = pred(&v);
                seen.push(v);
                if done {
                    return seen;
                }
            }
        }
    }

    async fn start(llm_delay: Duration) -> Harness {
        let seen_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_srv = Arc::clone(&seen_requests);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    let streaming = req["stream"] == true;
                    seen_srv.lock().await.push(req);
                    tokio::time::sleep(llm_delay).await;
                    if streaming {
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"stdio-reply\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
                        )
                            .into_response()
                    } else {
                        Json(json!({
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "stdio-reply" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                        }))
                        .into_response()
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
            model: "default-model".into(),
            base_url: Some(format!("http://{addr}/v1")),
            ..SaifConfig::default()
        });
        let agent = AgentRunner::new(
            Arc::clone(&profile),
            Arc::clone(&cfg),
            ToolRegistry::new(),
            None,
            HookRegistry::new(),
        );

        let (client_w, server_r) = duplex(1 << 16);
        let (server_w, client_r) = duplex(1 << 16);
        let server = tokio::spawn(run_tui_gateway_io(
            profile,
            cfg,
            None,
            agent,
            root.clone(),
            BufReader::new(server_r),
            server_w,
        ));
        let mut h = Harness {
            to_server: client_w,
            from_server: BufReader::new(client_r).lines(),
            server,
            seen_requests,
            _tmp: tmp,
            root,
        };
        let ready = h.next_json().await;
        assert_eq!(ready["params"]["type"], "gateway_ready");
        h
    }

    #[tokio::test]
    async fn prompt_submit_streams_events_then_response() {
        let mut h = start(Duration::from_millis(0)).await;
        h.send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "prompt.submit",
            "params": { "session_id": "s-basic", "prompt": "hello", "steer": false }
        }))
        .await;
        let frames = h.read_until(|v| v.get("id") == Some(&json!(1))).await;
        let last = frames.last().unwrap();
        assert_eq!(last["result"]["final_response"], "stdio-reply");
        assert!(frames
            .iter()
            .any(|f| f["params"]["type"] == "message_complete"));
    }

    #[tokio::test]
    async fn turn_cancel_interrupts_in_flight_prompt() {
        let mut h = start(Duration::from_secs(30)).await;
        h.send(json!({
            "jsonrpc": "2.0", "id": 10, "method": "prompt.submit",
            "params": { "session_id": "s-cancel", "prompt": "slow", "steer": false }
        }))
        .await;
        // Wait until the (slow) LLM request is in flight.
        for _ in 0..100 {
            if !h.seen_requests.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!h.seen_requests.lock().await.is_empty());

        h.send(json!({
            "jsonrpc": "2.0", "id": 11, "method": "turn.cancel",
            "params": { "session_id": "s-cancel" }
        }))
        .await;
        let frames = h.read_until(|v| v.get("id") == Some(&json!(10))).await;
        let cancel_ack = frames
            .iter()
            .find(|f| f.get("id") == Some(&json!(11)))
            .expect("turn.cancel response must arrive while prompt is running");
        assert_eq!(cancel_ack["result"]["cancelled"], true);
        assert!(frames
            .iter()
            .any(|f| f["params"]["type"] == "request_cancel"));
        let prompt_resp = frames.last().unwrap();
        assert!(prompt_resp["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("interrupted"));

        // Cancelling again reports nothing in flight.
        h.send(json!({
            "jsonrpc": "2.0", "id": 12, "method": "turn.cancel",
            "params": { "session_id": "s-cancel" }
        }))
        .await;
        let again = h.read_until(|v| v.get("id") == Some(&json!(12))).await;
        assert_eq!(again.last().unwrap()["result"]["cancelled"], false);
    }

    #[tokio::test]
    async fn steer_prompt_is_accepted_mid_turn_and_rejected_when_idle() {
        let mut h = start(Duration::from_secs(30)).await;
        h.send(json!({
            "jsonrpc": "2.0", "id": 20, "method": "prompt.submit",
            "params": { "session_id": "s-steer", "prompt": "idle steer", "steer": true }
        }))
        .await;
        let idle = h.read_until(|v| v.get("id") == Some(&json!(20))).await;
        assert_eq!(idle.last().unwrap()["result"]["steered"], false);

        h.send(json!({
            "jsonrpc": "2.0", "id": 21, "method": "prompt.submit",
            "params": { "session_id": "s-steer", "prompt": "slow", "steer": false }
        }))
        .await;
        for _ in 0..100 {
            if !h.seen_requests.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        h.send(json!({
            "jsonrpc": "2.0", "id": 22, "method": "prompt.submit",
            "params": { "session_id": "s-steer", "prompt": "turn left", "steer": true }
        }))
        .await;
        let steer = h.read_until(|v| v.get("id") == Some(&json!(22))).await;
        assert_eq!(steer.last().unwrap()["result"]["steered"], true);

        // A second non-steer submit on a busy session is refused instead of racing.
        h.send(json!({
            "jsonrpc": "2.0", "id": 23, "method": "prompt.submit",
            "params": { "session_id": "s-steer", "prompt": "again", "steer": false }
        }))
        .await;
        let busy = h.read_until(|v| v.get("id") == Some(&json!(23))).await;
        assert_eq!(busy.last().unwrap()["error"]["code"], -32001);

        h.send(json!({
            "jsonrpc": "2.0", "id": 24, "method": "turn.cancel", "params": {}
        }))
        .await;
        let frames = h.read_until(|v| v.get("id") == Some(&json!(21))).await;
        assert!(frames
            .iter()
            .any(|f| f.get("id") == Some(&json!(24)) && f["result"]["cancelled"] == true));
    }

    #[tokio::test]
    async fn session_create_honours_cwd_and_model_for_later_turns() {
        let mut h = start(Duration::from_millis(0)).await;
        let work = h.root.join("workdir");
        std::fs::create_dir_all(&work).unwrap();

        h.send(json!({
            "jsonrpc": "2.0", "id": 30, "method": "session.create",
            "params": { "cwd": work.to_string_lossy(), "model": "override-model" }
        }))
        .await;
        let created = h.read_until(|v| v.get("id") == Some(&json!(30))).await;
        let result = &created.last().unwrap()["result"];
        let sid = result["session_id"].as_str().unwrap().to_string();
        assert_eq!(result["cwd"], work.to_string_lossy().as_ref());
        assert_eq!(result["model"], "override-model");

        h.send(json!({
            "jsonrpc": "2.0", "id": 31, "method": "prompt.submit",
            "params": { "session_id": sid, "prompt": "which model?", "steer": false }
        }))
        .await;
        let frames = h.read_until(|v| v.get("id") == Some(&json!(31))).await;
        assert_eq!(
            frames.last().unwrap()["result"]["final_response"],
            "stdio-reply"
        );
        let reqs = h.seen_requests.lock().await;
        assert_eq!(reqs.last().unwrap()["model"], "override-model");
        drop(reqs);

        h.send(json!({
            "jsonrpc": "2.0", "id": 32, "method": "session.create",
            "params": { "cwd": h.root.join("missing-dir").to_string_lossy() }
        }))
        .await;
        let bad = h.read_until(|v| v.get("id") == Some(&json!(32))).await;
        assert_eq!(bad.last().unwrap()["error"]["code"], 4001);
    }

    #[tokio::test]
    async fn eof_waits_for_in_flight_turn_and_unknown_method_errors() {
        let mut h = start(Duration::from_millis(150)).await;
        h.send(json!({ "jsonrpc": "2.0", "id": 40, "method": "nope.method", "params": {} }))
            .await;
        let unknown = h.read_until(|v| v.get("id") == Some(&json!(40))).await;
        assert_eq!(unknown.last().unwrap()["error"]["code"], -32601);

        h.send(json!({
            "jsonrpc": "2.0", "id": 41, "method": "prompt.submit",
            "params": { "session_id": "s-eof", "prompt": "finish me", "steer": false }
        }))
        .await;
        h.to_server.shutdown().await.unwrap();
        let frames = h.read_until(|v| v.get("id") == Some(&json!(41))).await;
        assert_eq!(
            frames.last().unwrap()["result"]["final_response"],
            "stdio-reply"
        );
        assert!(h.server.await.unwrap().is_ok());
        let mut rest = String::new();
        let _ = h.from_server.get_mut().read_to_string(&mut rest).await;
    }
}
