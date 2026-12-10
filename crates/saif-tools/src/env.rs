use crate::registry::ToolError;
use async_trait::async_trait;
use saif_platform::{terminate_tree_parent_first, ProcessIdentity};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::{Child, Command};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[async_trait]
pub trait ExecutionEnvironment: Send + Sync {
    fn kind(&self) -> &'static str;
    async fn execute(
        &self,
        command: &str,
        cwd: &Path,
        env_vars: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecResult, ToolError>;
}

/// Verify `cwd` still exists as a directory on disk before running tools against it.
pub fn ensure_existing_cwd(cwd: &Path) -> Result<(), ToolError> {
    if cwd.is_dir() {
        Ok(())
    } else {
        Err(ToolError::Execution(format!(
            "working directory '{}' no longer exists on disk; specify an existing absolute path or workdir",
            cwd.display()
        )))
    }
}

#[derive(Default, Clone)]
pub struct LocalEnv;

#[async_trait]
impl ExecutionEnvironment for LocalEnv {
    fn kind(&self) -> &'static str {
        "local"
    }

    async fn execute(
        &self,
        command: &str,
        cwd: &Path,
        env_vars: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecResult, ToolError> {
        ensure_existing_cwd(cwd)?;
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", command]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        };
        cmd.current_dir(cwd)
            .env_clear()
            .envs(env_vars)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = cmd
            .spawn()
            .map_err(|e| ToolError::Execution(format!("failed spawning command: {e}")))?;
        let pid = child.id();

        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(out)) => Ok(ExecResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                timed_out: false,
            }),
            Ok(Err(e)) => Err(ToolError::Execution(format!("process wait failed: {e}"))),
            Err(_) => {
                if let Some(p) = pid {
                    let _ = terminate_tree_parent_first(p, Duration::from_millis(500));
                }
                Ok(ExecResult {
                    exit_code: 124,
                    stdout: String::new(),
                    stderr: format!("command timed out after {}s", timeout.as_secs()),
                    timed_out: true,
                })
            }
        }
    }
}

/// `-e KEY=VAL` flags so env vars reach the container (the host `docker` CLI env alone does not).
fn docker_env_flags(env_vars: &BTreeMap<String, String>) -> Vec<String> {
    let mut flags = Vec::new();
    for (key, val) in env_vars {
        if key.is_empty() || key.contains('=') || key.contains('\0') || val.contains('\0') {
            continue;
        }
        flags.push("-e".to_string());
        flags.push(format!("{key}={val}"));
    }
    flags
}

fn docker_args_named(
    image: &str,
    container: Option<&str>,
    run_name: Option<&str>,
    command: &str,
    cwd: &Path,
    env_vars: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(container) = container {
        args.extend(["exec".to_string(), "-i".to_string()]);
        args.extend(docker_env_flags(env_vars));
        args.extend([
            container.to_string(),
            "sh".to_string(),
            "-c".to_string(),
            command.to_string(),
        ]);
    } else {
        args.extend(["run".to_string(), "--rm".to_string(), "-i".to_string()]);
        if let Some(name) = run_name {
            args.extend(["--name".to_string(), name.to_string()]);
        }
        args.extend([
            "-v".to_string(),
            format!("{}:/workspace", cwd.display()),
            "-w".to_string(),
            "/workspace".to_string(),
        ]);
        args.extend(docker_env_flags(env_vars));
        args.extend([
            image.to_string(),
            "sh".to_string(),
            "-c".to_string(),
            command.to_string(),
        ]);
    }
    args
}

#[cfg_attr(not(test), allow(dead_code))]
fn docker_args(
    image: &str,
    container: Option<&str>,
    command: &str,
    cwd: &Path,
    env_vars: &BTreeMap<String, String>,
) -> Vec<String> {
    docker_args_named(image, container, None, command, cwd, env_vars)
}

fn docker_cleanup_args(container_name: &str) -> Vec<String> {
    vec![
        "rm".to_string(),
        "-f".to_string(),
        "-v".to_string(),
        container_name.to_string(),
    ]
}

