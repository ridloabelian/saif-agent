use crate::guards::{
    execute_control_command, register_approval_notifier, ApprovalHooks, BusyDecision,
    BusyMessageGuard, ControlCommand,
};
use crate::identity::RoutingIdentity;
use crate::platforms::chunk_for_platform;
use crate::streaming::{DeliveryAction, StreamDraftController};
use reqwest::Client;
use saif_config::ProfileScope;
use saif_core::{AgentEvent, AgentRunner, TurnOptions};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Transport abstraction for live streaming adapters (Telegram, Discord, Slack).
#[derive(Clone)]
pub(crate) enum ChatTransport {
    Telegram {
        client: Client,
        base: String,
        chat_id: String,
    },
    Discord {
        client: Client,
        api_base: String,
        token: String,
        channel_id: String,
    },
    Slack {
        client: Client,
        api_base: String,
        bot_token: String,
        channel_id: String,
        thread_ts: Option<String>,
    },
}

impl ChatTransport {
    pub(crate) fn source(&self) -> &'static str {
        match self {
            Self::Telegram { .. } => "telegram",
            Self::Discord { .. } => "discord",
            Self::Slack { .. } => "slack",
        }
    }

    pub(crate) fn max_chars(&self) -> usize {
        match self {
            Self::Telegram { .. } => 4096,
            Self::Discord { .. } => 2000,
            Self::Slack { .. } => 4000,
        }
    }

    pub(crate) async fn deliver(&self, action: DeliveryAction) -> Result<Option<String>, String> {
        let max_chars = self.max_chars();
        match self {
            Self::Telegram {
                client,
                base,
                chat_id,
            } => deliver_telegram(client, base, chat_id, action, max_chars).await,
            Self::Discord {
                client,
                api_base,
                token,
                channel_id,
            } => deliver_discord(client, api_base, token, channel_id, action, max_chars).await,
            Self::Slack {
                client,
                api_base,
                bot_token,
                channel_id,
                thread_ts,
            } => {
                deliver_slack(
                    client,
                    api_base,
                    bot_token,
                    channel_id,
                    thread_ts.as_deref(),
                    action,
                    max_chars,
                )
                .await
            }
        }
    }
}

fn truncate_to_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

async fn deliver_telegram(
    client: &Client,
    base: &str,
    chat_id: &str,
    action: DeliveryAction,
    max_chars: usize,
) -> Result<Option<String>, String> {
    match action {
        DeliveryAction::SendMessage { text } | DeliveryAction::InterimSend { text } => {
            let resp = client
                .post(format!("{base}/sendMessage"))
                .json(&json!({ "chat_id": chat_id, "text": truncate_to_chars(&text, max_chars) }))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Telegram sendMessage returned HTTP {}",
                    resp.status()
                ));
            }
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let mid = val.pointer("/result/message_id").and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(ToString::to_string))
            });
            Ok(mid)
        }
        DeliveryAction::EditMessage { message_id, text }
        | DeliveryAction::UpdateStream {
            message_id,
            frame: text,
        } => {
            let resp = client
                .post(format!("{base}/editMessageText"))
                .json(&json!({
                    "chat_id": chat_id,
                    "message_id": message_id.parse::<i64>().unwrap_or(0),
                    "text": truncate_to_chars(&text, max_chars)
                }))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Telegram editMessageText returned HTTP {}",
                    resp.status()
                ));
            }
            Ok(Some(message_id))
        }
    }
}

async fn deliver_discord(
    client: &Client,
    api_base: &str,
    token: &str,
    channel_id: &str,
    action: DeliveryAction,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let auth = format!("Bot {token}");
    match action {
        DeliveryAction::SendMessage { text } | DeliveryAction::InterimSend { text } => {
            let resp = client
                .post(format!("{api_base}/channels/{channel_id}/messages"))
                .header("Authorization", auth)
                .json(&json!({ "content": truncate_to_chars(&text, max_chars) }))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Discord create message returned HTTP {}",
                    resp.status()
                ));
            }
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let mid = val.get("id").and_then(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            });
            Ok(mid)
        }
        DeliveryAction::EditMessage { message_id, text }
        | DeliveryAction::UpdateStream {
            message_id,
            frame: text,
        } => {
            let resp = client
                .patch(format!(
                    "{api_base}/channels/{channel_id}/messages/{message_id}"
                ))
                .header("Authorization", auth)
                .json(&json!({ "content": truncate_to_chars(&text, max_chars) }))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Discord edit message returned HTTP {}",
                    resp.status()
                ));
            }
            Ok(Some(message_id))
        }
    }
}

