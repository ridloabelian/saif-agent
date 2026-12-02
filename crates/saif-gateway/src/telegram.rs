use crate::guards::{
    execute_control_command, ApprovalControlCallback, ApprovalHooks, ApprovalNotifierCallback,
    BusyMessageGuard, ControlCommand,
};
use crate::identity::resolve_identity;
use crate::live_turn::{dispatch_inbound_text, ChatTransport};
use reqwest::Client;
use saif_config::ProfileScope;
use saif_core::AgentRunner;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Native Telegram Bot API polling & 4-invariant draft streaming adapter.
pub struct TelegramAdapter {
    token: String,
    profile_name: String,
    allow_all: bool,
    allowed_users: Vec<String>,
    api_base_override: Option<String>,
    home_dir: Option<PathBuf>,
    approval_hooks: ApprovalHooks,
    client: Client,
    guard: Arc<Mutex<BusyMessageGuard>>,
}

impl TelegramAdapter {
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
            api_base_override: None,
            home_dir: None,
            approval_hooks: ApprovalHooks::default(),
            client: Client::new(),
            guard: Arc::new(Mutex::new(BusyMessageGuard::default())),
        }
    }

    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base_override = Some(base.into().trim_end_matches('/').to_string());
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

    fn base_url(&self) -> String {
        self.api_base_override
            .clone()
            .unwrap_or_else(|| format!("https://api.telegram.org/bot{}", self.token))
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
        let base = self.base_url();
        let resolved_home = self.resolved_home_dir();
        let mut offset: i64 = 0;
        info!(
            "Telegram polling started for profile '{}'",
            self.profile_name
        );

        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let resp = tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                res = self
                    .client
                    .get(format!("{base}/getUpdates"))
                    .query(&[("timeout", "25"), ("offset", &offset.to_string())])
                    .send() => res,
            };
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    warn!("Telegram getUpdates error: {e}");
                    tokio::select! {
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    }
                    continue;
                }
            };
            let Ok(val) = resp.json::<Value>().await else {
                continue;
            };
            let Some(updates) = val.get("result").and_then(|r| r.as_array()) else {
                continue;
            };
            for upd in updates {
                if let Some(uid) = upd.get("update_id").and_then(|v| v.as_i64()) {
                    offset = uid + 1;
                }
                let Some(msg) = upd.get("message") else {
                    continue;
                };
                let chat_id = msg
                    .pointer("/chat/id")
                    .and_then(|v| v.as_i64())
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let user_id = msg
                    .pointer("/from/id")
                    .and_then(|v| v.as_i64())
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or_default();
                if chat_id.is_empty() || text.is_empty() {
                    continue;
                }
                if !self.is_authorized(&user_id) {
                    warn!("Rejected unauthorized Telegram user {user_id}");
                    continue;
                }
                let is_dm = msg.pointer("/chat/type").and_then(|v| v.as_str()) == Some("private");
                let identity = resolve_identity(
                    "telegram",
                    &self.profile_name,
                    None,
                    &chat_id,
                    &user_id,
                    None,
                    is_dm,
                );

                let transport = ChatTransport::Telegram {
                    client: self.client.clone(),
                    base: base.clone(),
                    chat_id,
                };
                dispatch_inbound_text(
                    transport,
                    identity,
                    text.to_string(),
                    Arc::clone(&self.guard),
                    agent.clone(),
                    cwd.clone(),
                    resolved_home.clone(),
                    self.approval_hooks.clone(),
                    shutdown.clone(),
                )
                .await;
            }
        }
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
    fn handle_control_queue_reports_pending_length() {
        let adapter = TelegramAdapter::new("t".into(), "default".into(), true, vec![]);
        let key = "agent:default:telegram:42";
        {
            let mut g = adapter.guard.lock().unwrap();
            g.mark_active(key);
            g.admit(key, "one");
            g.admit(key, "two");
            g.admit(key, "three");
        }
        assert_eq!(
            adapter.handle_control(key, ControlCommand::Queue, "/queue"),
            "Queued messages: 3"
        );
        let status = adapter.handle_control(key, ControlCommand::Status, "/status");
        assert!(status.contains("queued=3"), "{status}");
        assert!(adapter.is_authorized("anyone"));
    }

    #[test]
    fn handle_control_approve_invokes_hook_and_falls_back_cleanly() {
        let bare = TelegramAdapter::new("t".into(), "default".into(), true, vec![]);
        let key = "agent:main:telegram:42";
        let fallback = bare.handle_control(key, ControlCommand::Approve, "/approve apr-99");
        assert!(fallback.contains("apr-99"), "{fallback}");

        let with_hook = bare.with_approval_control_callback(Arc::new(|_home, sid, ok, req_id| {
            format!("resolved:{sid}:{ok}:{}", req_id.unwrap_or("none"))
        }));
        assert_eq!(
            with_hook.handle_control(key, ControlCommand::Approve, "/approve apr-1234"),
            "resolved:agent:main:telegram:42:true:apr-1234"
        );
        assert_eq!(
            with_hook.handle_control(key, ControlCommand::Deny, "/deny"),
            "resolved:agent:main:telegram:42:false:none"
        );
    }
}
