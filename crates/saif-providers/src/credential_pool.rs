use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const EXHAUSTED_TTL_401_SECONDS: u64 = 5 * 60;
pub const EXHAUSTED_TTL_429_SECONDS: u64 = 60 * 60;
pub const EXHAUSTED_TTL_DEFAULT_SECONDS: u64 = 60 * 60;
pub const EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS: u64 = 60;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CooldownKind {
    Transient,
    Quota,
    Window,
    Entitlement,
    Auth,
}

/// Progressive backoff for consecutive transient rate-limit strikes (`30s -> 60s -> 120s -> 300s`).
pub fn transient_bench_seconds(strikes: u32) -> u64 {
    match strikes {
        0 | 1 => 30,
        2 => 60,
        3 => 120,
        _ => 300,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FailureDetail<'a> {
    pub http_status: Option<u16>,
    pub reason: Option<&'a str>,
    pub cooldown_kind: Option<CooldownKind>,
    pub retry_after_secs: Option<u64>,
    pub model: Option<&'a str>,
}

const TERMINAL_AUTH_REASONS: &[&str] = &[
    "token_invalidated",
    "token_revoked",
    "invalid_token",
    "invalid_grant",
    "unauthorized_client",
    "refresh_token_reused",
];

pub fn is_terminal_auth_reason(reason: &str) -> bool {
    let lower = reason.trim().to_ascii_lowercase();
    TERMINAL_AUTH_REASONS.contains(&lower.as_str())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PoolStrategy {
    #[default]
    FillFirst,
    RoundRobin,
    Random,
    LeastUsed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CredStatus {
    #[default]
    Ok,
    Exhausted,
    Dead,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PooledCredential {
    pub id: String,
    pub provider: String,
    pub secret: String,
    pub source: String,
    pub status: CredStatus,
    pub cooldown_until: Option<u64>,
    pub failure_reason: Option<String>,
    pub use_count: u64,
    #[serde(default)]
    pub cooldown_kind: Option<CooldownKind>,
    #[serde(default)]
    pub transient_strikes: u32,
    #[serde(default)]
    pub model_cooldowns: BTreeMap<String, u64>,
    #[serde(default)]
    pub model_cooldown_kinds: BTreeMap<String, CooldownKind>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolDocument {
    pub strategy: PoolStrategy,
    pub providers: BTreeMap<String, Vec<PooledCredential>>,
    #[serde(default)]
    pub rr_cursors: BTreeMap<String, usize>,
}

/// Persistent same-provider multi-credential failover pool (`agent/credential_pool.py` parity).
#[derive(Debug, Clone)]
pub struct CredentialPool {
    path: PathBuf,
    doc: PoolDocument,
}

impl CredentialPool {
    pub fn open(saif_home: &Path) -> Self {
        let path = saif_home.join("auth_pool.json");
        let doc = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path, doc }
    }

    pub fn strategy(&self) -> PoolStrategy {
        self.doc.strategy
    }

    pub fn set_strategy(&mut self, strategy: PoolStrategy) {
        self.doc.strategy = strategy;
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(&self.doc)?;
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(tmp, &self.path)
    }

    pub fn add_credential(&mut self, provider: &str, id: &str, secret: &str, source: &str) {
        let entries = self.doc.providers.entry(provider.to_string()).or_default();
        if let Some(existing) = entries.iter_mut().find(|c| c.id == id) {
            existing.secret = secret.to_string();
            existing.source = source.to_string();
            existing.status = CredStatus::Ok;
            existing.cooldown_until = None;
            existing.failure_reason = None;
            existing.cooldown_kind = None;
            existing.transient_strikes = 0;
            existing.model_cooldowns.clear();
            existing.model_cooldown_kinds.clear();
        } else {
            entries.push(PooledCredential {
                id: id.to_string(),
                provider: provider.to_string(),
                secret: secret.to_string(),
                source: source.to_string(),
                status: CredStatus::Ok,
                cooldown_until: None,
                failure_reason: None,
                use_count: 0,
                cooldown_kind: None,
                transient_strikes: 0,
                model_cooldowns: BTreeMap::new(),
                model_cooldown_kinds: BTreeMap::new(),
            });
        }
    }

    pub fn list(&self, provider: Option<&str>) -> Vec<PooledCredential> {
        match provider {
            Some(p) => self.doc.providers.get(p).cloned().unwrap_or_default(),
            None => self.doc.providers.values().flatten().cloned().collect(),
        }
    }

    pub fn select(&mut self, provider: &str, now_epoch: u64) -> Option<PooledCredential> {
        self.select_excluding(provider, now_epoch, &[])
    }

    /// Select the next eligible credential, skipping any row whose id appears in `exclude`.
    /// `Dead` rows and rows still inside their exhaustion cooldown are never selected.
    pub fn select_excluding(
        &mut self,
        provider: &str,
        now_epoch: u64,
        exclude: &[String],
    ) -> Option<PooledCredential> {
        self.select_for_model(provider, None, now_epoch, exclude)
    }

    /// Select the next eligible credential for `provider` (and optional `model`), honoring both
    /// credential-wide exhaustion and per-model cooldowns while sparing sibling models.
    pub fn select_for_model(
        &mut self,
        provider: &str,
        model: Option<&str>,
        now_epoch: u64,
        exclude: &[String],
    ) -> Option<PooledCredential> {
        let entries = self.doc.providers.get_mut(provider)?;
        for entry in entries.iter_mut() {
            if entry.status == CredStatus::Exhausted {
                if let Some(until) = entry.cooldown_until {
                    if now_epoch >= until {
                        entry.status = CredStatus::Ok;
                        entry.cooldown_until = None;
                        entry.cooldown_kind = None;
                        entry.transient_strikes = 0;
                        entry.failure_reason = None;
                    }
                }
            }
            let kinds = &mut entry.model_cooldown_kinds;
            entry.model_cooldowns.retain(|m, &mut until| {
                let keep = now_epoch < until;
                if !keep {
                    kinds.remove(m);
                }
                keep
            });
        }

        let eligible_indices: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.status == CredStatus::Ok
                    && !exclude.iter().any(|skip| skip == &e.id)
                    && model.is_none_or(|m| {
                        e.model_cooldowns
                            .get(m)
                            .is_none_or(|&until| now_epoch >= until)
                    })
            })
            .map(|(i, _)| i)
            .collect();
        if eligible_indices.is_empty() {
            return None;
        }

        let chosen_idx = match self.doc.strategy {
            PoolStrategy::FillFirst => eligible_indices[0],
            PoolStrategy::RoundRobin => {
                let cursor = self.doc.rr_cursors.entry(provider.to_string()).or_insert(0);
                let pick = eligible_indices[*cursor % eligible_indices.len()];
                *cursor = cursor.wrapping_add(1);
                pick
            }
            PoolStrategy::Random => {
                let mut rng = rand::rng();
                let pos = rng.random_range(0..eligible_indices.len());
                eligible_indices[pos]
            }
            PoolStrategy::LeastUsed => *eligible_indices
                .iter()
                .min_by_key(|&&idx| entries[idx].use_count)
                .unwrap_or(&eligible_indices[0]),
        };

        entries[chosen_idx].use_count += 1;
        Some(entries[chosen_idx].clone())
    }

    pub fn record_failure(
        &mut self,
        provider: &str,
        id: &str,
        http_status: Option<u16>,
        reason: Option<&str>,
        now_epoch: u64,
    ) {
        self.record_failure_detailed(
            provider,
            id,
            &FailureDetail {
                http_status,
                reason,
                ..FailureDetail::default()
            },
            now_epoch,
        );
    }

    /// Record a credential failure with optional cooldown kind, explicit `Retry-After` seconds,
    /// and optional model scope. Model-scoped 429s bench only `model_cooldowns[model]` without
    /// exhausting the whole credential for sibling models.
    pub fn record_failure_detailed(
        &mut self,
        provider: &str,
        id: &str,
        detail: &FailureDetail<'_>,
        now_epoch: u64,
    ) {
        let Some(entries) = self.doc.providers.get_mut(provider) else {
            return;
        };
        let non_dead_count = entries
            .iter()
            .filter(|e| e.status != CredStatus::Dead)
            .count();
        let Some(entry) = entries.iter_mut().find(|e| e.id == id) else {
            return;
        };

        if let Some(r) = detail.reason {
            entry.failure_reason = Some(r.to_string());
            if is_terminal_auth_reason(r) {
                entry.status = CredStatus::Dead;
                entry.cooldown_until = None;
                entry.cooldown_kind = Some(CooldownKind::Auth);
                return;
            }
        }

        if let (Some(model), Some(429), Some(kind)) =
            (detail.model, detail.http_status, detail.cooldown_kind)
        {
            if matches!(
                kind,
                CooldownKind::Window | CooldownKind::Entitlement | CooldownKind::Transient
            ) {
                let ttl = if let Some(secs) = detail.retry_after_secs {
                    secs.max(1)
                } else if kind == CooldownKind::Transient {
                    entry.transient_strikes = entry.transient_strikes.saturating_add(1);
                    let brief = transient_bench_seconds(entry.transient_strikes);
                    if non_dead_count <= 1 {
                        brief.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS)
                    } else {
                        brief
                    }
                } else {
                    EXHAUSTED_TTL_429_SECONDS
                };
                entry
                    .model_cooldowns
                    .insert(model.to_string(), now_epoch.saturating_add(ttl));
                entry.model_cooldown_kinds.insert(model.to_string(), kind);
                return;
            }
        }

        let ttl = if let Some(secs) = detail.retry_after_secs {
            secs.max(1)
        } else if detail.cooldown_kind == Some(CooldownKind::Transient) {
            entry.transient_strikes = entry.transient_strikes.saturating_add(1);
            let brief = transient_bench_seconds(entry.transient_strikes);
            if non_dead_count <= 1 {
                brief.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS)
            } else {
                brief
            }
        } else if non_dead_count <= 1 {
            EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS
        } else {
            match detail.http_status {
                Some(401) => EXHAUSTED_TTL_401_SECONDS,
                Some(429) => EXHAUSTED_TTL_429_SECONDS,
                _ => EXHAUSTED_TTL_DEFAULT_SECONDS,
            }
        };
        entry.status = CredStatus::Exhausted;
        entry.cooldown_until = Some(now_epoch.saturating_add(ttl));
        entry.cooldown_kind = detail.cooldown_kind;
    }

    /// Clear transient/quota/model cooldowns and cooldown kinds for all non-Dead credentials of `provider`.
    pub fn reset_provider_cooldowns(&mut self, provider: &str) {
        let Some(entries) = self.doc.providers.get_mut(provider) else {
            return;
        };
        for entry in entries.iter_mut() {
            if entry.status == CredStatus::Dead {
                continue;
            }
            entry.status = CredStatus::Ok;
            entry.cooldown_until = None;
            entry.cooldown_kind = None;
            entry.transient_strikes = 0;
            entry.failure_reason = None;
            entry.model_cooldowns.clear();
            entry.model_cooldown_kinds.clear();
        }
    }
}