async fn deliver_slack(
    client: &Client,
    api_base: &str,
    bot_token: &str,
    channel_id: &str,
    thread_ts: Option<&str>,
    action: DeliveryAction,
    max_chars: usize,
) -> Result<Option<String>, String> {
    match action {
        DeliveryAction::SendMessage { text } | DeliveryAction::InterimSend { text } => {
            let mut body = json!({
                "channel": channel_id,
                "text": truncate_to_chars(&text, max_chars),
            });
            if let Some(ts) = thread_ts.filter(|t| !t.is_empty()) {
                body["thread_ts"] = Value::String(ts.to_string());
            }
            let resp = client
                .post(format!("{api_base}/chat.postMessage"))
                .bearer_auth(bot_token)
                .json(&body)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Slack chat.postMessage returned HTTP {}",
                    resp.status()
                ));
            }
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let ts = val
                .get("ts")
                .or_else(|| val.pointer("/message/ts"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            Ok(ts)
        }
        DeliveryAction::EditMessage { message_id, text }
        | DeliveryAction::UpdateStream {
            message_id,
            frame: text,
        } => {
            let resp = client
                .post(format!("{api_base}/chat.update"))
                .bearer_auth(bot_token)
                .json(&json!({
                    "channel": channel_id,
                    "ts": message_id,
                    "text": truncate_to_chars(&text, max_chars),
                }))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("Slack chat.update returned HTTP {}", resp.status()));
            }
            Ok(Some(message_id))
        }
    }
}

struct LiveTurnLoopParams {
    transport: ChatTransport,
    session_key: String,
    guard: Arc<Mutex<BusyMessageGuard>>,
    agent: AgentRunner,
    cwd: PathBuf,
    home_dir: Option<PathBuf>,
    approval_hooks: ApprovalHooks,
    shutdown: CancellationToken,
}

