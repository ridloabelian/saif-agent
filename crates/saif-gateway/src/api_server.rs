use crate::multiplex::GatewayMultiplexer;
use crate::platforms::builtin_platform_specs;
use crate::whatsapp::{constant_time_eq, verify_webhook_challenge, verify_whatsapp_signature};
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use saif_config::ProfileScope;
use saif_core::{AgentEvent, AgentRunner, TurnOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub struct GatewayHttpState {
    pub agent: AgentRunner,
    pub cwd: PathBuf,
    pub multiplexer: Option<Arc<GatewayMultiplexer>>,
}

impl GatewayHttpState {
    /// Resolve a gateway-level secret (`API_SERVER_KEY`, `WEBHOOK_SECRET`, ...) from the default
    /// multiplexed profile slot, falling back to the task-local active `ProfileScope`.
    fn gateway_secret(&self, key: &str) -> Option<String> {
        self.multiplexer
            .as_ref()
            .and_then(|mux| mux.default_secret(key))
            .or_else(|| ProfileScope::current().and_then(|p| p.secrets.get_secret(key)))
            .filter(|v| !v.trim().is_empty())
    }
}

#[derive(Debug, Deserialize)]
pub struct ChatCompletionMsg {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiChatRequest {
    pub model: Option<String>,
    pub messages: Vec<ChatCompletionMsg>,
    #[serde(default)]
    pub stream: bool,
}

#[derive(Debug, Serialize)]
pub struct WebhookAck {
    pub accepted: bool,
    pub session_id: String,
    pub response: String,
}

pub fn build_gateway_router(state: GatewayHttpState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/chat/completions", post(openai_chat_completions))
        .route("/v1/platforms", get(list_platforms))
        .route("/webhook", post(webhook_ingress))
        .route(
            "/webhooks/{platform}",
            get(platform_webhook_verify).post(platform_webhook_ingress),
        )
        .with_state(Arc::new(state))
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "service": "saif-gateway" }))
}

async fn list_platforms() -> Json<Value> {
    Json(json!({ "platforms": builtin_platform_specs() }))
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
}

fn unauthorized() -> (StatusCode, String) {
    (StatusCode::UNAUTHORIZED, "unauthorized".to_string())
}

/// `API_SERVER_KEY` gate for `/v1/chat/completions` (open when the key is unset).
fn require_api_key(
    state: &GatewayHttpState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, String)> {
    let Some(expected) = state.gateway_secret("API_SERVER_KEY") else {
        return Ok(());
    };
    match bearer_token(headers) {
        Some(got) if constant_time_eq(got.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(unauthorized()),
    }
}

/// `WEBHOOK_SECRET` gate for `/webhook` and `/webhooks/{platform}` (open when unset).
fn require_webhook_secret(
    state: &GatewayHttpState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, String)> {
    let Some(expected) = state.gateway_secret("WEBHOOK_SECRET") else {
        return Ok(());
    };
    let header_ok = headers
        .get("x-webhook-secret")
        .and_then(|v| v.to_str().ok())
        .map(|got| constant_time_eq(got.trim().as_bytes(), expected.as_bytes()))
        .unwrap_or(false);
    let bearer_ok = bearer_token(headers)
        .map(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()))
        .unwrap_or(false);
    if header_ok || bearer_ok {
        Ok(())
    } else {
        Err(unauthorized())
    }
}

/// Splits an OpenAI-style message list into `(final user prompt, extra system context)`.
///
/// - every `system` message is hoisted into the extra system prompt;
/// - earlier `user`/`assistant` turns before the final user message are rendered as a
///   transcript block appended to the extra system prompt.
fn split_chat_messages(messages: &[ChatCompletionMsg]) -> (String, Option<String>) {
    let last_user_idx = messages.iter().rposition(|m| m.role == "user");
    let prompt = last_user_idx
        .map(|i| messages[i].content.clone())
        .unwrap_or_default();

    let system_parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == "system" && !m.content.trim().is_empty())
        .map(|m| m.content.trim())
        .collect();

    let history: Vec<String> = messages
        .iter()
        .enumerate()
        .filter(|(i, m)| {
            last_user_idx.is_some_and(|last| *i < last)
                && (m.role == "user" || m.role == "assistant")
        })
        .map(|(_, m)| {
            let label = if m.role == "user" {
                "User"
            } else {
                "Assistant"
            };
            format!("{label}: {}", m.content.trim())
        })
        .collect();

    let mut sections: Vec<String> = Vec::new();
    if !system_parts.is_empty() {
        sections.push(system_parts.join("\n\n"));
    }
    if !history.is_empty() {
        sections.push(format!(
            "Prior conversation context (oldest first):\n{}",
            history.join("\n")
        ));
    }
    let extra = if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    };
    (prompt, extra)
}

