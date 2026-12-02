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
use tokio::time::{interval_at, Instant, Interval};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// `GUILD_MESSAGES (1 << 9) | DIRECT_MESSAGES (1 << 12) | MESSAGE_CONTENT (1 << 15)`
pub const DISCORD_DEFAULT_INTENTS: u64 = 37376;
pub const DISCORD_DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
pub const DISCORD_DEFAULT_API_BASE: &str = "https://discord.com/api/v10";

enum WsSessionOutcome {
    Shutdown,
    Reconnect { immediate: bool },
}

/// Pure-Rust Discord Gateway v10 WebSocket & REST streaming adapter.
pub struct DiscordGatewayAdapter {
    token: String,
    profile_name: String,
    allow_all: bool,
    allowed_users: Vec<String>,
    gateway_url: String,
    api_base: String,
    home_dir: Option<PathBuf>,
    approval_hooks: ApprovalHooks,
    client: Client,
    guard: Arc<Mutex<BusyMessageGuard>>,
}

impl DiscordGatewayAdapter {
    pub fn new(
        token: String,
        profile_name: String,
        allow_all: bool,
        allowed_users: Vec<String>,
    ) -> Self {
        Self {
            token,
            profile_name,
            allow_all,
            allowed_users,
            gateway_url: DISCORD_DEFAULT_GATEWAY_URL.to_string(),
            api_base: DISCORD_DEFAULT_API_BASE.to_string(),
            home_dir: None,
            approval_hooks: ApprovalHooks::default(),
            client: Client::new(),
            guard: Arc::new(Mutex::new(BusyMessageGuard::default())),
        }
    }

