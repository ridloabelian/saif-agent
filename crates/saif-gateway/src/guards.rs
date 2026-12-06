use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Optional callback invoked when `/approve [id]` or `/deny [id]` arrives via a gateway control bypass.
/// Arguments: `(home_dir, session_id, approved, request_id) -> reply_message`.
pub type ApprovalControlCallback =
    Arc<dyn Fn(Option<&Path>, &str, bool, Option<&str>) -> String + Send + Sync>;

/// Optional callback invoked when an active turn begins so a session approval notifier can be registered.
/// Returning an RAII guard causes the notifier to be unregistered automatically when dropped at turn end.
pub type ApprovalNotifierCallback = Arc<
    dyn Fn(Option<&Path>, &str, Arc<dyn Fn(String) + Send + Sync>) -> Option<Box<dyn Send + Sync>>
        + Send
        + Sync,
>;

/// Pluggable approval callbacks used by gateway adapters and `GatewayMultiplexer`.
#[derive(Clone, Default)]
pub struct ApprovalHooks {
    pub on_control: Option<ApprovalControlCallback>,
    pub on_register_notifier: Option<ApprovalNotifierCallback>,
}

impl std::fmt::Debug for ApprovalHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalHooks")
            .field("has_control_hook", &self.on_control.is_some())
            .field("has_notifier_hook", &self.on_register_notifier.is_some())
            .finish()
    }
}

/// Format a chat-ready interactive approval prompt for a pending dangerous command.
pub fn format_approval_prompt(info: &saif_config::PendingApprovalInfo) -> String {
    format!(
        "⚠️ Approval required [{}]: {} ({})\nReply /approve {} or /deny {}",
        info.id, info.command, info.reason, info.id, info.id
    )
}

/// Register the active turn's session approval notifier via custom `ApprovalHooks` or
/// `ApprovalBroker::global()` when `home_dir` is available.
pub fn register_approval_notifier(
    hooks: &ApprovalHooks,
    home_dir: Option<&Path>,
    session_id: &str,
    send_notice: Arc<dyn Fn(String) + Send + Sync>,
) -> Option<Box<dyn Send + Sync>> {
    if let Some(register) = &hooks.on_register_notifier {
        return register(home_dir, session_id, send_notice);
    }
    let home = home_dir?;
    let guard = saif_config::ApprovalBroker::global().register_session_notifier(
        home,
        session_id,
        Arc::new(move |info| send_notice(format_approval_prompt(&info))),
    );
    Some(Box::new(guard))
}

/// Extract an optional request ID from `/approve <id>` or `/deny <id>`.
pub fn extract_approval_request_id(text: &str) -> Option<&str> {
    let mut parts = text.split_whitespace();
    let _cmd = parts.next()?;
    parts.next().map(str::trim).filter(|s| !s.is_empty())
}

