use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap};
use axum::response::IntoResponse;
use axum::routing::{patch, post};
use axum::{Json, Router};
use futures_util::{stream, SinkExt, StreamExt};
use saif_config::{SaifConfig, SecretScope};
use saif_core::AgentRunner;
use saif_gateway::{
    build_gateway_router, hmac_sha256, DiscordGatewayAdapter, GatewayHttpState, GatewayMultiplexer,
    SlackSocketAdapter, DISCORD_DEFAULT_INTENTS,
};
use saif_plugins::HookRegistry;
use saif_tools::ToolRegistry;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_util::sync::CancellationToken;

fn build_test_agent(
    tmp: &TempDir,
    llm_base_url: String,
    secrets: BTreeMap<String, String>,
) -> (Arc<SaifConfig>, Arc<saif_config::ProfileScope>, AgentRunner) {
    let root = tmp.path().to_path_buf();
    let profile = Arc::new(saif_config::ProfileScope {
        profile_name: "default".into(),
        home_dir: root.clone(),
        root_dir: root,
        is_default: true,
        secrets: SecretScope::from_map(secrets, true, false),
    });
    profile.ensure_layout().unwrap();
    let cfg = Arc::new(SaifConfig {
        provider: "custom".into(),
        model: "m".into(),
        base_url: Some(llm_base_url),
        ..SaifConfig::default()
    });
    let agent = AgentRunner::new(
        Arc::clone(&profile),
        Arc::clone(&cfg),
        ToolRegistry::new(),
        None,
        HookRegistry::new(),
    );
    (cfg, profile, agent)
}