fn spawn_live_turn_loop(params: LiveTurnLoopParams, first_prompt: String) {
    let active_scope = ProfileScope::current();
    tokio::spawn(async move {
        let run_loop = async move {
            let mut next_prompt = Some(first_prompt);
            while let Some(prompt_text) = next_prompt {
                if params.shutdown.is_cancelled() {
                    if let Ok(mut g) = params.guard.lock() {
                        let _ = g.mark_idle(&params.session_key);
                    }
                    break;
                }
                let cancel = params.shutdown.child_token();
                let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
                let active_sid = {
                    let Ok(mut g) = params.guard.lock() else {
                        break;
                    };
                    g.register_turn(&params.session_key, cancel.clone(), Some(steer_tx));
                    g.effective_session_id(&params.session_key)
                };

                run_single_live_turn(
                    &params.transport,
                    &params.agent,
                    &params.cwd,
                    &active_sid,
                    &prompt_text,
                    cancel,
                    &mut steer_rx,
                    params.home_dir.as_deref(),
                    &params.approval_hooks,
                )
                .await;

                next_prompt = {
                    let Ok(mut g) = params.guard.lock() else {
                        break;
                    };
                    if g.is_queue_held(&params.session_key) {
                        g.mark_turn_finished_keep_queue(&params.session_key);
                        None
                    } else if let Some(q) = g.pop_next_queued(&params.session_key) {
                        Some(q)
                    } else {
                        let _ = g.mark_idle(&params.session_key);
                        None
                    }
                };
            }
        };

        if let Some(scope) = active_scope {
            ProfileScope::run_scoped(scope, run_loop).await;
        } else {
            run_loop.await;
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_inbound_text(
    transport: ChatTransport,
    identity: RoutingIdentity,
    text: String,
    guard: Arc<Mutex<BusyMessageGuard>>,
    agent: AgentRunner,
    cwd: PathBuf,
    home_dir: Option<PathBuf>,
    approval_hooks: ApprovalHooks,
    shutdown: CancellationToken,
) {
    let decision = {
        let Ok(mut g) = guard.lock() else {
            return;
        };
        let d = g.admit(&identity.session_key, &text);
        if matches!(d, BusyDecision::ExecuteImmediately) {
            g.mark_active(&identity.session_key);
        }
        d
    };

    match decision {
        BusyDecision::Queued { position } => {
            if let Err(err) = transport
                .deliver(DeliveryAction::InterimSend {
                    text: format!("Queued (position {position})..."),
                })
                .await
            {
                warn!(
                    "Failed to deliver queued ack for {}: {err}",
                    transport.source()
                );
            }
            return;
        }
        BusyDecision::ControlBypass(cmd) => {
            let reply = execute_control_command(
                &guard,
                &identity.session_key,
                cmd,
                &text,
                home_dir.as_deref(),
                &approval_hooks,
            );
            for chunk in chunk_for_platform(&reply, transport.max_chars()) {
                if let Err(err) = transport
                    .deliver(DeliveryAction::SendMessage { text: chunk })
                    .await
                {
                    warn!(
                        "Failed to deliver control reply for {}: {err}",
                        transport.source()
                    );
                }
            }
            if cmd == ControlCommand::Resume {
                let resumed = guard.lock().ok().and_then(|mut g| {
                    if g.is_active(&identity.session_key) {
                        None
                    } else {
                        let next_q = g.pop_next_queued(&identity.session_key)?;
                        g.mark_active(&identity.session_key);
                        Some(next_q)
                    }
                });
                if let Some(first_prompt) = resumed {
                    spawn_live_turn_loop(
                        LiveTurnLoopParams {
                            transport,
                            session_key: identity.session_key,
                            guard,
                            agent,
                            cwd,
                            home_dir,
                            approval_hooks,
                            shutdown,
                        },
                        first_prompt,
                    );
                }
            }
            return;
        }
        BusyDecision::ExecuteImmediately => {}
    }

    spawn_live_turn_loop(
        LiveTurnLoopParams {
            transport,
            session_key: identity.session_key,
            guard,
            agent,
            cwd,
            home_dir,
            approval_hooks,
            shutdown,
        },
        text,
    );
}

#[allow(clippy::too_many_arguments)]
async fn run_single_live_turn(
    transport: &ChatTransport,
    agent: &AgentRunner,
    cwd: &Path,
    session_id: &str,
    prompt_text: &str,
    cancel: CancellationToken,
    steer_rx: &mut mpsc::UnboundedReceiver<String>,
    home_dir: Option<&Path>,
    approval_hooks: &ApprovalHooks,
) {
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<String>();
    let _approval_guard = register_approval_notifier(
        approval_hooks,
        home_dir,
        session_id,
        Arc::new(move |msg: String| {
            let _ = notice_tx.send(msg);
        }),
    );

    let opts = TurnOptions {
        session_id: Some(session_id.to_string()),
        source: transport.source().to_string(),
        cwd: cwd.to_path_buf(),
        ..TurnOptions::default()
    };

    let mut stream = StreamDraftController::new();
    let mut last_flush = Instant::now();
    let mut last_flushed_len = 0usize;
    let mut has_draft_msg = false;
    let mut ev_closed = false;
    let mut notice_closed = false;

    let reply_text = {
        let turn_fut =
            agent.run_conversation(prompt_text, None, opts, Some(ev_tx), cancel, Some(steer_rx));
        tokio::pin!(turn_fut);

        loop {
            tokio::select! {
                res = &mut turn_fut => {
                    while let Ok(ev) = ev_rx.try_recv() {
                        if let AgentEvent::ContentDelta(d) = ev {
                            let _ = stream.push_delta(&d);
                        }
                    }
                    break match res {
                        Ok(out) => out.final_response,
                        Err(e) => format!("Error: {e}"),
                    };
                }
                maybe_ev = ev_rx.recv(), if !ev_closed => {
                    match maybe_ev {
                        Some(AgentEvent::ContentDelta(d)) => {
                            let _ = stream.push_delta(&d);
                            let frame_len = stream.cumulative_frame().len();
                            let should_flush = frame_len > 0 && (!has_draft_msg
                                || (frame_len - last_flushed_len >= 24 && last_flush.elapsed() >= Duration::from_millis(250)));
                            if should_flush {
                                let frame = stream.cumulative_frame().to_string();
                                if !has_draft_msg {
                                    if let Ok(Some(mid)) = transport
                                        .deliver(DeliveryAction::InterimSend { text: frame })
                                        .await
                                    {
                                        stream.set_message_id(mid);
                                        has_draft_msg = true;
                                    }
                                } else if let Some(action) = stream.push_snapshot(&frame).ok().flatten() {
                                    let _ = transport.deliver(action).await;
                                }
                                last_flush = Instant::now();
                                last_flushed_len = frame_len;
                            }
                        }
                        Some(_) => {}
                        None => ev_closed = true,
                    }
                }
                maybe_notice = notice_rx.recv(), if !notice_closed => {
                    match maybe_notice {
                        Some(notice) => {
                            for chunk in chunk_for_platform(&notice, transport.max_chars()) {
                                let _ = transport
                                    .deliver(DeliveryAction::InterimSend { text: chunk })
                                    .await;
                            }
                        }
                        None => notice_closed = true,
                    }
                }
            }
        }
    };

    drop(_approval_guard);

    let chunks = chunk_for_platform(&reply_text, transport.max_chars());
    if let Some((first, rest)) = chunks.split_first() {
        let action = stream.finish(first);
        if transport.deliver(action).await.is_err() && has_draft_msg {
            let _ = transport
                .deliver(DeliveryAction::SendMessage {
                    text: first.clone(),
                })
                .await;
        }
        for extra in rest {
            let _ = transport
                .deliver(DeliveryAction::SendMessage {
                    text: extra.clone(),
                })
                .await;
        }
    } else {
        let action = stream.finish(&reply_text);
        let _ = transport.deliver(action).await;
    }
}