async fn cleanup_ephemeral_docker_container(container_name: &str) {
    let mut cmd = Command::new("docker");
    cmd.args(docker_cleanup_args(container_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await;
}

/// POSIX single-quote a value for safe interpolation into a remote shell command line.
fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Remote command line for `ssh`: honors `cwd` via `cd '<cwd>' && <command>`.
fn ssh_remote_command(cwd: &Path, command: &str) -> String {
    let dir = cwd.display().to_string();
    if dir.is_empty() {
        command.to_string()
    } else {
        format!("cd {} && {command}", shell_single_quote(&dir))
    }
}

#[derive(Clone)]
pub struct DockerEnv {
    pub image: String,
    pub container_name: Option<String>,
}

#[async_trait]
impl ExecutionEnvironment for DockerEnv {
    fn kind(&self) -> &'static str {
        "docker"
    }

    async fn execute(
        &self,
        command: &str,
        cwd: &Path,
        env_vars: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecResult, ToolError> {
        let ephemeral_name = self
            .container_name
            .is_none()
            .then(|| format!("saif-run-{}", &Uuid::new_v4().to_string()[..8]));
        let mut cmd = Command::new("docker");
        cmd.args(docker_args_named(
            &self.image,
            self.container_name.as_deref(),
            ephemeral_name.as_deref(),
            command,
            cwd,
            env_vars,
        ));
        cmd.env_clear()
            .envs(env_vars)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(name) = ephemeral_name.as_deref() {
                    cleanup_ephemeral_docker_container(name).await;
                }
                return Err(ToolError::Execution(format!("docker spawn failed: {e}")));
            }
        };
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(out)) => Ok(ExecResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                timed_out: false,
            }),
            Ok(Err(e)) => {
                if let Some(name) = ephemeral_name.as_deref() {
                    cleanup_ephemeral_docker_container(name).await;
                }
                Err(ToolError::Execution(format!("docker wait failed: {e}")))
            }
            Err(_) => {
                if let Some(name) = ephemeral_name.as_deref() {
                    cleanup_ephemeral_docker_container(name).await;
                }
                Ok(ExecResult {
                    exit_code: 124,
                    stdout: String::new(),
                    stderr: "docker command timed out".to_string(),
                    timed_out: true,
                })
            }
        }
    }
}

#[derive(Clone)]
pub struct SshEnv {
    pub target: String,
    pub port: Option<u16>,
}

#[async_trait]
impl ExecutionEnvironment for SshEnv {
    fn kind(&self) -> &'static str {
        "ssh"
    }

    async fn execute(
        &self,
        command: &str,
        cwd: &Path,
        _env_vars: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecResult, ToolError> {
        let mut cmd = Command::new("ssh");
        if let Some(p) = self.port {
            cmd.args(["-p", &p.to_string()]);
        }
        cmd.arg(&self.target)
            .arg(ssh_remote_command(cwd, command))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| ToolError::Execution(format!("ssh spawn failed: {e}")))?;
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(out)) => Ok(ExecResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                timed_out: false,
            }),
            Ok(Err(e)) => Err(ToolError::Execution(format!("ssh wait failed: {e}"))),
            Err(_) => Ok(ExecResult {
                exit_code: 124,
                stdout: String::new(),
                stderr: "ssh command timed out".to_string(),
                timed_out: true,
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessEntry {
    pub id: String,
    pub command: String,
    pub owner_task_id: Option<String>,
    pub identity: Option<ProcessIdentity>,
    pub started_at: u64,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub output_tail: String,
}

/// Upper bound for the captured stdout/stderr tail of a background process.
pub const BACKGROUND_OUTPUT_CAP_BYTES: usize = 8 * 1024;

/// Bounded ring-style capture: keeps only the newest `BACKGROUND_OUTPUT_CAP_BYTES` bytes.
#[derive(Default)]
struct OutputCapture {
    buf: Vec<u8>,
    truncated: bool,
}

impl OutputCapture {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        if self.buf.len() > BACKGROUND_OUTPUT_CAP_BYTES {
            let excess = self.buf.len() - BACKGROUND_OUTPUT_CAP_BYTES;
            self.buf.drain(..excess);
            self.truncated = true;
        }
    }

    /// Lossy-decoded, secret-scrubbed tail. When older bytes were dropped, the (possibly cut)
    /// first line is discarded so a half-cut secret never leaks past the redaction regexes.
    fn redacted_tail(&self) -> String {
        let text = String::from_utf8_lossy(&self.buf);
        let visible: &str = if self.truncated {
            match text.find('\n') {
                Some(pos) => &text[pos + 1..],
                None => "",
            }
        } else {
            &text
        };
        crate::secret_redact::redact_ecosystem_secrets(visible)
    }
}

fn spawn_output_reader<R>(mut reader: R, capture: Arc<Mutex<OutputCapture>>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 2048];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = capture.lock() {
                        guard.push(&chunk[..n]);
                    }
                }
            }
        }
    });
}

