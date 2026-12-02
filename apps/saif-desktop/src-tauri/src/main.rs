//! Pure-Rust Tauri v2 Desktop shell (`apps/desktop` parity):
//! - Spawns `saif dashboard --listen 127.0.0.1:8787` (SPA enabled, NOT headless `serve`) as a child
//!   process bound to the app lifetime, authenticated via `SAIF_SERVE_TOKEN`.
//! - Spawns `saif gateway run` DETACHED so messaging bots survive Desktop quit (`gateway/AGENTS.md`).
//! - Verifies updater release payloads via SHA-256 digests cleanly.

use sha2::{Digest, Sha256};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use tauri::Manager;

struct ServeHandle(Mutex<Option<Child>>);

#[derive(Debug, Clone)]
pub struct ServeSidecarConfig {
    pub listen_addr: String,
    pub session_token: String,
}

/// Dashboard sidecar port; `8788` is reserved for `saif gateway run`.
pub const DEFAULT_DASHBOARD_ADDR: &str = "127.0.0.1:8787";
pub const DEFAULT_SESSION_TOKEN: &str = "desktop-local";

impl Default for ServeSidecarConfig {
    fn default() -> Self {
        Self {
            listen_addr: DEFAULT_DASHBOARD_ADDR.to_string(),
            session_token: DEFAULT_SESSION_TOKEN.to_string(),
        }
    }
}

impl ServeSidecarConfig {
    pub fn args(&self) -> Vec<String> {
        vec![
            "dashboard".to_string(),
            "--listen".to_string(),
            self.listen_addr.clone(),
        ]
    }

    /// Environment passed to the sidecar. Deliberately omits `SAIF_SERVE_HEADLESS`
    /// so the dashboard SPA stays enabled.
    pub fn envs(&self) -> Vec<(String, String)> {
        vec![("SAIF_SERVE_TOKEN".to_string(), self.session_token.clone())]
    }
}

/// Verify downloaded updater bundle checksum before executing self-update.
pub fn verify_release_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let actual = hex::encode(Sha256::digest(bytes));
    actual.eq_ignore_ascii_case(expected_hex.trim())
}

#[tauri::command]
fn start_detached_gateway(saif_bin: String, listen_addr: String) -> Result<u32, String> {
    let mut cmd = Command::new(&saif_bin);
    cmd.args(["gateway", "run", "--listen", &listen_addr])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc_setsid();
                Ok(())
            });
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning detached gateway: {e}"))?;
    Ok(child.id())
}

#[tauri::command]
fn verify_update_digest(payload: Vec<u8>, expected_sha256: String) -> bool {
    verify_release_sha256(&payload, &expected_sha256)
}

#[cfg(unix)]
fn libc_setsid() {
    extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        let _ = setsid();
    }
}

fn main() {
    let cfg = ServeSidecarConfig::default();
    let serve_child = Command::new("saif")
        .args(cfg.args())
        .envs(cfg.envs())
        .env_remove("SAIF_SERVE_HEADLESS")
        .spawn()
        .ok();

    tauri::Builder::default()
        .manage(ServeHandle(Mutex::new(serve_child)))
        .invoke_handler(tauri::generate_handler![
            start_detached_gateway,
            verify_update_digest
        ])
        .build(tauri::generate_context!())
        .expect("error building Saif Desktop")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                let state = app_handle.state::<ServeHandle>();
                if let Ok(mut guard) = state.0.lock() {
                    if let Some(mut child) = guard.take() {
                        let _ = child.kill();
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_defaults_to_dashboard_on_8787_without_headless_env() {
        let cfg = ServeSidecarConfig::default();
        assert_eq!(cfg.listen_addr, "127.0.0.1:8787");
        assert_eq!(cfg.args(), ["dashboard", "--listen", "127.0.0.1:8787"]);
        let envs = cfg.envs();
        assert!(envs
            .iter()
            .any(|(k, v)| k == "SAIF_SERVE_TOKEN" && v == "desktop-local"));
        assert!(envs.iter().all(|(k, _)| k != "SAIF_SERVE_HEADLESS"));
    }

    #[test]
    fn release_digest_comparison_is_case_insensitive_and_trimmed() {
        let digest = hex::encode(Sha256::digest(b"payload"));
        assert!(verify_release_sha256(b"payload", &digest.to_uppercase()));
        assert!(verify_release_sha256(b"payload", &format!(" {digest}\n")));
        assert!(!verify_release_sha256(b"other", &digest));
    }
}
