use crate::guards::{
    execute_control_command, ApprovalControlCallback, ApprovalHooks, ApprovalNotifierCallback,
    BusyMessageGuard, ControlCommand,
};
use crate::identity::resolve_identity;
use crate::live_turn::{dispatch_inbound_text, ChatTransport};
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use saif_config::ProfileScope;
use saif_core::AgentRunner;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub const SLACK_DEFAULT_API_BASE: &str = "https://slack.com/api";

enum WsSessionOutcome {
    Shutdown,
    Reconnect { immediate: bool },
}

/// Pure-Rust Slack Socket Mode (`apps.connections.open` + WS) & Web API streaming adapter.
pub struct SlackSocketAdapter {
    app_token: String,
    bot_token: String,
    profile_name: String,
    allow_all: bool,
    allowed_users: Vec<String>,
    api_base: String,
    home_dir: Option<PathBuf>,
    approval_hooks: ApprovalHooks,
    client: Client,
    guard: Arc<Mutex<BusyMessageGuard>>,
}

impl SlackSocketAdapter {
    pub fn new(
        app_token: String,
        bot_token: String,
        profile_name: String,
        allow_all: bool,
        allowed_users: Vec<String>,
    ) -> Self {
        Self {
            app_token,
            bot_token,
            profile_name,
            allow_all,
            allowed_users,
            api_base: SLACK_DEFAULT_API_BASE.to_string(),
            home_dir: None,
            approval_hooks: ApprovalHooks::default(),
            client: Client::new(),
            guard: Arc::new(Mutex::new(BusyMessageGuard::default())),
        }
    }

    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_home_dir(mut self, home_dir: PathBuf) -> Self {
        self.home_dir = Some(home_dir);
        self
    }

    pub fn with_approval_hooks(mut self, hooks: ApprovalHooks) -> Self {
        self.approval_hooks = hooks;
        self
    }

    pub fn with_approval_control_callback(mut self, cb: ApprovalControlCallback) -> Self {
        self.approval_hooks.on_control = Some(cb);
        self
    }

    pub fn with_approval_notifier_callback(mut self, cb: ApprovalNotifierCallback) -> Self {
        self.approval_hooks.on_register_notifier = Some(cb);
        self
    }

    pub fn is_authorized(&self, user_id: &str) -> bool {
        self.allow_all || self.allowed_users.iter().any(|u| u == user_id)
    }

    fn resolved_home_dir(&self) -> Option<PathBuf> {
        self.home_dir
            .clone()
            .or_else(|| ProfileScope::current().map(|p| p.home_dir.clone()))
    }