/// Read a migrated or OAuth credential from `<saif_home>/auth.json` if present.
pub fn read_auth_json_secret(saif_home: &Path, provider_id: &str) -> Option<String> {
    let raw = fs::read_to_string(saif_home.join("auth.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if let Some(entry) = val
        .get(provider_id)
        .or_else(|| val.pointer(&format!("/providers/{provider_id}")))
    {
        if let Some(tok) = extract_token_field(entry) {
            return Some(tok);
        }
    }
    if val.get("provider").and_then(|p| p.as_str()) == Some(provider_id) {
        return extract_token_field(&val);
    }
    None
}

fn extract_token_field(entry: &serde_json::Value) -> Option<String> {
    if let Some(s) = entry.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    for key in ["api_key", "access_token", "token", "key"] {
        if let Some(s) = entry.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn select_never_returns_dead_credentials() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "dead1", "sk-dead", "manual");
        pool.add_credential("openai", "live1", "sk-live", "manual");
        pool.record_failure("openai", "dead1", Some(401), Some("token_revoked"), 100);
        for strategy in [
            PoolStrategy::FillFirst,
            PoolStrategy::RoundRobin,
            PoolStrategy::Random,
            PoolStrategy::LeastUsed,
        ] {
            pool.set_strategy(strategy);
            for _ in 0..8 {
                let picked = pool.select("openai", 101).expect("live credential");
                assert_eq!(picked.id, "live1");
            }
        }
        // Even once cooldown windows elapse, Dead stays dead.
        pool.record_failure("openai", "live1", Some(429), None, 100);
        assert!(pool
            .select("openai", u64::MAX)
            .is_some_and(|c| c.id == "live1"));
        let dead = pool
            .list(Some("openai"))
            .into_iter()
            .find(|c| c.id == "dead1")
            .unwrap();
        assert_eq!(dead.status, CredStatus::Dead);
    }

    #[test]
    fn select_returns_none_when_only_dead_remain() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "only", "sk-only", "manual");
        pool.record_failure("openai", "only", Some(401), Some("invalid_grant"), 1);
        assert!(pool.select("openai", u64::MAX).is_none());
    }

    #[test]
    fn select_excluding_skips_listed_ids() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "a", "sk-a", "manual");
        pool.add_credential("openai", "b", "sk-b", "manual");
        let picked = pool
            .select_excluding("openai", 1, &["a".to_string()])
            .unwrap();
        assert_eq!(picked.id, "b");
        assert!(pool
            .select_excluding("openai", 1, &["a".to_string(), "b".to_string()])
            .is_none());
    }

    #[test]
    fn transient_strikes_backoff_progressively_and_quota_keeps_full_hour() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "k1", "sk-1", "manual");
        pool.add_credential("openai", "k2", "sk-2", "manual");

        let transient = FailureDetail {
            http_status: Some(429),
            cooldown_kind: Some(CooldownKind::Transient),
            ..FailureDetail::default()
        };
        for (idx, expected_ttl) in [(1u64, 30u64), (2, 60), (3, 120), (4, 300), (5, 300)] {
            let now = 1000 * idx;
            pool.record_failure_detailed("openai", "k1", &transient, now);
            let row = pool
                .list(Some("openai"))
                .into_iter()
                .find(|c| c.id == "k1")
                .unwrap();
            assert_eq!(row.status, CredStatus::Exhausted);
            assert_eq!(row.cooldown_kind, Some(CooldownKind::Transient));
            assert_eq!(row.cooldown_until, Some(now + expected_ttl));
        }

        let quota = FailureDetail {
            http_status: Some(429),
            cooldown_kind: Some(CooldownKind::Quota),
            ..FailureDetail::default()
        };
        pool.record_failure_detailed("openai", "k2", &quota, 2000);
        let k2 = pool
            .list(Some("openai"))
            .into_iter()
            .find(|c| c.id == "k2")
            .unwrap();
        assert_eq!(k2.cooldown_kind, Some(CooldownKind::Quota));
        assert_eq!(k2.cooldown_until, Some(2000 + EXHAUSTED_TTL_429_SECONDS));
    }

    #[test]
    fn explicit_retry_after_sizes_cooldown_window() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "k1", "sk-1", "manual");
        pool.add_credential("openai", "k2", "sk-2", "manual");
        pool.record_failure_detailed(
            "openai",
            "k1",
            &FailureDetail {
                http_status: Some(429),
                cooldown_kind: Some(CooldownKind::Window),
                retry_after_secs: Some(900),
                ..FailureDetail::default()
            },
            500,
        );
        let k1 = pool
            .list(Some("openai"))
            .into_iter()
            .find(|c| c.id == "k1")
            .unwrap();
        assert_eq!(k1.cooldown_until, Some(1400));
        assert_eq!(pool.select("openai", 1399).unwrap().id, "k2");
        assert_eq!(pool.select("openai", 1400).unwrap().id, "k1");
    }

    #[test]
    fn model_scoped_429_benches_one_model_and_spares_sibling_models() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "k1", "sk-1", "manual");
        pool.add_credential("openai", "k2", "sk-2", "manual");

        pool.record_failure_detailed(
            "openai",
            "k1",
            &FailureDetail {
                http_status: Some(429),
                cooldown_kind: Some(CooldownKind::Entitlement),
                retry_after_secs: Some(600),
                model: Some("gpt-pro"),
                ..FailureDetail::default()
            },
            100,
        );

        let k1 = pool
            .list(Some("openai"))
            .into_iter()
            .find(|c| c.id == "k1")
            .unwrap();
        assert_eq!(k1.status, CredStatus::Ok);
        assert_eq!(k1.model_cooldowns.get("gpt-pro"), Some(&700));
        assert_eq!(
            k1.model_cooldown_kinds.get("gpt-pro"),
            Some(&CooldownKind::Entitlement)
        );

        // `gpt-pro` skips k1 and chooses k2; sibling `gpt-mini` still picks k1.
        assert_eq!(
            pool.select_for_model("openai", Some("gpt-pro"), 200, &[])
                .unwrap()
                .id,
            "k2"
        );
        assert_eq!(
            pool.select_for_model("openai", Some("gpt-mini"), 200, &[])
                .unwrap()
                .id,
            "k1"
        );
        // Once expired, `gpt-pro` picks k1 again and prunes the model cooldown.
        assert_eq!(
            pool.select_for_model("openai", Some("gpt-pro"), 700, &[])
                .unwrap()
                .id,
            "k1"
        );
    }

    #[test]
    fn reset_provider_cooldowns_clears_cooldowns_and_kinds_but_keeps_dead() {
        let tmp = TempDir::new().unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        pool.add_credential("openai", "dead", "sk-d", "manual");
        pool.add_credential("openai", "k1", "sk-1", "manual");
        pool.record_failure("openai", "dead", Some(401), Some("token_revoked"), 100);
        pool.record_failure_detailed(
            "openai",
            "k1",
            &FailureDetail {
                http_status: Some(429),
                cooldown_kind: Some(CooldownKind::Transient),
                ..FailureDetail::default()
            },
            100,
        );
        pool.record_failure_detailed(
            "openai",
            "k1",
            &FailureDetail {
                http_status: Some(429),
                cooldown_kind: Some(CooldownKind::Window),
                retry_after_secs: Some(300),
                model: Some("gpt-5"),
                ..FailureDetail::default()
            },
            100,
        );

        pool.reset_provider_cooldowns("openai");
        let rows = pool.list(Some("openai"));
        let dead = rows.iter().find(|c| c.id == "dead").unwrap();
        let k1 = rows.iter().find(|c| c.id == "k1").unwrap();
        assert_eq!(dead.status, CredStatus::Dead);
        assert_eq!(k1.status, CredStatus::Ok);
        assert_eq!(k1.cooldown_until, None);
        assert_eq!(k1.cooldown_kind, None);
        assert_eq!(k1.transient_strikes, 0);
        assert!(k1.model_cooldowns.is_empty());
        assert!(k1.model_cooldown_kinds.is_empty());
    }

    #[test]
    fn legacy_auth_pool_json_deserializes_cleanly_without_new_fields() {
        let tmp = TempDir::new().unwrap();
        let legacy = serde_json::json!({
            "strategy": "fill_first",
            "providers": {
                "openai": [{
                    "id": "legacy1",
                    "provider": "openai",
                    "secret": "sk-legacy",
                    "source": "manual",
                    "status": "ok",
                    "cooldown_until": null,
                    "failure_reason": null,
                    "use_count": 2
                }]
            }
        });
        fs::write(tmp.path().join("auth_pool.json"), legacy.to_string()).unwrap();
        let mut pool = CredentialPool::open(tmp.path());
        let picked = pool.select("openai", 50).unwrap();
        assert_eq!(picked.id, "legacy1");
        assert_eq!(picked.cooldown_kind, None);
        assert_eq!(picked.transient_strikes, 0);
        assert!(picked.model_cooldowns.is_empty());
    }
}