fn sse_frame(payload: &Value) -> String {
    format!("data: {payload}\n\n")
}

fn chunk_payload(id: &str, model: &str, delta: Value, finish_reason: Value) -> Value {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
    })
}

async fn openai_chat_completions(
    State(state): State<Arc<GatewayHttpState>>,
    headers: HeaderMap,
    Json(req): Json<OpenAiChatRequest>,
) -> Result<Response, (StatusCode, String)> {
    require_api_key(&state, &headers)?;

    let (prompt, extra_system_prompt) = split_chat_messages(&req.messages);
    let model_label = req
        .model
        .clone()
        .unwrap_or_else(|| "saif-default".to_string());
    let opts = TurnOptions {
        source: "api_server".to_string(),
        model_override: req.model.clone(),
        extra_system_prompt,
        cwd: state.cwd.clone(),
        ..TurnOptions::default()
    };
    let completion_id = format!("chatcmpl-{}", Uuid::new_v4());

    if req.stream {
        return Ok(stream_chat_completion(
            Arc::clone(&state),
            prompt,
            opts,
            completion_id,
            model_label,
        ));
    }

    let outcome = state
        .agent
        .run_conversation(&prompt, None, opts, None, CancellationToken::new(), None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(json!({
        "id": completion_id,
        "object": "chat.completion",
        "model": model_label,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": outcome.final_response
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": outcome.usage.input_tokens,
            "completion_tokens": outcome.usage.output_tokens,
            "total_tokens": outcome.usage.input_tokens + outcome.usage.output_tokens
        }
    }))
    .into_response())
}

/// Streams `AgentEvent::ContentDelta` as `chat.completion.chunk` SSE frames terminated by `[DONE]`.
fn stream_chat_completion(
    state: Arc<GatewayHttpState>,
    prompt: String,
    opts: TurnOptions,
    completion_id: String,
    model_label: String,
) -> Response {
    let (frame_tx, frame_rx) = mpsc::unbounded_channel::<String>();
    let cancel = CancellationToken::new();

    tokio::spawn(async move {
        let send = |frame: String, cancel: &CancellationToken| {
            if frame_tx.send(frame).is_err() {
                cancel.cancel();
                false
            } else {
                true
            }
        };

        let _ = send(
            sse_frame(&chunk_payload(
                &completion_id,
                &model_label,
                json!({ "role": "assistant" }),
                Value::Null,
            )),
            &cancel,
        );

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let mut streamed_any = false;
        let result = {
            let turn = state.agent.run_conversation(
                &prompt,
                None,
                opts,
                Some(ev_tx),
                cancel.clone(),
                None,
            );
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    res = &mut turn => {
                        while let Ok(ev) = ev_rx.try_recv() {
                            if let AgentEvent::ContentDelta(d) = ev {
                                streamed_any = true;
                                let _ = send(
                                    sse_frame(&chunk_payload(
                                        &completion_id,
                                        &model_label,
                                        json!({ "content": d }),
                                        Value::Null,
                                    )),
                                    &cancel,
                                );
                            }
                        }
                        break res;
                    }
                    maybe_ev = ev_rx.recv() => {
                        if let Some(AgentEvent::ContentDelta(d)) = maybe_ev {
                            streamed_any = true;
                            let _ = send(
                                sse_frame(&chunk_payload(
                                    &completion_id,
                                    &model_label,
                                    json!({ "content": d }),
                                    Value::Null,
                                )),
                                &cancel,
                            );
                        }
                    }
                }
            }
        };

        match result {
            Ok(outcome) => {
                if !streamed_any && !outcome.final_response.is_empty() {
                    let _ = send(
                        sse_frame(&chunk_payload(
                            &completion_id,
                            &model_label,
                            json!({ "content": outcome.final_response }),
                            Value::Null,
                        )),
                        &cancel,
                    );
                }
                let _ = send(
                    sse_frame(&chunk_payload(
                        &completion_id,
                        &model_label,
                        json!({}),
                        json!("stop"),
                    )),
                    &cancel,
                );
            }
            Err(e) => {
                let _ = send(
                    sse_frame(
                        &json!({ "error": { "message": e.to_string(), "type": "server_error" } }),
                    ),
                    &cancel,
                );
            }
        }
        let _ = send("data: [DONE]\n\n".to_string(), &cancel);
    });

    let body_stream = stream::unfold(frame_rx, |mut rx| async move {
        rx.recv().await.map(|frame| {
            (
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(frame)),
                rx,
            )
        })
    });

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from_stream(body_stream),
    )
        .into_response()
}