/// Shared gateway control command dispatcher for `/stop`, `/new`, `/steer`, `/status`, `/queue`,
/// `/approve`, and `/deny`.
pub fn execute_control_command(
    guard: &Mutex<BusyMessageGuard>,
    session_key: &str,
    cmd: ControlCommand,
    raw_text: &str,
    home_dir: Option<&Path>,
    approval_hooks: &ApprovalHooks,
) -> String {
    let (reply_or_sid, is_approval) = {
        let Ok(mut g) = guard.lock() else {
            return "Gateway guard unavailable.".to_string();
        };
        match cmd {
            ControlCommand::Stop => {
                let msg = if g.cancel_active(session_key) {
                    if g.is_queue_held(session_key) {
                        "Stopped active turn (queued messages held; send /resume or a new message to continue).".to_string()
                    } else {
                        "Stopped active turn.".to_string()
                    }
                } else {
                    "No active turn running.".to_string()
                };
                (msg, false)
            }
            ControlCommand::Resume => {
                let msg = if g.is_active(session_key) {
                    "Session is already active.".to_string()
                } else if g.release_hold(session_key) || g.queued_len(session_key) > 0 {
                    "Resumed held queue.".to_string()
                } else {
                    "No held messages to resume.".to_string()
                };
                (msg, false)
            }
            ControlCommand::New => {
                let gen = g.reset_session(session_key);
                (format!("Started fresh session (generation {gen})."), false)
            }
            ControlCommand::Steer => {
                let msg = extract_steer_text(raw_text).unwrap_or("");
                let reply = if msg.is_empty() {
                    "Usage: /steer <instruction>".to_string()
                } else if g.send_steer(session_key, msg.to_string()) {
                    "Steering active turn.".to_string()
                } else {
                    "No active turn to steer.".to_string()
                };
                (reply, false)
            }
            ControlCommand::Status => {
                let held_suffix = if g.is_queue_held(session_key) {
                    " | held=true"
                } else {
                    ""
                };
                (
                    format!(
                        "Session: {} | active={} | queued={}{held_suffix}",
                        g.effective_session_id(session_key),
                        g.is_active(session_key),
                        g.queued_len(session_key)
                    ),
                    false,
                )
            }
            ControlCommand::Queue => (
                format!("Queued messages: {}", g.queued_len(session_key)),
                false,
            ),
            ControlCommand::Approve | ControlCommand::Deny => {
                (g.effective_session_id(session_key), true)
            }
        }
    };

    if !is_approval {
        return reply_or_sid;
    }

    let approved = matches!(cmd, ControlCommand::Approve);
    let req_id = extract_approval_request_id(raw_text);
    if let Some(cb) = &approval_hooks.on_control {
        return cb(home_dir, &reply_or_sid, approved, req_id);
    }

    if let Some(home) = home_dir {
        if let Some(info) = saif_config::ApprovalBroker::global().resolve(
            home,
            Some(&reply_or_sid),
            req_id,
            approved,
        ) {
            let verb = if approved { "Approved" } else { "Denied" };
            return format!("{verb} {} ({}).", info.id, info.command);
        }
        return match req_id {
            Some(id) => format!("No pending approval '{id}' found for session {reply_or_sid}."),
            None => format!("No pending approval found for session {reply_or_sid}."),
        };
    }

    let verb = if approved { "approve" } else { "deny" };
    match req_id {
        Some(id) => format!(
            "No interactive approval broker attached; cannot {verb} '{id}' for session {reply_or_sid}."
        ),
        None => format!(
            "No interactive approval broker attached; cannot {verb} pending request for session {reply_or_sid}."
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlCommand {
    Stop,
    Resume,
    New,
    Queue,
    Status,
    Approve,
    Deny,
    Steer,
}

impl ControlCommand {
    pub fn parse(text: &str) -> Option<Self> {
        let cmd = text
            .split_whitespace()
            .next()?
            .split('@')
            .next()?
            .to_ascii_lowercase();
        match cmd.as_str() {
            "/stop" => Some(Self::Stop),
            "/resume" => Some(Self::Resume),
            "/new" | "/reset" => Some(Self::New),
            "/queue" => Some(Self::Queue),
            "/status" => Some(Self::Status),
            "/approve" => Some(Self::Approve),
            "/deny" => Some(Self::Deny),
            "/steer" => Some(Self::Steer),
            _ => None,
        }
    }
}

pub fn extract_steer_text(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let first = trimmed.split_whitespace().next()?;
    let cmd = first.split('@').next()?.to_ascii_lowercase();
    if cmd != "/steer" {
        return None;
    }
    let rest = trimmed[first.len()..].trim();
    Some(rest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusyDecision {
    ExecuteImmediately,
    ControlBypass(ControlCommand),
    Queued { position: usize },
}

#[derive(Debug, Clone)]
pub struct ActiveTurnHandle {
    pub cancel: CancellationToken,
    pub steer_tx: Option<mpsc::UnboundedSender<String>>,
}

/// Two-stage busy guard (`gateway/AGENTS.md`):
/// Control/approval commands bypass both active-session queue and turn interruption.
#[derive(Debug, Default)]
pub struct BusyMessageGuard {
    active_sessions: HashSet<String>,
    pending_queues: HashMap<String, Vec<String>>,
    held_queues: HashSet<String>,
    active_turns: HashMap<String, ActiveTurnHandle>,
    session_generations: HashMap<String, u64>,
}

impl BusyMessageGuard {
    pub fn effective_session_id(&self, session_key: &str) -> String {
        let gen = self
            .session_generations
            .get(session_key)
            .copied()
            .unwrap_or(0);
        if gen == 0 {
            session_key.to_string()
        } else {
            format!("{session_key}#gen{gen}")
        }
    }

    pub fn is_active(&self, session_key: &str) -> bool {
        self.active_sessions.contains(session_key)
    }

    /// Number of messages waiting behind the active turn for `session_key`.
    pub fn queued_len(&self, session_key: &str) -> usize {
        self.pending_queues
            .get(session_key)
            .map(Vec::len)
            .unwrap_or(0)
    }

    pub fn queue_len(&self, session_key: &str) -> usize {
        self.queued_len(session_key)
    }

    pub fn mark_active(&mut self, session_key: &str) {
        self.active_sessions.insert(session_key.to_string());
    }

    pub fn register_turn(
        &mut self,
        session_key: &str,
        cancel: CancellationToken,
        steer_tx: Option<mpsc::UnboundedSender<String>>,
    ) {
        self.active_sessions.insert(session_key.to_string());
        self.active_turns.insert(
            session_key.to_string(),
            ActiveTurnHandle { cancel, steer_tx },
        );
    }

    pub fn cancel_active(&mut self, session_key: &str) -> bool {
        if let Some(handle) = self.active_turns.remove(session_key) {
            handle.cancel.cancel();
            self.active_sessions.remove(session_key);
            if self.queued_len(session_key) > 0 {
                self.held_queues.insert(session_key.to_string());
            }
            true
        } else {
            false
        }
    }

    pub fn is_queue_held(&self, session_key: &str) -> bool {
        self.held_queues.contains(session_key)
    }

    pub fn release_hold(&mut self, session_key: &str) -> bool {
        self.held_queues.remove(session_key)
    }

    /// Clear active turn markers without discarding queued messages (used when `/stop` holds the queue).
    pub fn mark_turn_finished_keep_queue(&mut self, session_key: &str) {
        self.active_sessions.remove(session_key);
        self.active_turns.remove(session_key);
    }

    pub fn send_steer(&self, session_key: &str, text: String) -> bool {
        if let Some(handle) = self.active_turns.get(session_key) {
            if let Some(tx) = &handle.steer_tx {
                return tx.send(text).is_ok();
            }
        }
        false
    }

    pub fn reset_session(&mut self, session_key: &str) -> u64 {
        let _ = self.cancel_active(session_key);
        self.pending_queues.remove(session_key);
        self.held_queues.remove(session_key);
        let gen = self
            .session_generations
            .entry(session_key.to_string())
            .or_insert(0);
        *gen += 1;
        *gen
    }

    pub fn pop_next_queued(&mut self, session_key: &str) -> Option<String> {
        let queue = self.pending_queues.get_mut(session_key)?;
        if queue.is_empty() {
            return None;
        }
        let next = queue.remove(0);
        if queue.is_empty() {
            self.pending_queues.remove(session_key);
        }
        Some(next)
    }

    pub fn mark_idle(&mut self, session_key: &str) -> Vec<String> {
        self.active_sessions.remove(session_key);
        self.active_turns.remove(session_key);
        self.held_queues.remove(session_key);
        self.pending_queues.remove(session_key).unwrap_or_default()
    }

    pub fn admit(&mut self, session_key: &str, text: &str) -> BusyDecision {
        if let Some(ctrl) = ControlCommand::parse(text) {
            return BusyDecision::ControlBypass(ctrl);
        }
        if self.active_sessions.contains(session_key) {
            let q = self
                .pending_queues
                .entry(session_key.to_string())
                .or_default();
            q.push(text.to_string());
            return BusyDecision::Queued { position: q.len() };
        }
        self.held_queues.remove(session_key);
        BusyDecision::ExecuteImmediately
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_len_tracks_pending_messages_and_drains() {
        let mut guard = BusyMessageGuard::default();
        let key = "agent:default:telegram:1";
        assert_eq!(guard.queued_len(key), 0);
        assert_eq!(guard.admit(key, "first"), BusyDecision::ExecuteImmediately);
        guard.mark_active(key);
        assert_eq!(
            guard.admit(key, "second"),
            BusyDecision::Queued { position: 1 }
        );
        assert_eq!(
            guard.admit(key, "third"),
            BusyDecision::Queued { position: 2 }
        );
        assert_eq!(guard.queued_len(key), 2);
        assert_eq!(guard.queue_len(key), 2);
        assert_eq!(
            guard.admit(key, "/queue"),
            BusyDecision::ControlBypass(ControlCommand::Queue)
        );
        assert_eq!(guard.queued_len(key), 2);
        assert_eq!(guard.pop_next_queued(key).as_deref(), Some("second"));
        assert_eq!(guard.queued_len(key), 1);
    }

    #[test]
    fn stop_holds_queue_until_resume_or_new_input_and_new_clears_hold() {
        let mut guard = BusyMessageGuard::default();
        let key = "agent:default:discord:42";

        // 1. /stop without queued items keeps exact message and does not hold.
        guard.register_turn(key, CancellationToken::new(), None);
        let reply_no_q = execute_control_command(
            &Mutex::new(BusyMessageGuard::default()),
            key,
            ControlCommand::Stop,
            "/stop",
            None,
            &ApprovalHooks::default(),
        );
        assert_eq!(reply_no_q, "No active turn running.");

        let m_stop = Mutex::new(BusyMessageGuard::default());
        m_stop
            .lock()
            .unwrap()
            .register_turn(key, CancellationToken::new(), None);
        assert_eq!(
            execute_control_command(
                &m_stop,
                key,
                ControlCommand::Stop,
                "/stop",
                None,
                &ApprovalHooks::default(),
            ),
            "Stopped active turn."
        );
        assert!(!m_stop.lock().unwrap().is_queue_held(key));

        // 2. /stop with queued items holds the queue; /resume releases it.
        guard.register_turn(key, CancellationToken::new(), None);
        assert_eq!(
            guard.admit(key, "queued-1"),
            BusyDecision::Queued { position: 1 }
        );
        let shared = Mutex::new(guard);
        let stop_msg = execute_control_command(
            &shared,
            key,
            ControlCommand::Stop,
            "/stop",
            None,
            &ApprovalHooks::default(),
        );
        assert!(stop_msg.contains("queued messages held"), "{stop_msg}");
        {
            let mut g = shared.lock().unwrap();
            assert!(g.is_queue_held(key));
            g.mark_turn_finished_keep_queue(key);
            assert_eq!(g.queued_len(key), 1);
        }
        let status_msg = execute_control_command(
            &shared,
            key,
            ControlCommand::Status,
            "/status",
            None,
            &ApprovalHooks::default(),
        );
        assert!(status_msg.contains("held=true"), "{status_msg}");

        let resume_msg = execute_control_command(
            &shared,
            key,
            ControlCommand::Resume,
            "/resume",
            None,
            &ApprovalHooks::default(),
        );
        assert_eq!(resume_msg, "Resumed held queue.");
        assert!(!shared.lock().unwrap().is_queue_held(key));
        assert_eq!(
            shared.lock().unwrap().pop_next_queued(key).as_deref(),
            Some("queued-1")
        );

        // 3. New user input releases hold; /new clears both queue and hold.
        {
            let mut g = shared.lock().unwrap();
            g.register_turn(key, CancellationToken::new(), None);
            g.admit(key, "queued-2");
            assert!(g.cancel_active(key));
            g.mark_turn_finished_keep_queue(key);
            assert!(g.is_queue_held(key));
            assert_eq!(
                g.admit(key, "fresh message"),
                BusyDecision::ExecuteImmediately
            );
            assert!(!g.is_queue_held(key));

            g.register_turn(key, CancellationToken::new(), None);
            assert!(g.cancel_active(key));
            assert!(g.is_queue_held(key));
            let _ = g.reset_session(key);
            assert!(!g.is_queue_held(key));
            assert_eq!(g.queued_len(key), 0);
        }
    }
}