async fn spawn_mock_llm() -> std::net::SocketAddr {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(req): Json<Value>| async move {
            let prompt = req["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .and_then(|m| m["content"].as_str())
                .unwrap_or("")
                .to_string();
            let stream_mode = req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);

            if prompt == "slow-turn" {
                tokio::time::sleep(Duration::from_millis(320)).await;
            }

            let reply = if prompt == "long-reply" {
                "D".repeat(2500)
            } else if prompt == "long-slack" {
                "S".repeat(4500)
            } else {
                format!("echo:{prompt}")
            };

            if stream_mode {
                let first_chunk = if prompt == "stream-me" || prompt == "stream-slack" {
                    "Part1-streaming-preview-frame-long ".to_string()
                } else {
                    reply.clone()
                };
                let second_chunk = if prompt == "stream-me" || prompt == "stream-slack" {
                    "Part2".to_string()
                } else {
                    String::new()
                };

                let frames = stream::unfold(0u8, move |step| {
                    let c1 = first_chunk.clone();
                    let c2 = second_chunk.clone();
                    async move {
                        match step {
                            0 => Some((
                                Ok::<_, std::convert::Infallible>(Bytes::from(format!(
                                    "data: {}\n\n",
                                    json!({"choices":[{"index":0,"delta":{"content":c1},"finish_reason":null}]})
                                ))),
                                1,
                            )),
                            1 => {
                                tokio::time::sleep(Duration::from_millis(260)).await;
                                let delta = if c2.is_empty() {
                                    json!({})
                                } else {
                                    json!({"content": c2})
                                };
                                Some((
                                    Ok(Bytes::from(format!(
                                        "data: {}\n\ndata: [DONE]\n\n",
                                        json!({"choices":[{"index":0,"delta":delta,"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3}})
                                    ))),
                                    2,
                                ))
                            }
                            _ => None,
                        }
                    }
                });
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(frames),
                )
                    .into_response()
            } else {
                Json(json!({
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": reply },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                }))
                .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

#[derive(Default)]
struct DiscordMockRestState {
    next_id: usize,
    created: Vec<(String, String)>,        // (channel_id, content)
    edited: Vec<(String, String, String)>, // (channel_id, msg_id, content)
}

#[tokio::test]
async fn discord_gateway_ws_streaming_queue_reconnect_and_approval_e2e() {
    let tmp = TempDir::new().unwrap();
    let llm_addr = spawn_mock_llm().await;
    let (_cfg, _profile, agent) =
        build_test_agent(&tmp, format!("http://{llm_addr}/v1"), BTreeMap::new());

    let rest_state = Arc::new(Mutex::new(DiscordMockRestState::default()));
    let rest_app = Router::new()
        .route(
            "/channels/{channel_id}/messages",
            post(
                |State(st): State<Arc<Mutex<DiscordMockRestState>>>,
                 AxumPath(channel_id): AxumPath<String>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bot disc-bot-tok")
                    );
                    let mut g = st.lock().unwrap();
                    g.next_id += 1;
                    let mid = format!("dmsg-{}", g.next_id);
                    let content = body["content"].as_str().unwrap_or("").to_string();
                    g.created.push((channel_id, content));
                    Json(json!({ "id": mid }))
                },
            ),
        )
        .route(
            "/channels/{channel_id}/messages/{msg_id}",
            patch(
                |State(st): State<Arc<Mutex<DiscordMockRestState>>>,
                 AxumPath((channel_id, msg_id)): AxumPath<(String, String)>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bot disc-bot-tok")
                    );
                    let content = body["content"].as_str().unwrap_or("").to_string();
                    st.lock()
                        .unwrap()
                        .edited
                        .push((channel_id, msg_id.clone(), content));
                    Json(json!({ "id": msg_id }))
                },
            ),
        )
        .with_state(Arc::clone(&rest_state));

    let rest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rest_addr = rest_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(rest_listener, rest_app).await;
    });

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let ws_events_srv = Arc::clone(&ws_events);
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_count_srv = Arc::clone(&conn_count);

    tokio::spawn(async move {
        // Accept connection #1 -> Hello(35ms) -> read Identify & Heartbeat -> send Op 7 Reconnect
        if let Ok((stream1, _)) = ws_listener.accept().await {
            conn_count_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = accept_async(stream1).await.unwrap();
            ws.send(WsMsg::Text(
                json!({ "op": 10, "d": { "heartbeat_interval": 35 } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let mut saw_identify = false;
            let mut saw_hb = false;
            while let Some(Ok(msg)) = ws.next().await {
                if let WsMsg::Text(txt) = msg {
                    let v: Value = serde_json::from_str(&txt).unwrap();
                    ws_events_srv.lock().unwrap().push(v.clone());
                    if v["op"] == 2 {
                        saw_identify = true;
                    } else if v["op"] == 1 {
                        saw_hb = true;
                    }
                    if saw_identify && saw_hb {
                        ws.send(WsMsg::Text(
                            json!({ "op": 7, "d": null }).to_string().into(),
                        ))
                        .await
                        .unwrap();
                        break;
                    }
                }
            }
        }

        // Accept connection #2 -> Hello(5000ms) -> read Identify -> dispatch test events
        if let Ok((stream2, _)) = ws_listener.accept().await {
            conn_count_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = accept_async(stream2).await.unwrap();
            ws.send(WsMsg::Text(
                json!({ "op": 10, "d": { "heartbeat_interval": 5000 } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            // Wait for Op 2 Identify
            while let Some(Ok(msg)) = ws.next().await {
                if let WsMsg::Text(txt) = msg {
                    let v: Value = serde_json::from_str(&txt).unwrap();
                    ws_events_srv.lock().unwrap().push(v.clone());
                    if v["op"] == 2 {
                        break;
                    }
                }
            }

            // Ignored frames (bot, unauthorized, empty)
            for ignored in [
                json!({ "op": 0, "s": 1, "t": "MESSAGE_CREATE", "d": { "channel_id": "c-bot", "author": { "id": "b1", "bot": true }, "content": "bot-loop" } }),
                json!({ "op": 0, "s": 2, "t": "MESSAGE_CREATE", "d": { "channel_id": "c-bad", "author": { "id": "intruder" }, "content": "unauthorized" } }),
                json!({ "op": 0, "s": 3, "t": "MESSAGE_CREATE", "d": { "channel_id": "c-empty", "author": { "id": "user-1" }, "content": "   " } }),
            ] {
                ws.send(WsMsg::Text(ignored.to_string().into()))
                    .await
                    .unwrap();
            }

            // 1) Streamed DM
            ws.send(WsMsg::Text(
                json!({
                    "op": 0,
                    "s": 10,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "channel_id": "dm-chan",
                        "author": { "id": "user-1" },
                        "content": "stream-me"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 2) >2000 char reply in guild channel
            ws.send(WsMsg::Text(
                json!({
                    "op": 0,
                    "s": 11,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "channel_id": "ch-long",
                        "guild_id": "g-1",
                        "author": { "id": "user-1" },
                        "content": "long-reply"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3) Slow turn + queued message + /queue + /approve
            ws.send(WsMsg::Text(
                json!({
                    "op": 0,
                    "s": 12,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "channel_id": "ch-q",
                        "guild_id": "g-1",
                        "author": { "id": "user-1" },
                        "content": "slow-turn"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            ws.send(WsMsg::Text(
                json!({
                    "op": 0,
                    "s": 13,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "channel_id": "ch-q",
                        "guild_id": "g-1",
                        "author": { "id": "user-1" },
                        "content": "queued-discord"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            ws.send(WsMsg::Text(
                json!({
                    "op": 0,
                    "s": 14,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "channel_id": "ch-q",
                        "guild_id": "g-1",
                        "author": { "id": "user-1" },
                        "content": "/queue"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(WsMsg::Text(
                json!({
                    "op": 0,
                    "s": 15,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "channel_id": "ch-q",
                        "guild_id": "g-1",
                        "author": { "id": "user-1" },
                        "content": "/approve apr-42"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Ask server-initiated Op 1 Heartbeat to verify `s: 15` tracking
            ws.send(WsMsg::Text(
                json!({ "op": 1, "d": null }).to_string().into(),
            ))
            .await
            .unwrap();

            while let Some(Ok(msg)) = ws.next().await {
                if let WsMsg::Text(txt) = msg {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        ws_events_srv.lock().unwrap().push(v);
                    }
                } else if matches!(msg, WsMsg::Close(_)) {
                    break;
                }
            }
        }
    });

    let shutdown = CancellationToken::new();
    let stop_tok = shutdown.clone();
    let home = tmp.path().to_path_buf();
    let cwd = tmp.path().to_path_buf();

    let handle = tokio::spawn(async move {
        let mut adapter = DiscordGatewayAdapter::new(
            "disc-bot-tok".into(),
            "default".into(),
            false,
            vec!["user-1".into()],
        )
        .with_gateway_url(format!("ws://{ws_addr}"))
        .with_api_base(format!("http://{rest_addr}"))
        .with_home_dir(home)
        .with_approval_control_callback(Arc::new(|_home, sid, approved, req| {
            format!("hook:{sid}:{approved}:{}", req.unwrap_or("-"))
        }))
        .with_approval_notifier_callback(Arc::new(|_home, sid, send_notice| {
            if sid.contains("ch-q") {
                send_notice("Approval needed for ch-q".to_string());
            }
            None
        }));

        adapter.run_polling_with_cancel(agent, cwd, stop_tok).await
    });

    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = rest_state.lock().unwrap();
        let has_stream_final = st.edited.iter().any(|(c, _, txt)| {
            c == "dm-chan" && txt.contains("Part1-streaming-preview-frame-long Part2")
        });
        let has_long = st
            .created
            .iter()
            .filter(|(c, _)| c == "ch-long")
            .map(|(_, t)| t.chars().count())
            .sum::<usize>()
            + st.edited
                .iter()
                .filter(|(c, _, _)| c == "ch-long")
                .map(|(_, _, t)| t.chars().count())
                .sum::<usize>()
            >= 2500;
        let has_approve = st
            .created
            .iter()
            .any(|(c, t)| c == "ch-q" && t == "hook:agent:main:discord:ch-q:true:apr-42");
        let q_drained = st
            .created
            .iter()
            .any(|(c, t)| c == "ch-q" && t.contains("echo:queued-discord"))
            || st
                .edited
                .iter()
                .any(|(c, _, t)| c == "ch-q" && t.contains("echo:queued-discord"));
        if has_stream_final && has_long && has_approve && q_drained {
            break;
        }
    }

    shutdown.cancel();
    let res = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(res.is_ok(), "{res:?}");

    assert_eq!(
        conn_count.load(Ordering::SeqCst),
        2,
        "expected Op 7 reconnect"
    );
    {
        let frames = ws_events.lock().unwrap();
        let identifies: Vec<&Value> = frames.iter().filter(|v| v["op"] == 2).collect();
        assert_eq!(identifies.len(), 2);
        assert_eq!(identifies[0]["d"]["token"], "disc-bot-tok");
        assert_eq!(identifies[0]["d"]["intents"], DISCORD_DEFAULT_INTENTS);
        assert!(frames.iter().any(|v| v["op"] == 1 && v["d"].is_null()));
        assert!(
            frames.iter().any(|v| v["op"] == 1 && v["d"] == 15),
            "expected heartbeat tracking seq 15: {frames:?}"
        );
    }

    let st = rest_state.lock().unwrap();
    assert!(!st
        .created
        .iter()
        .any(|(c, _)| c == "c-bot" || c == "c-bad" || c == "c-empty"));
    assert!(st
        .edited
        .iter()
        .any(|(c, _, t)| c == "dm-chan" && t.contains("Part1-streaming-preview-frame-long Part2")));

    let long_parts: Vec<&str> = st
        .created
        .iter()
        .filter(|(c, _)| c == "ch-long")
        .map(|(_, t)| t.as_str())
        .chain(
            st.edited
                .iter()
                .filter(|(c, _, _)| c == "ch-long")
                .map(|(_, _, t)| t.as_str()),
        )
        .collect();
    assert!(
        long_parts.iter().any(|p| p.chars().count() == 2000)
            && long_parts.iter().any(|p| p.chars().count() == 500),
        "expected 2000-char chunking for Discord, got lengths: {:?}",
        long_parts
            .iter()
            .map(|p| p.chars().count())
            .collect::<Vec<_>>()
    );

    assert!(st
        .created
        .iter()
        .any(|(c, t)| c == "ch-q" && t == "Queued (position 1)..."));
    assert!(st
        .created
        .iter()
        .any(|(c, t)| c == "ch-q" && t == "Queued messages: 1"));
    assert!(st
        .created
        .iter()
        .any(|(c, t)| c == "ch-q" && t == "Approval needed for ch-q"));
    assert!(st
        .created
        .iter()
        .any(|(c, t)| c == "ch-q" && t == "hook:agent:main:discord:ch-q:true:apr-42"));
    assert!(
        st.created
            .iter()
            .any(|(c, t)| c == "ch-q" && t.contains("echo:queued-discord"))
            || st
                .edited
                .iter()
                .any(|(c, _, t)| c == "ch-q" && t.contains("echo:queued-discord"))
    );
}

#[derive(Default)]
struct SlackMockRestState {
    open_calls: usize,
    next_ts: usize,
    posted: Vec<Value>,
    updated: Vec<Value>,
}

#[tokio::test]
async fn slack_socket_mode_ack_disconnect_streaming_thread_and_approval_e2e() {
    let tmp = TempDir::new().unwrap();
    let llm_addr = spawn_mock_llm().await;
    let (_cfg, _profile, agent) =
        build_test_agent(&tmp, format!("http://{llm_addr}/v1"), BTreeMap::new());

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();

    let rest_state = Arc::new(Mutex::new(SlackMockRestState::default()));
    let ws_url_for_open = format!("ws://{ws_addr}");
    let rest_app = Router::new()
        .route(
            "/apps.connections.open",
            post({
                let ws_url = ws_url_for_open.clone();
                move |State(st): State<Arc<Mutex<SlackMockRestState>>>, headers: HeaderMap| {
                    let ws_url = ws_url.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer xapp-test-1")
                        );
                        st.lock().unwrap().open_calls += 1;
                        Json(json!({ "ok": true, "url": ws_url }))
                    }
                }
            }),
        )
        .route(
            "/chat.postMessage",
            post(
                |State(st): State<Arc<Mutex<SlackMockRestState>>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer xoxb-test-1")
                    );
                    let mut g = st.lock().unwrap();
                    g.next_ts += 1;
                    let ts = format!("1700000000.{:06}", g.next_ts);
                    g.posted.push(body);
                    Json(json!({ "ok": true, "ts": ts }))
                },
            ),
        )
        .route(
            "/chat.update",
            post(
                |State(st): State<Arc<Mutex<SlackMockRestState>>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer xoxb-test-1")
                    );
                    let ts = body["ts"].as_str().unwrap_or("").to_string();
                    st.lock().unwrap().updated.push(body);
                    Json(json!({ "ok": true, "ts": ts }))
                },
            ),
        )
        .with_state(Arc::clone(&rest_state));

    let rest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rest_addr = rest_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(rest_listener, rest_app).await;
    });

    let acked_envelopes = Arc::new(Mutex::new(Vec::<String>::new()));
    let acked_srv = Arc::clone(&acked_envelopes);

    tokio::spawn(async move {
        // Connection #1: hello -> disconnect (must ACK envelope and reconnect)
        if let Ok((stream1, _)) = ws_listener.accept().await {
            let mut ws = accept_async(stream1).await.unwrap();
            ws.send(WsMsg::Text(json!({ "type": "hello" }).to_string().into()))
                .await
                .unwrap();
            ws.send(WsMsg::Text(
                json!({ "type": "disconnect", "envelope_id": "env-disc", "reason": "refresh" })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if let WsMsg::Text(txt) = msg {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        if let Some(id) = v.get("envelope_id").and_then(|x| x.as_str()) {
                            acked_srv.lock().unwrap().push(id.to_string());
                            break;
                        }
                    }
                }
            }
        }

        // Connection #2: filtered events + threaded app_mention + 4500-char chunk + busy queue + /deny
        if let Ok((stream2, _)) = ws_listener.accept().await {
            let mut ws = accept_async(stream2).await.unwrap();
            ws.send(WsMsg::Text(json!({ "type": "hello" }).to_string().into()))
                .await
                .unwrap();

            let frames = vec![
                json!({
                    "type": "events_api",
                    "envelope_id": "env-bot",
                    "payload": { "event": { "type": "message", "bot_id": "B9", "channel": "C1", "user": "U1", "text": "bot" } }
                }),
                json!({
                    "type": "events_api",
                    "envelope_id": "env-sub",
                    "payload": { "event": { "type": "message", "subtype": "message_changed", "channel": "C1", "user": "U1", "text": "edit" } }
                }),
                json!({
                    "type": "events_api",
                    "envelope_id": "env-unauth",
                    "payload": { "event": { "type": "message", "channel": "C1", "user": "U-BAD", "text": "no" } }
                }),
                json!({
                    "type": "events_api",
                    "envelope_id": "env-thread",
                    "payload": {
                        "event": {
                            "type": "app_mention",
                            "channel": "C-TH",
                            "user": "U-OK",
                            "thread_ts": "1700.55",
                            "text": "stream-slack"
                        }
                    }
                }),
                json!({
                    "type": "events_api",
                    "envelope_id": "env-long",
                    "payload": {
                        "event": {
                            "type": "message",
                            "channel": "C-LONG",
                            "user": "U-OK",
                            "text": "long-slack"
                        }
                    }
                }),
                json!({
                    "type": "events_api",
                    "envelope_id": "env-slow",
                    "payload": {
                        "event": {
                            "type": "message",
                            "channel": "C-Q",
                            "user": "U-OK",
                            "text": "slow-turn"
                        }
                    }
                }),
            ];
            for f in frames {
                ws.send(WsMsg::Text(f.to_string().into())).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            for f in [
                json!({
                    "type": "events_api",
                    "envelope_id": "env-queued",
                    "payload": { "event": { "type": "message", "channel": "C-Q", "user": "U-OK", "text": "queued-slack" } }
                }),
                json!({
                    "type": "events_api",
                    "envelope_id": "env-deny",
                    "payload": { "event": { "type": "message", "channel": "C-Q", "user": "U-OK", "text": "/deny apr-77" } }
                }),
            ] {
                ws.send(WsMsg::Text(f.to_string().into())).await.unwrap();
            }

            while let Some(Ok(msg)) = ws.next().await {
                if let WsMsg::Text(txt) = msg {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        if let Some(id) = v.get("envelope_id").and_then(|x| x.as_str()) {
                            acked_srv.lock().unwrap().push(id.to_string());
                        }
                    }
                } else if matches!(msg, WsMsg::Close(_)) {
                    break;
                }
            }
        }
    });

    let shutdown = CancellationToken::new();
    let stop_tok = shutdown.clone();
    let home = tmp.path().to_path_buf();
    let cwd = tmp.path().to_path_buf();

    let handle = tokio::spawn(async move {
        let mut adapter = SlackSocketAdapter::new(
            "xapp-test-1".into(),
            "xoxb-test-1".into(),
            "default".into(),
            false,
            vec!["U-OK".into()],
        )
        .with_api_base(format!("http://{rest_addr}"))
        .with_home_dir(home)
        .with_approval_control_callback(Arc::new(|_home, sid, approved, req| {
            format!("slack-hook:{sid}:{approved}:{}", req.unwrap_or("-"))
        }))
        .with_approval_notifier_callback(Arc::new(|_home, sid, send_notice| {
            if sid.contains("C-Q") {
                send_notice("Approval needed for C-Q".to_string());
            }
            None
        }));

        adapter.run_polling_with_cancel(agent, cwd, stop_tok).await
    });

    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = rest_state.lock().unwrap();
        let has_thread_final = st.updated.iter().any(|u| {
            u["channel"] == "C-TH"
                && u["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Part1-streaming-preview-frame-long Part2"))
        });
        let has_long = st
            .posted
            .iter()
            .chain(st.updated.iter())
            .filter(|m| m["channel"] == "C-LONG")
            .filter_map(|m| m["text"].as_str())
            .any(|s| s.chars().count() == 500);
        let has_deny = st.posted.iter().any(|m| {
            m["channel"] == "C-Q" && m["text"] == "slack-hook:agent:main:slack:C-Q:false:apr-77"
        });
        let q_drained = st.posted.iter().chain(st.updated.iter()).any(|m| {
            m["channel"] == "C-Q"
                && m["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("echo:queued-slack"))
        });
        if has_thread_final && has_long && has_deny && q_drained {
            break;
        }
    }

    shutdown.cancel();
    let res = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(res.is_ok(), "{res:?}");

    {
        let acks = acked_envelopes.lock().unwrap();
        for required in [
            "env-disc",
            "env-bot",
            "env-sub",
            "env-unauth",
            "env-thread",
            "env-long",
            "env-slow",
            "env-queued",
            "env-deny",
        ] {
            assert!(
                acks.iter().any(|a| a == required),
                "missing ACK for {required}: {acks:?}"
            );
        }
    }

    let st = rest_state.lock().unwrap();
    assert_eq!(
        st.open_calls, 2,
        "expected disconnect reconnect calling apps.connections.open twice"
    );
    assert!(!st.posted.iter().any(|m| m["channel"] == "C1"));
    assert!(st
        .posted
        .iter()
        .any(|m| m["channel"] == "C-TH" && m["thread_ts"] == "1700.55"));

    let long_lens: Vec<usize> = st
        .posted
        .iter()
        .chain(st.updated.iter())
        .filter(|m| m["channel"] == "C-LONG")
        .filter_map(|m| m["text"].as_str())
        .map(|s| s.chars().count())
        .collect();
    assert!(
        long_lens.contains(&4000) && long_lens.contains(&500),
        "expected 4000-char chunking for Slack, got lengths: {long_lens:?}"
    );

    assert!(st
        .posted
        .iter()
        .any(|m| m["channel"] == "C-Q" && m["text"] == "Queued (position 1)..."));
    assert!(st
        .posted
        .iter()
        .any(|m| m["channel"] == "C-Q" && m["text"] == "Approval needed for C-Q"));
    assert!(st
        .posted
        .iter()
        .any(|m| m["channel"] == "C-Q"
            && m["text"] == "slack-hook:agent:main:slack:C-Q:false:apr-77"));
}

#[tokio::test]
async fn whatsapp_cloud_webhook_to_graph_api_v21_outbound_e2e() {
    let tmp = TempDir::new().unwrap();
    let llm_addr = spawn_mock_llm().await;

    type GraphHits = Arc<Mutex<Vec<(String, Value)>>>;
    let graph_hits: GraphHits = Arc::new(Mutex::new(Vec::new()));
    let graph_srv = Router::new()
        .route(
            "/v21.0/{phone_id}/messages",
            post(
                |State(hits): State<GraphHits>,
                 AxumPath(phone_id): AxumPath<String>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer wa-live-token")
                    );
                    hits.lock().unwrap().push((phone_id, body));
                    Json(json!({ "messaging_product": "whatsapp", "messages": [{ "id": "wamid.1" }] }))
                },
            ),
        )
        .with_state(Arc::clone(&graph_hits));
    let graph_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let graph_addr = graph_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(graph_listener, graph_srv).await;
    });

    let mut secrets = BTreeMap::new();
    secrets.insert("WHATSAPP_VERIFY_TOKEN".into(), "wa-vt-1".into());
    secrets.insert("WHATSAPP_APP_SECRET".into(), "wa-app-sec-1".into());
    secrets.insert("WHATSAPP_ACCESS_TOKEN".into(), "wa-live-token".into());
    secrets.insert("WHATSAPP_PHONE_NUMBER_ID".into(), "100200300".into());
    secrets.insert("WHATSAPP_API_BASE".into(), format!("http://{graph_addr}"));

    let root = tmp.path().to_path_buf();
    let profile = Arc::new(saif_config::ProfileScope {
        profile_name: "default".into(),
        home_dir: root.clone(),
        root_dir: root.clone(),
        is_default: true,
        secrets: SecretScope::from_map(secrets, true, false),
    });
    profile.ensure_layout().unwrap();
    let mut cfg_val = SaifConfig {
        provider: "custom".into(),
        model: "m".into(),
        base_url: Some(format!("http://{llm_addr}/v1")),
        ..SaifConfig::default()
    };
    cfg_val.gateway.deliver_outbound_webhooks = true;
    let cfg = Arc::new(cfg_val);
    let agent = AgentRunner::new(
        Arc::clone(&profile),
        Arc::clone(&cfg),
        ToolRegistry::new(),
        None,
        HookRegistry::new(),
    );
    let mut mux = GatewayMultiplexer::new("default");
    mux.add_slot(profile, cfg, agent.clone());
    let app = build_gateway_router(GatewayHttpState {
        agent,
        cwd: root,
        multiplexer: Some(Arc::new(mux)),
    });
    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(gw_listener, app).await;
    });

    let client = reqwest::Client::new();
    let verify_resp = client
        .get(format!(
            "http://{gw_addr}/webhooks/whatsapp_cloud?hub.mode=subscribe&hub.verify_token=wa-vt-1&hub.challenge=987654"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(verify_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(verify_resp.text().await.unwrap(), "987654");

    let raw_payload = br#"{"object":"whatsapp_business_account","entry":[{"changes":[{"value":{"messages":[{"from":"628777888999","text":{"body":"cek wa cloud"}}]}}]}]}"#;
    let sig = format!(
        "sha256={}",
        hex::encode(hmac_sha256(b"wa-app-sec-1", raw_payload))
    );
    let post_resp = client
        .post(format!("http://{gw_addr}/webhooks/whatsapp_cloud"))
        .header("x-hub-signature-256", sig)
        .body(raw_payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), reqwest::StatusCode::OK);
    let ack: Value = post_resp.json().await.unwrap();
    assert_eq!(ack["outbound_dispatched"], true);

    let hits = graph_hits.lock().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, "100200300");
    assert_eq!(
        hits[0].1,
        json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": "628777888999",
            "type": "text",
            "text": {
                "preview_url": false,
                "body": "echo:cek wa cloud"
            }
        })
    );
}