async fn webhook_ingress(
    State(state): State<Arc<GatewayHttpState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Json<WebhookAck>, (StatusCode, String)> {
    require_webhook_secret(&state, &headers)?;
    let prompt = payload
        .get("prompt")
        .or_else(|| payload.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("Webhook trigger received.")
        .to_string();

    let opts = TurnOptions {
        source: "webhook".to_string(),
        cwd: state.cwd.clone(),
        ..TurnOptions::default()
    };

    let outcome = state
        .agent
        .run_conversation(&prompt, None, opts, None, CancellationToken::new(), None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(WebhookAck {
        accepted: true,
        session_id: outcome.session_id,
        response: outcome.final_response,
    }))
}

async fn platform_webhook_verify(
    State(state): State<Arc<GatewayHttpState>>,
    AxumPath(platform): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let p_norm = platform.trim().to_ascii_lowercase();
    if p_norm != "whatsapp" && p_norm != "whatsapp_cloud" {
        return (
            StatusCode::NOT_FOUND,
            "webhook verification unsupported for platform".to_string(),
        )
            .into_response();
    }
    let Some(expected_token) = state.gateway_secret("WHATSAPP_VERIFY_TOKEN") else {
        return (StatusCode::FORBIDDEN, "forbidden".to_string()).into_response();
    };
    match verify_webhook_challenge(
        params.get("hub.mode").map(String::as_str),
        params.get("hub.verify_token").map(String::as_str),
        params.get("hub.challenge").map(String::as_str),
        &expected_token,
    ) {
        Ok(challenge) => (StatusCode::OK, challenge).into_response(),
        Err(status) => (status, "forbidden".to_string()).into_response(),
    }
}

async fn platform_webhook_ingress(
    State(state): State<Arc<GatewayHttpState>>,
    headers: HeaderMap,
    AxumPath(platform): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_webhook_secret(&state, &headers)?;
    let p_norm = platform.trim().to_ascii_lowercase();
    if p_norm == "whatsapp" || p_norm == "whatsapp_cloud" {
        if let Some(app_secret) = state.gateway_secret("WHATSAPP_APP_SECRET") {
            let sig = headers
                .get("x-hub-signature-256")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !verify_whatsapp_signature(&app_secret, &body, sig) {
                return Err(unauthorized());
            }
        }
    }

    let payload: Value = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("invalid JSON payload: {e}"),
        )
    })?;

    if let Some(mux) = &state.multiplexer {
        let out = mux
            .handle_inbound_event(&platform, &payload, &state.cwd)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        return serde_json::to_value(&out)
            .map(Json)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    let ev = crate::platforms::parse_inbound_webhook(&platform, &payload)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "empty webhook event".to_string()))?;
    let opts = TurnOptions {
        source: ev.platform.clone(),
        cwd: state.cwd.clone(),
        ..TurnOptions::default()
    };
    let outcome = state
        .agent
        .run_conversation(&ev.text, None, opts, None, CancellationToken::new(), None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(json!({
        "accepted": true,
        "platform": ev.platform,
        "session_id": outcome.session_id,
        "chunks": [outcome.final_response]
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use saif_config::{SaifConfig, SecretScope};
    use saif_plugins::HookRegistry;
    use saif_tools::ToolRegistry;
    use std::collections::BTreeMap;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::sync::Mutex;

    fn msg(role: &str, content: &str) -> ChatCompletionMsg {
        ChatCompletionMsg {
            role: role.to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn constant_time_eq_matches_only_identical_bytes() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn split_chat_messages_hoists_system_and_history() {
        let msgs = vec![
            msg("system", "Be terse."),
            msg("user", "first question"),
            msg("assistant", "first answer"),
            msg("user", "final question"),
        ];
        let (prompt, extra) = split_chat_messages(&msgs);
        assert_eq!(prompt, "final question");
        let extra = extra.expect("extra system prompt");
        assert!(extra.starts_with("Be terse."));
        assert!(extra.contains("User: first question"));
        assert!(extra.contains("Assistant: first answer"));
        assert!(!extra.contains("final question"));

        let (p2, e2) = split_chat_messages(&[msg("user", "solo")]);
        assert_eq!(p2, "solo");
        assert!(e2.is_none());
    }

    type SeenRequests = Arc<Mutex<Vec<Value>>>;

    async fn spawn_llm(streaming: bool) -> (std::net::SocketAddr, SeenRequests) {
        let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    seen_srv.lock().await.push(req);
                    if streaming {
                        let frames = stream::unfold(0u8, |step| async move {
                            match step {
                                0 => Some((
                                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(
                                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chunkA \"},\"finish_reason\":null}]}\n\n",
                                    )),
                                    1,
                                )),
                                1 => {
                                    tokio::time::sleep(Duration::from_millis(30)).await;
                                    Some((
                                        Ok(axum::body::Bytes::from(
                                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chunkB\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n",
                                        )),
                                        2,
                                    ))
                                }
                                _ => None,
                            }
                        });
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            Body::from_stream(frames),
                        )
                            .into_response()
                    } else {
                        Json(json!({
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "plain-reply" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 3, "completion_tokens": 4 }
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
        (addr, seen)
    }

    /// Spawns the gateway router with a default-slot multiplexer carrying `secrets`.
    async fn spawn_gateway(
        tmp: &TempDir,
        llm: std::net::SocketAddr,
        secrets: BTreeMap<String, String>,
    ) -> std::net::SocketAddr {
        let root = tmp.path().to_path_buf();
        let profile = Arc::new(ProfileScope {
            profile_name: "default".into(),
            home_dir: root.clone(),
            root_dir: root.clone(),
            is_default: true,
            secrets: SecretScope::from_map(secrets, true, false),
        });
        profile.ensure_layout().unwrap();
        let cfg = Arc::new(SaifConfig {
            provider: "custom".into(),
            model: "m".into(),
            base_url: Some(format!("http://{llm}/v1")),
            ..SaifConfig::default()
        });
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    #[tokio::test]
    async fn chat_completions_requires_bearer_when_api_server_key_set() {
        let tmp = TempDir::new().unwrap();
        let (llm, _seen) = spawn_llm(false).await;
        let mut secrets = BTreeMap::new();
        secrets.insert("API_SERVER_KEY".to_string(), "k-123".to_string());
        let gw = spawn_gateway(&tmp, llm, secrets).await;
        let client = reqwest::Client::new();
        let url = format!("http://{gw}/v1/chat/completions");
        let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });

        let missing = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(missing.text().await.unwrap(), "unauthorized");

        let wrong = client
            .post(&url)
            .bearer_auth("nope")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

        let ok: Value = client
            .post(&url)
            .bearer_auth("k-123")
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ok["choices"][0]["message"]["content"], "plain-reply");
        assert_eq!(ok["usage"]["total_tokens"], 7);
    }

    #[tokio::test]
    async fn chat_completions_open_without_api_server_key() {
        let tmp = TempDir::new().unwrap();
        let (llm, _seen) = spawn_llm(false).await;
        let gw = spawn_gateway(&tmp, llm, BTreeMap::new()).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{gw}/v1/chat/completions"))
            .json(&json!({ "messages": [{ "role": "user", "content": "hi" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn webhooks_require_secret_header_or_bearer() {
        let tmp = TempDir::new().unwrap();
        let (llm, _seen) = spawn_llm(false).await;
        let mut secrets = BTreeMap::new();
        secrets.insert("WEBHOOK_SECRET".to_string(), "whsec".to_string());
        let gw = spawn_gateway(&tmp, llm, secrets).await;
        let client = reqwest::Client::new();
        let body = json!({ "prompt": "ping" });

        for path in ["/webhook", "/webhooks/webhook"] {
            let url = format!("http://{gw}{path}");
            let payload = if path == "/webhook" {
                body.clone()
            } else {
                json!({ "chat_id": "c1", "text": "ping" })
            };
            let denied = client.post(&url).json(&payload).send().await.unwrap();
            assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED, "{path}");
            let bad = client
                .post(&url)
                .header("x-webhook-secret", "wrong")
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status(), reqwest::StatusCode::UNAUTHORIZED, "{path}");
            let via_header = client
                .post(&url)
                .header("x-webhook-secret", "whsec")
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(via_header.status(), reqwest::StatusCode::OK, "{path}");
            let via_bearer = client
                .post(&url)
                .bearer_auth("whsec")
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(via_bearer.status(), reqwest::StatusCode::OK, "{path}");
        }
    }

    #[tokio::test]
    async fn chat_completions_forward_system_and_history_into_system_prompt() {
        let tmp = TempDir::new().unwrap();
        let (llm, seen) = spawn_llm(false).await;
        let gw = spawn_gateway(&tmp, llm, BTreeMap::new()).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{gw}/v1/chat/completions"))
            .json(&json!({
                "messages": [
                    { "role": "system", "content": "ALWAYS-ANSWER-IN-HAIKU" },
                    { "role": "user", "content": "earlier-question" },
                    { "role": "assistant", "content": "earlier-answer" },
                    { "role": "user", "content": "latest-question" }
                ]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let reqs = seen.lock().await;
        let msgs = reqs[0]["messages"].as_array().unwrap();
        let sys = msgs[0]["content"].as_str().unwrap();
        assert!(sys.contains("ALWAYS-ANSWER-IN-HAIKU"));
        assert!(sys.contains("User: earlier-question"));
        assert!(sys.contains("Assistant: earlier-answer"));
        assert_eq!(msgs.last().unwrap()["content"], "latest-question");
    }

    #[tokio::test]
    async fn chat_completions_stream_emits_sse_chunks_and_done() {
        let tmp = TempDir::new().unwrap();
        let (llm, _seen) = spawn_llm(true).await;
        let gw = spawn_gateway(&tmp, llm, BTreeMap::new()).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{gw}/v1/chat/completions"))
            .json(&json!({
                "stream": true,
                "messages": [{ "role": "user", "content": "stream please" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        let text = resp.text().await.unwrap();
        assert!(text.contains("chat.completion.chunk"));
        let a = text.find("chunkA ").expect("chunkA delta");
        let b = text.find("chunkB").expect("chunkB delta");
        assert!(a < b);
        assert!(text.contains("\"finish_reason\":\"stop\""));
        assert!(text.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn whatsapp_webhook_get_challenge_validates_verify_token() {
        let tmp = TempDir::new().unwrap();
        let (llm, _seen) = spawn_llm(false).await;
        let mut secrets = BTreeMap::new();
        secrets.insert(
            "WHATSAPP_VERIFY_TOKEN".to_string(),
            "meta-verify-123".to_string(),
        );
        let gw = spawn_gateway(&tmp, llm, secrets).await;
        let client = reqwest::Client::new();

        for path in ["whatsapp", "whatsapp_cloud"] {
            let ok = client
                .get(format!(
                    "http://{gw}/webhooks/{path}?hub.mode=subscribe&hub.verify_token=meta-verify-123&hub.challenge=ch_ok_42"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(ok.status(), reqwest::StatusCode::OK, "{path}");
            assert_eq!(ok.text().await.unwrap(), "ch_ok_42");

            let bad_tok = client
                .get(format!(
                    "http://{gw}/webhooks/{path}?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=ch_ok_42"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(bad_tok.status(), reqwest::StatusCode::FORBIDDEN, "{path}");
        }

        let unsupported = client
            .get(format!(
                "http://{gw}/webhooks/discord?hub.mode=subscribe&hub.verify_token=meta-verify-123&hub.challenge=1"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(unsupported.status(), reqwest::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn whatsapp_webhook_post_verifies_hmac_before_json_and_dispatches() {
        let tmp = TempDir::new().unwrap();
        let (llm, seen) = spawn_llm(false).await;
        let mut secrets = BTreeMap::new();
        secrets.insert(
            "WHATSAPP_APP_SECRET".to_string(),
            "wa-secret-99".to_string(),
        );
        let gw = spawn_gateway(&tmp, llm, secrets).await;
        let client = reqwest::Client::new();
        let url = format!("http://{gw}/webhooks/whatsapp_cloud");

        // Invalid JSON with missing signature MUST return 401 (verified before JSON parse), not 400.
        let missing_sig = client
            .post(&url)
            .body("{not-valid-json")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_sig.status(), reqwest::StatusCode::UNAUTHORIZED);

        let payload = br#"{"entry":[{"changes":[{"value":{"messages":[{"from":"628111222","text":{"body":"halo meta"}}]}}]}]}"#;
        let bad_sig = client
            .post(&url)
            .header(
                "x-hub-signature-256",
                "sha256=0000000000000000000000000000000000000000000000000000000000000000",
            )
            .body(payload.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(bad_sig.status(), reqwest::StatusCode::UNAUTHORIZED);

        let sig = format!(
            "sha256={}",
            hex::encode(crate::whatsapp::hmac_sha256(b"wa-secret-99", payload))
        );
        let ok = client
            .post(&url)
            .header("x-hub-signature-256", sig)
            .body(payload.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), reqwest::StatusCode::OK);
        let body: Value = ok.json().await.unwrap();
        assert_eq!(body["accepted"], true);
        assert_eq!(
            body["identity"]["session_key"],
            "agent:main:whatsapp_cloud:628111222"
        );

        let reqs = seen.lock().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0]["messages"].as_array().unwrap().last().unwrap()["content"],
            "halo meta"
        );
    }
}