    pub fn with_gateway_url(mut self, url: impl Into<String>) -> Self {
        self.gateway_url = url.into();
        self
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
            "Discord Gateway adapter started for profile '{}'",
            self.profile_name
        );

        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }

            let conn = tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                res = connect_async(&self.gateway_url) => res,
            };

            let (ws_stream, _) = match conn {
                Ok(pair) => pair,
                Err(err) => {
                    warn!("Discord Gateway connect error: {err}");
                    tokio::select! {
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                }
            };

            let (outcome, saw_hello) = self
                .run_ws_session(ws_stream, &agent, &cwd, resolved_home.clone(), &shutdown)
                .await;

            if saw_hello {
                backoff = Duration::from_millis(100);
            }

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
    ) -> (WsSessionOutcome, bool)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let (mut write, mut read) = ws_stream.split();
        let mut last_seq: Option<u64> = None;
        let mut identified = false;
        let mut saw_hello = false;
        let mut hb_interval: Option<Interval> = None;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    let _ = write.send(Message::Close(None)).await;
                    return (WsSessionOutcome::Shutdown, saw_hello);
                }
                _ = next_tick(&mut hb_interval) => {
                    let hb = json!({ "op": 1, "d": last_seq }).to_string();
                    if let Err(err) = write.send(Message::Text(hb.into())).await {
                        warn!("Discord heartbeat send error: {err}");
                        return (WsSessionOutcome::Reconnect { immediate: false }, saw_hello);
                    }
                }
                maybe_frame = read.next() => {
                    let Some(frame_res) = maybe_frame else {
                        return (WsSessionOutcome::Reconnect { immediate: false }, saw_hello);
                    };
                    let frame = match frame_res {
                        Ok(f) => f,
                        Err(err) => {
                            warn!("Discord WS read error: {err}");
                            return (WsSessionOutcome::Reconnect { immediate: false }, saw_hello);
                        }
                    };
                    match frame {
                        Message::Ping(payload) => {
                            if write.send(Message::Pong(payload)).await.is_err() {
                                return (WsSessionOutcome::Reconnect { immediate: false }, saw_hello);
                            }
                        }
                        Message::Close(_) => {
                            return (WsSessionOutcome::Reconnect { immediate: false }, saw_hello);
                        }
                        Message::Text(raw) => {
                            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                                continue;
                            };
                            if let Some(seq) = val.get("s").and_then(|v| v.as_u64()) {
                                last_seq = Some(seq);
                            }
                            let Some(op) = val.get("op").and_then(|v| v.as_u64()) else {
                                continue;
                            };
                            match op {
                                10 => {
                                    saw_hello = true;
                                    let hb_ms = val
                                        .pointer("/d/heartbeat_interval")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(45_000)
                                        .max(10);
                                    let period = Duration::from_millis(hb_ms);
                                    hb_interval = Some(interval_at(Instant::now() + period, period));

                                    if !identified {
                                        let identify = json!({
                                            "op": 2,
                                            "d": {
                                                "token": self.token,
                                                "intents": DISCORD_DEFAULT_INTENTS,
                                                "properties": {
                                                    "os": std::env::consts::OS,
                                                    "browser": "saif-agent",
                                                    "device": "saif-agent"
                                                }
                                            }
                                        });
                                        if let Err(err) = write
                                            .send(Message::Text(identify.to_string().into()))
                                            .await
                                        {
                                            warn!("Discord Identify send error: {err}");
                                            return (
                                                WsSessionOutcome::Reconnect { immediate: false },
                                                saw_hello,
                                            );
                                        }
                                        identified = true;
                                    }
                                }
                                1 => {
                                    let hb = json!({ "op": 1, "d": last_seq }).to_string();
                                    if write.send(Message::Text(hb.into())).await.is_err() {
                                        return (
                                            WsSessionOutcome::Reconnect { immediate: false },
                                            saw_hello,
                                        );
                                    }
                                }
                                7 => {
                                    info!("Discord Gateway requested reconnect (Op 7)");
                                    let _ = write.send(Message::Close(None)).await;
                                    return (WsSessionOutcome::Reconnect { immediate: true }, saw_hello);
                                }
                                9 => {
                                    warn!("Discord Gateway invalid session (Op 9); reconnecting");
                                    let _ = write.send(Message::Close(None)).await;
                                    return (WsSessionOutcome::Reconnect { immediate: false }, saw_hello);
                                }
                                11 => {
                                    debug!("Discord Heartbeat ACK received");
                                }
                                0
                                    if val.get("t").and_then(|v| v.as_str())
                                        == Some("MESSAGE_CREATE") =>
                                {
                                    if let Some(d) = val.get("d") {
                                        self.handle_message_create(
                                            d,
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

    async fn handle_message_create(
        &self,
        d: &Value,
        agent: &AgentRunner,
        cwd: &Path,
        resolved_home: Option<PathBuf>,
        shutdown: &CancellationToken,
    ) {
        if d.get("webhook_id").is_some_and(|v| !v.is_null())
            || d.pointer("/author/bot") == Some(&Value::Bool(true))
        {
            return;
        }
        let channel_id = str_at(d, "/channel_id").unwrap_or_default();
        let user_id = str_at(d, "/author/id").unwrap_or_default();
        let content = d
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if channel_id.is_empty() || user_id.is_empty() || content.trim().is_empty() {
            return;
        }
        if !self.is_authorized(&user_id) {
            warn!("Rejected unauthorized Discord user {user_id}");
            return;
        }
        let is_dm = d.get("guild_id").is_none_or(Value::is_null);
        let thread_id = str_at(d, "/thread_id");
        let identity = resolve_identity(
            "discord",
            &self.profile_name,
            None,
            &channel_id,
            &user_id,
            thread_id.as_deref(),
            is_dm,
        );

        let transport = ChatTransport::Discord {
            client: self.client.clone(),
            api_base: self.api_base.clone(),
            token: self.token.clone(),
            channel_id,
        };
        dispatch_inbound_text(
            transport,
            identity,
            content.to_string(),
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

async fn next_tick(opt: &mut Option<Interval>) {
    match opt {
        Some(iv) => {
            iv.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn str_at(v: &Value, ptr: &str) -> Option<String> {
    match v.pointer(ptr) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_defaults_and_approval_hook() {
        let adapter = DiscordGatewayAdapter::new(
            "bot-tok".into(),
            "default".into(),
            false,
            vec!["12345".into()],
        );
        assert!(adapter.is_authorized("12345"));
        assert!(!adapter.is_authorized("99999"));
        assert_eq!(adapter.gateway_url, DISCORD_DEFAULT_GATEWAY_URL);
        assert_eq!(adapter.api_base, DISCORD_DEFAULT_API_BASE);

        let key = "agent:main:discord:chan-1";
        let fallback = adapter.handle_control(key, ControlCommand::Deny, "/deny apr-7");
        assert!(fallback.contains("apr-7"), "{fallback}");

        let hooked = adapter.with_approval_control_callback(Arc::new(|_home, sid, ok, req| {
            format!("discord:{sid}:{ok}:{}", req.unwrap_or("-"))
        }));
        assert_eq!(
            hooked.handle_control(key, ControlCommand::Approve, "/approve apr-7"),
            "discord:agent:main:discord:chan-1:true:apr-7"
        );
    }
}