    async fn open_socket_url(&self) -> Result<String, String> {
        let resp = self
            .client
            .post(format!("{}/apps.connections.open", self.api_base))
            .bearer_auth(&self.app_token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!(
                "Slack apps.connections.open returned HTTP {}",
                resp.status()
            ));
        }
        let val: Value = resp.json().await.map_err(|e| e.to_string())?;
        if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let err = val
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown_error");
            return Err(format!("Slack apps.connections.open failed: {err}"));
        }
        val.get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| "Slack apps.connections.open missing 'url'".to_string())
    }

    pub async fn run_polling(&mut self, agent: AgentRunner, cwd: PathBuf) -> Result<(), String> {
        self.run_polling_with_cancel(agent, cwd, CancellationToken::new())
            .await
    }

    pub async fn run_polling_with_cancel(
        &mut self,
        agent: AgentRunner,
        cwd: PathBuf,
        shutdown: CancellationToken,
    ) -> Result<(), String> {
        let resolved_home = self.resolved_home_dir();
        let mut backoff = Duration::from_millis(100);
        let max_backoff = Duration::from_secs(30);
        info!(
            "Slack Socket Mode adapter started for profile '{}'",
            self.profile_name
        );

        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }

            let ws_url = tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                res = self.open_socket_url() => res,
            };
            let ws_url = match ws_url {
                Ok(u) => u,
                Err(err) => {
                    warn!("Slack Socket Mode open error: {err}");
                    tokio::select! {
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                }
            };

            let conn = tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                res = connect_async(&ws_url) => res,
            };
            let (ws_stream, _) = match conn {
                Ok(pair) => pair,
                Err(err) => {
                    warn!("Slack Socket Mode WS connect error: {err}");
                    tokio::select! {
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                }
            };

            backoff = Duration::from_millis(100);
            let outcome = self
                .run_ws_session(ws_stream, &agent, &cwd, resolved_home.clone(), &shutdown)
                .await;

            match outcome {
                WsSessionOutcome::Shutdown => return Ok(()),
                WsSessionOutcome::Reconnect { immediate } => {
                    if !immediate {
                        tokio::select! {
                            _ = shutdown.cancelled() => return Ok(()),
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(max_backoff);
                    }
                }
            }
        }
    }

    async fn run_ws_session<S>(
        &self,
        ws_stream: tokio_tungstenite::WebSocketStream<S>,
        agent: &AgentRunner,
        cwd: &Path,
        resolved_home: Option<PathBuf>,
        shutdown: &CancellationToken,
    ) -> WsSessionOutcome
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let (mut write, mut read) = ws_stream.split();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    let _ = write.send(Message::Close(None)).await;
                    return WsSessionOutcome::Shutdown;
                }
                maybe_frame = read.next() => {
                    let Some(frame_res) = maybe_frame else {
                        return WsSessionOutcome::Reconnect { immediate: false };
                    };
                    let frame = match frame_res {
                        Ok(f) => f,
                        Err(err) => {
                            warn!("Slack WS read error: {err}");
                            return WsSessionOutcome::Reconnect { immediate: false };
                        }
                    };
                    match frame {
                        Message::Ping(payload) => {
                            if write.send(Message::Pong(payload)).await.is_err() {
                                return WsSessionOutcome::Reconnect { immediate: false };
                            }
                        }
                        Message::Close(_) => {
                            return WsSessionOutcome::Reconnect { immediate: false };
                        }
                        Message::Text(raw) => {
                            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                                continue;
                            };
                            if let Some(eid) = val.get("envelope_id").and_then(|v| v.as_str()) {
                                let ack = json!({ "envelope_id": eid }).to_string();
                                if let Err(err) = write.send(Message::Text(ack.into())).await {
                                    warn!("Slack envelope ACK send error: {err}");
                                    return WsSessionOutcome::Reconnect { immediate: false };
                                }
                            }
                            let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            match msg_type {
                                "hello" => {
                                    debug!("Slack Socket Mode hello received");
                                }
                                "disconnect" => {
                                    info!("Slack Socket Mode requested disconnect; reconnecting");
                                    let _ = write.send(Message::Close(None)).await;
                                    return WsSessionOutcome::Reconnect { immediate: true };
                                }
                                "events_api" => {
                                    if let Some(ev) = val
                                        .pointer("/payload/event")
                                        .or_else(|| val.get("event"))
                                    {
                                        self.handle_event(
                                            ev,
                                            agent,
                                            cwd,
                                            resolved_home.clone(),
                                            shutdown,
                                        )
                                        .await;
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn handle_event(
        &self,
        ev: &Value,
        agent: &AgentRunner,
        cwd: &Path,
        resolved_home: Option<PathBuf>,
        shutdown: &CancellationToken,
    ) {
        let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ev_type != "message" && ev_type != "app_mention" {
            return;
        }
        if ev.get("bot_id").is_some_and(|v| !v.is_null())
            || ev.get("subtype").is_some_and(|v| !v.is_null())
        {
            return;
        }
        let channel_id = ev
            .get("channel")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let user_id = ev.get("user").and_then(|v| v.as_str()).unwrap_or_default();
        let text = ev.get("text").and_then(|v| v.as_str()).unwrap_or_default();
        if channel_id.is_empty() || user_id.is_empty() || text.trim().is_empty() {
            return;
        }
        if !self.is_authorized(user_id) {
            warn!("Rejected unauthorized Slack user {user_id}");
            return;
        }

        let thread_ts = ev
            .get("thread_ts")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let is_dm = ev.get("channel_type").and_then(|v| v.as_str()) == Some("im")
            || channel_id.starts_with('D');

        let identity = resolve_identity(
            "slack",
            &self.profile_name,
            None,
            channel_id,
            user_id,
            thread_ts.as_deref(),
            is_dm,
        );

        let transport = ChatTransport::Slack {
            client: self.client.clone(),
            api_base: self.api_base.clone(),
            bot_token: self.bot_token.clone(),
            channel_id: channel_id.to_string(),
            thread_ts,
        };
        dispatch_inbound_text(
            transport,
            identity,
            text.to_string(),
            Arc::clone(&self.guard),
            agent.clone(),
            cwd.to_path_buf(),
            resolved_home,
            self.approval_hooks.clone(),
            shutdown.clone(),
        )
        .await;
    }

    pub fn handle_control(&self, session_key: &str, cmd: ControlCommand, raw_text: &str) -> String {
        let home = self.resolved_home_dir();
        execute_control_command(
            &self.guard,
            session_key,
            cmd,
            raw_text,
            home.as_deref(),
            &self.approval_hooks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_defaults_and_approval_hook() {
        let adapter = SlackSocketAdapter::new(
            "xapp-test".into(),
            "xoxb-test".into(),
            "default".into(),
            false,
            vec!["U123".into()],
        );
        assert!(adapter.is_authorized("U123"));
        assert!(!adapter.is_authorized("U999"));
        assert_eq!(adapter.api_base, SLACK_DEFAULT_API_BASE);

        let key = "agent:main:slack:C123:1700.1";
        let fallback = adapter.handle_control(key, ControlCommand::Approve, "/approve");
        assert!(fallback.contains(key), "{fallback}");

        let hooked = adapter.with_approval_control_callback(Arc::new(|_home, sid, ok, req| {
            format!("slack:{sid}:{ok}:{}", req.unwrap_or("none"))
        }));
        assert_eq!(
            hooked.handle_control(key, ControlCommand::Deny, "/deny apr-22"),
            "slack:agent:main:slack:C123:1700.1:false:apr-22"
        );
    }
}
