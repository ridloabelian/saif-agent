use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::Stdio;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};

#[derive(Debug, Error)]
pub enum PluginHostError {
    #[error("plugin host I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("plugin host JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("plugin host protocol error: {0}")]
    Protocol(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotePluginRpc {
    pub id: u64,
    pub method: String,
    pub params: Value,
}

/// Out-of-process plugin boundary (`plugins.isolation: host` parity).
/// Runs third-party plugins in a child process with scrubbed profile env over NDJSON stdio.
///
/// The stdout `BufReader` is created once and kept for the client's lifetime so buffered bytes
/// from one response are never discarded between calls, and the child is killed on drop so a
/// timed-out or abandoned client never leaks a plugin process.
pub struct PluginHostClient {
    child: Child,
    stdout: Option<BufReader<ChildStdout>>,
    next_id: u64,
}

impl PluginHostClient {
    pub fn spawn(
        program: &str,
        args: &[String],
        child_env: &BTreeMap<String, String>,
    ) -> Result<Self, PluginHostError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .envs(child_env)
            .env("SAIF_PLUGIN_HOST_PROCESS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().map(BufReader::new);
        Ok(Self {
            child,
            stdout,
            next_id: 1,
        })
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, PluginHostError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = RemotePluginRpc {
            id,
            method: method.to_string(),
            params,
        };
        let line = serde_json::to_string(&req)? + "\n";
        let stdin = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| PluginHostError::Protocol("plugin host stdin closed".to_string()))?;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;

        let reader = self
            .stdout
            .as_mut()
            .ok_or_else(|| PluginHostError::Protocol("plugin host stdout closed".to_string()))?;
        let mut resp_line = String::new();
        let n = reader.read_line(&mut resp_line).await?;
        if n == 0 {
            return Err(PluginHostError::Protocol(
                "plugin host closed stdout before responding".to_string(),
            ));
        }
        let val: Value = serde_json::from_str(resp_line.trim())?;
        Ok(val.get("result").cloned().unwrap_or(val))
    }

    pub async fn shutdown(&mut self) -> Result<(), PluginHostError> {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    fn echo_env() -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".to_string(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
        );
        env
    }

    #[tokio::test]
    async fn persistent_reader_handles_multiple_buffered_responses() {
        // The child writes BOTH responses as soon as it reads the first request, so both lines
        // land in one pipe buffer. A per-call BufReader would drop the second line.
        let script = r#"read a; printf '{"result":1}\n{"result":2}\n'; read b; sleep 5"#;
        let mut client =
            PluginHostClient::spawn("sh", &["-c".to_string(), script.to_string()], &echo_env())
                .unwrap();
        let first = client.call("one", json!({})).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let second = client.call("two", json!({})).await.unwrap();
        assert_eq!(first, json!(1));
        assert_eq!(second, json!(2));
        client.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn eof_is_reported_as_protocol_error() {
        let mut client =
            PluginHostClient::spawn("sh", &["-c".to_string(), "read a".to_string()], &echo_env())
                .unwrap();
        let err = client.call("x", json!({})).await.unwrap_err();
        assert!(matches!(err, PluginHostError::Protocol(_)));
    }
}
