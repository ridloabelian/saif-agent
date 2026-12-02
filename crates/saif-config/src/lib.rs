pub mod approval;
pub mod config;
pub mod i18n;
pub mod migrate;
pub mod profile;
pub mod redact;
pub mod secrets;
pub mod skin;
pub mod upstream;

pub use approval::{
    parse_approval_command, ApprovalBroker, ApprovalNotifier, ApprovalOutcome, PendingApprovalInfo,
    SessionApprovalGuard,
};

pub use config::{
    atomic_tmp_suffix, atomic_yaml_write, expand_env_placeholders, load_cli_config, load_config,
    load_effective_config, load_effective_saif_config, normalize_hermes_yaml_compat, AgentSection,
    AuxiliarySection, AuxiliaryTaskConfig, CompressionSection, CronSection, CustomProviderEntry,
    DatabaseSection, DelegationSection, DisplaySection, GatewaySection, McpServerEntry,
    MemorySection, PluginsSection, SaifConfig, SecuritySection, SkillsSection, TerminalSection,
};
pub use i18n::I18nCatalog;
pub use migrate::{migrate_from_hermes, MigrationReport};
pub use profile::{
    clear_named_profile_deleted, default_saif_root, list_live_profiles, mark_named_profile_deleted,
    named_profile_has_identity, named_profile_has_servable_identity, named_profile_is_deleted,
    named_profile_is_live, profile_tombstone_path, resolve_saif_home, validate_profile_id,
    ProfileError, ProfileScope, PROFILE_IDENTITY_MARKERS,
};
pub use redact::redact_sensitive_text;
pub use secrets::{SecretError, SecretScope, SENSITIVE_ENV_PREFIXES, SENSITIVE_ENV_VARS};
pub use skin::{load_skin, SkinColors, SkinConfig};
pub use upstream::{
    glob_matches, parse_git_name_status, ChangedFileEntry, FileClassification, SubsystemDelta,
    SubsystemRule, UpstreamDeltaReport, UpstreamLock,
};
