pub mod browser;
pub mod builtin_tools;
pub mod cloud_env;
pub mod env;
pub mod fs_tools;
pub mod fuzzy_match;
pub mod governance_anchor;
pub mod mcp;
pub mod media_tools;
pub mod patch_parser;
pub mod registry;
pub mod secret_redact;
pub mod web_tools;

#[cfg(test)]
pub(crate) mod test_support {
    use crate::registry::ToolContext;
    use saif_config::{ProfileScope, SaifConfig};
    use std::path::Path;
    use std::sync::Arc;

    /// Build a `ToolContext` rooted in `root` (use a `TempDir`) with default config.
    pub(crate) fn test_ctx(root: &Path, delegated: bool, cfg: SaifConfig) -> ToolContext {
        test_ctx_with_env(root, delegated, cfg, "")
    }

    /// Like [`test_ctx`], but seeds `<home>/.env` with `env_text` before the profile loads.
    pub(crate) fn test_ctx_with_env(
        root: &Path,
        delegated: bool,
        cfg: SaifConfig,
        env_text: &str,
    ) -> ToolContext {
        let home = root.join("saif_home");
        if !env_text.is_empty() {
            std::fs::create_dir_all(&home).expect("mkdir home");
            std::fs::write(home.join(".env"), env_text).expect("write .env");
        }
        let profile = Arc::new(ProfileScope::for_root(home, false));
        profile.ensure_layout().expect("ensure_layout");
        let cwd = root.join("work");
        std::fs::create_dir_all(&cwd).expect("mkdir cwd");
        ToolContext {
            session_id: "sess-test".to_string(),
            cwd,
            profile,
            config: Arc::new(cfg),
            store: None,
            kanban: None,
            task_id: None,
            spawn_depth: 0,
            is_delegated_child: delegated,
        }
    }
}

pub use browser::{
    normalize_origin, BrowserVault, CdpClient, CdpSupervisorRegistry, SecretRedactor,
    VaultLoginItem,
};
pub use builtin_tools::{
    detect_dangerous_command, detect_remote_vcs_writes, register_all_builtin_tools,
    register_all_builtin_tools_with_cdp, TodoItem, TodoStore,
};
pub use cloud_env::{DaytonaEnv, ModalEnv, SnapshotLedger, VercelSandboxEnv};
pub use code_exec::{
    config_bool, truncate_stdout_bytes, DEFAULT_MAX_TOOL_CALLS, MAX_SPILLED_STDOUT_BYTES,
    MAX_STDERR_BYTES, MAX_STDOUT_BYTES, SANDBOX_ALLOWED_TOOLS,
};
pub mod code_exec;
pub use env::{
    ensure_existing_cwd, DockerEnv, ExecResult, ExecutionEnvironment, LocalEnv, ProcessEntry,
    ProcessRegistry, SshEnv,
};
pub use fs_tools::is_pseudo_filesystem_write_path;
pub use fuzzy_match::{fuzzy_find_and_replace, FuzzyReplaceResult};
pub use governance_anchor::{
    compute_governance_bundle_digest, compute_sub_ledger_merkle_root,
    verify_governance_anchor_bundle, GovernanceVerificationIssue, GovernanceVerificationResult,
    GOVERNANCE_ANCHOR_CONTRACT,
};
pub use mcp::{
    register_trusted_mcp_endpoints, register_trusted_mcp_entries, register_trusted_mcp_tools,
    sanitize_mcp_display_text, strip_mcp_meta_keys, validate_mcp_tool_schema, McpClient,
    McpEndpointConfig, McpHttpClient, McpServerConfig, McpTrustStore, MAX_MCP_TOOL_RESULT_BYTES,
};
pub use media_tools::{
    enforce_byte_limit, tts_response_format_from_path, wrap_pcm_as_wav,
    TTS_RESPONSE_BODY_LIMIT_BYTES,
};
pub use patch_parser::{parse_v4a_patch, Hunk, HunkLine, OperationType, PatchOperation};
pub use registry::{
    register_default_toolsets, ToolContext, ToolError, ToolHandler, ToolRegistry, ToolsetCatalog,
    CORE_TOOLS,
};
pub use secret_redact::redact_ecosystem_secrets;
