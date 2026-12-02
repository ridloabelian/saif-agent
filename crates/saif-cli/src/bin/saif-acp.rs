use clap::Parser;
use saif_acp::run_acp_stdio;
use saif_config::{default_saif_root, load_effective_saif_config, ProfileScope};
use saif_core::AgentRunner;
use saif_persistence::SqliteStore;
use saif_plugins::PluginManager;
use saif_tools::{
    register_all_builtin_tools, register_trusted_mcp_tools, McpServerConfig, McpTrustStore,
    ProcessRegistry, TodoStore, ToolRegistry,
};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "saif-acp",
    version,
    about = "Saif Agent Client Protocol stdio server"
)]
struct AcpArgs {
    #[arg(short, long)]
    profile: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = AcpArgs::parse();
    let root = default_saif_root();
    let multiplex = ProfileScope::detect_multiplex_active(&root);
    let profile = Arc::new(ProfileScope::for_profile(
        root,
        args.profile.as_deref(),
        multiplex,
    )?);
    let _ = profile.ensure_layout();
    // Expand `${VAR}` placeholders through the profile's fail-closed `SecretScope`.
    let cfg = Arc::new(load_effective_saif_config(
        &profile.home_dir,
        Some(&profile.secrets),
    )?);
    let store =
        SqliteStore::open_with_journal_mode(&profile.state_db_path(), &cfg.database.journal_mode)
            .ok();
    let registry = ToolRegistry::new();
    register_all_builtin_tools(&registry, ProcessRegistry::new(), TodoStore::default());

    let child_env = profile
        .secrets
        .build_child_env(&profile.home_dir, &cfg.terminal.env_passthrough);
    if !cfg.mcp_servers.is_empty() {
        let trust = McpTrustStore::new(&profile.home_dir);
        let servers: Vec<McpServerConfig> = cfg
            .mcp_servers
            .iter()
            .map(|(name, entry)| McpServerConfig {
                name: name.clone(),
                command: entry.command.clone(),
                args: entry.args.clone(),
                env: entry.env.clone(),
            })
            .collect();
        let _ = register_trusted_mcp_tools(&registry, &servers, &trust, &child_env).await;
    }

    let hooks = PluginManager::new(profile.plugins_dir(), &cfg.plugins.disabled)
        .build_hook_registry(&cfg.plugins.isolation, &profile.logs_dir(), child_env);

    let agent = AgentRunner::new(Arc::clone(&profile), cfg, registry, store, hooks);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    ProfileScope::run_scoped(profile, run_acp_stdio(agent, cwd)).await
}