struct TrackedProcess {
    entry: ProcessEntry,
    child: Option<Child>,
    output: Arc<Mutex<OutputCapture>>,
}

/// Process registry for background commands (`process_manage`: list/poll/kill/handoff).
#[derive(Clone, Default)]
pub struct ProcessRegistry {
    inner: Arc<Mutex<HashMap<String, TrackedProcess>>>,
}

impl ProcessRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn_background(
        &self,
        command: &str,
        cwd: &Path,
        env_vars: &BTreeMap<String, String>,
        owner_task_id: Option<String>,
    ) -> Result<ProcessEntry, ToolError> {
        // Pipes are drained by reader tasks; without a runtime nobody could drain them (the child
        // would block once the pipe buffer fills), so fall back to discarding output.
        let capture_output = tokio::runtime::Handle::try_current().is_ok();
        let (out_stdio, err_stdio) = if capture_output {
            (Stdio::piped(), Stdio::piped())
        } else {
            (Stdio::null(), Stdio::null())
        };
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command])
            .current_dir(cwd)
            .env_clear()
            .envs(env_vars)
            .stdout(out_stdio)
            .stderr(err_stdio);
        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::Execution(format!("background spawn failed: {e}")))?;
        let output = Arc::new(Mutex::new(OutputCapture::default()));
        if let Some(stdout) = child.stdout.take() {
            spawn_output_reader(stdout, Arc::clone(&output));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_output_reader(stderr, Arc::clone(&output));
        }
        let identity = child.id().and_then(ProcessIdentity::probe);
        let id = format!("proc-{}", &Uuid::new_v4().to_string()[..8]);
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entry = ProcessEntry {
            id: id.clone(),
            command: command.to_string(),
            owner_task_id,
            identity,
            started_at,
            exited: false,
            exit_code: None,
            output_tail: String::new(),
        };
        if let Ok(mut map) = self.inner.lock() {
            map.insert(
                id,
                TrackedProcess {
                    entry: entry.clone(),
                    child: Some(child),
                    output,
                },
            );
        }
        Ok(entry)
    }

    pub fn list(&self) -> Vec<ProcessEntry> {
        let Ok(mut map) = self.inner.lock() else {
            return Vec::new();
        };
        for proc in map.values_mut() {
            if let Some(child) = proc.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    proc.entry.exited = true;
                    proc.entry.exit_code = status.code();
                }
            }
            if let Ok(capture) = proc.output.lock() {
                proc.entry.output_tail = capture.redacted_tail();
            }
        }
        map.values().map(|p| p.entry.clone()).collect()
    }

    pub fn transfer_ownership(&self, id: &str, new_owner_task_id: Option<String>) -> bool {
        let Ok(mut map) = self.inner.lock() else {
            return false;
        };
        if let Some(proc) = map.get_mut(id) {
            proc.entry.owner_task_id = new_owner_task_id;
            return true;
        }
        false
    }

    pub fn kill(&self, id: &str, grace: Duration) -> Result<bool, ToolError> {
        let pid = {
            let Ok(mut map) = self.inner.lock() else {
                return Ok(false);
            };
            let Some(proc) = map.get_mut(id) else {
                return Ok(false);
            };
            proc.entry.exited = true;
            proc.entry.identity.map(|i| i.pid)
        };
        if let Some(p) = pid {
            let _ = terminate_tree_parent_first(p, grace);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sh_env() -> BTreeMap<String, String> {
        BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())])
    }

    async fn wait_for<F: Fn(&ProcessEntry) -> bool>(
        reg: &ProcessRegistry,
        id: &str,
        pred: F,
    ) -> ProcessEntry {
        for _ in 0..200 {
            if let Some(e) = reg.list().into_iter().find(|e| e.id == id) {
                if pred(&e) {
                    return e;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("process {id} never satisfied predicate");
    }

    #[test]
    fn docker_run_and_exec_receive_env_flags() {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_string(), "bar baz".to_string());
        env.insert("BAD=KEY".to_string(), "x".to_string());
        let run = docker_args("img:1", None, "echo hi", Path::new("/w"), &env);
        let e_pos = run.iter().position(|a| a == "-e").expect("-e flag");
        assert_eq!(run[e_pos + 1], "FOO=bar baz");
        assert!(!run.iter().any(|a| a.starts_with("BAD=KEY")));
        let img_pos = run.iter().position(|a| a == "img:1").unwrap();
        assert!(e_pos < img_pos, "env flags must precede the image");
        assert_eq!(run.last().unwrap(), "echo hi");

        let exec = docker_args("img:1", Some("ctr"), "echo hi", Path::new("/w"), &env);
        let e_pos = exec.iter().position(|a| a == "-e").expect("-e flag");
        let ctr_pos = exec.iter().position(|a| a == "ctr").unwrap();
        assert_eq!(exec[0], "exec");
        assert!(e_pos < ctr_pos, "env flags must precede the container");
        assert_eq!(exec[e_pos + 1], "FOO=bar baz");
    }

    #[test]
    fn ssh_remote_command_honors_cwd_with_safe_quoting() {
        assert_eq!(
            ssh_remote_command(Path::new("/srv/app"), "ls -la"),
            "cd '/srv/app' && ls -la"
        );
        assert_eq!(
            ssh_remote_command(Path::new("/tmp/it's"), "pwd"),
            "cd '/tmp/it'\\''s' && pwd"
        );
    }

    #[test]
    fn output_capture_is_bounded_and_drops_cut_first_line() {
        let mut cap = OutputCapture::default();
        for _ in 0..2000 {
            cap.push(b"0123456789abcdef\n");
        }
        assert_eq!(cap.buf.len(), BACKGROUND_OUTPUT_CAP_BYTES);
        assert!(cap.truncated);
        let tail = cap.redacted_tail();
        assert!(tail.len() <= BACKGROUND_OUTPUT_CAP_BYTES);
        assert!(tail.starts_with("0123456789abcdef"));
    }

    #[tokio::test]
    async fn background_output_is_captured_bounded_and_redacted() {
        let tmp = TempDir::new().unwrap();
        let reg = ProcessRegistry::new();
        let entry = reg
            .spawn_background(
                "echo visible-line; echo Authorization: Bearer abcdefghijklmnop123456; echo sk-abcdefghijklmnopqrstuvwxyz1234 >&2",
                tmp.path(),
                &sh_env(),
                None,
            )
            .unwrap();
        let done = wait_for(&reg, &entry.id, |e| {
            e.exited && e.output_tail.contains("visible-line") && e.output_tail.contains("REDACTED")
        })
        .await;
        assert!(done.output_tail.contains("visible-line"));
        assert!(!done.output_tail.contains("abcdefghijklmnop123456"));
        assert!(!done
            .output_tail
            .contains("sk-abcdefghijklmnopqrstuvwxyz1234"));

        // A noisy process must neither block (pipes are drained) nor exceed the cap.
        let noisy = reg
            .spawn_background(
                "i=0; while [ $i -lt 4000 ]; do echo aaaaaaaaaaaaaaaaaaaa; i=$((i+1)); done; echo END-MARK",
                tmp.path(),
                &sh_env(),
                None,
            )
            .unwrap();
        let done = wait_for(&reg, &noisy.id, |e| {
            e.exited && e.output_tail.contains("END-MARK")
        })
        .await;
        assert!(done.output_tail.len() <= BACKGROUND_OUTPUT_CAP_BYTES);
        assert_eq!(done.exit_code, Some(0));
    }

    #[tokio::test]
    async fn local_env_times_out_and_kills_child() {
        let tmp = TempDir::new().unwrap();
        let res = LocalEnv
            .execute(
                "sleep 30",
                tmp.path(),
                &sh_env(),
                Duration::from_millis(200),
            )
            .await
            .unwrap();
        assert!(res.timed_out);
        assert_eq!(res.exit_code, 124);
    }

    #[test]
    fn docker_ephemeral_run_names_container_and_cleans_volumes() {
        let args = docker_args_named(
            "alpine:latest",
            None,
            Some("saif-run-1234"),
            "echo ok",
            Path::new("/w"),
            &BTreeMap::new(),
        );
        assert!(args.contains(&"--rm".to_string()));
        let name_pos = args.iter().position(|a| a == "--name").unwrap();
        assert_eq!(args[name_pos + 1], "saif-run-1234");
        assert_eq!(
            docker_cleanup_args("saif-run-1234"),
            vec!["rm", "-f", "-v", "saif-run-1234"]
        );
    }

    #[tokio::test]
    async fn local_env_rejects_deleted_cwd_cleanly() {
        let tmp = TempDir::new().unwrap();
        let gone = tmp.path().join("deleted-dir");
        std::fs::create_dir(&gone).unwrap();
        std::fs::remove_dir(&gone).unwrap();
        let err = LocalEnv
            .execute("echo hi", &gone, &sh_env(), Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no longer exists on disk"),
            "{err}"
        );
    }
}
