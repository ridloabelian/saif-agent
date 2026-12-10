use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

pub const GOVERNANCE_ANCHOR_CONTRACT: &str = "waqf-governance-anchor-v1";
const MAX_NAZHIR_SHARE_RATIO: f64 = 0.10;
const FLOAT_EPSILON: f64 = 1e-9;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernanceVerificationIssue {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernanceVerificationResult {
    pub valid: bool,
    pub bundle_id: String,
    pub node_id: String,
    pub policy_epoch: Option<u64>,
    pub entry_count: usize,
    pub head_record_hash: String,
    pub sub_ledger_merkle_root: String,
    pub bundle_digest: String,
    pub errors: Vec<GovernanceVerificationIssue>,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha256_bytes(bytes))
}

fn is_hex_64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn canonical_json_with_separators(
    value: &Value,
    item_sep: &str,
    kv_sep: &str,
) -> Result<String, String> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_string(value).map_err(|e| e.to_string())
        }
        Value::Array(items) => {
            let mut rendered = Vec::with_capacity(items.len());
            for item in items {
                rendered.push(canonical_json_with_separators(item, item_sep, kv_sep)?);
            }
            Ok(format!("[{}]", rendered.join(item_sep)))
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut rendered = Vec::with_capacity(sorted.len());
            for (key, val) in sorted {
                let k = serde_json::to_string(key).map_err(|e| e.to_string())?;
                let v = canonical_json_with_separators(val, item_sep, kv_sep)?;
                rendered.push(format!("{k}{kv_sep}{v}"));
            }
            Ok(format!("{{{}}}", rendered.join(item_sep)))
        }
    }
}

/// Compute sorted-pair promote-odd SHA-256 Merkle root matching `waqf-chain` & `waqf-agentic-workflow`.
///
/// Items that are already 64-char hex digests are decoded directly to 32-byte leaves;
/// arbitrary strings (e.g. `"rec-0"`) are SHA-256 hashed into 32-byte leaves first.
pub fn compute_sub_ledger_merkle_root(item_hashes: &[String]) -> String {
    if item_hashes.is_empty() {
        return sha256_hex(b"empty");
    }

    let mut level: Vec<[u8; 32]> = item_hashes
        .iter()
        .map(|item| {
            if is_hex_64(item) {
                let decoded = hex::decode(item).unwrap_or_default();
                if decoded.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&decoded);
                    return arr;
                }
            }
            sha256_bytes(item.as_bytes())
        })
        .collect();

    if level.len() == 1 {
        return hex::encode(level[0]);
    }

    while level.len() > 1 {
        let mut next_level = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            if pair.len() == 1 {
                next_level.push(pair[0]);
            } else {
                let (first, second) = if pair[0] <= pair[1] {
                    (&pair[0], &pair[1])
                } else {
                    (&pair[1], &pair[0])
                };
                let mut combined = [0u8; 64];
                combined[..32].copy_from_slice(first);
                combined[32..].copy_from_slice(second);
                next_level.push(sha256_bytes(&combined));
            }
        }
        level = next_level;
    }

    hex::encode(level[0])
}

/// Compute the compact sorted 9-key SHA-256 bundle digest for `waqf-governance-anchor-v1`.
pub fn compute_governance_bundle_digest(bundle: &Value) -> Result<String, String> {
    let snap = bundle
        .get("policy_snapshot")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing object 'policy_snapshot'".to_string())?;

    let mut payload = BTreeMap::new();
    payload.insert(
        "bundle_id",
        bundle
            .get("bundle_id")
            .cloned()
            .ok_or_else(|| "missing 'bundle_id'".to_string())?,
    );
    payload.insert(
        "contract",
        bundle
            .get("contract")
            .cloned()
            .ok_or_else(|| "missing 'contract'".to_string())?,
    );
    payload.insert(
        "entry_count",
        bundle
            .get("entry_count")
            .cloned()
            .ok_or_else(|| "missing 'entry_count'".to_string())?,
    );
    payload.insert(
        "genesis_hash",
        bundle
            .get("genesis_hash")
            .cloned()
            .ok_or_else(|| "missing 'genesis_hash'".to_string())?,
    );
    payload.insert(
        "head_record_hash",
        bundle
            .get("head_record_hash")
            .cloned()
            .ok_or_else(|| "missing 'head_record_hash'".to_string())?,
    );
    payload.insert(
        "node_id",
        bundle
            .get("node_id")
            .cloned()
            .ok_or_else(|| "missing 'node_id'".to_string())?,
    );
    payload.insert(
        "policy_epoch",
        snap.get("policy_epoch")
            .cloned()
            .ok_or_else(|| "missing 'policy_snapshot.policy_epoch'".to_string())?,
    );
    payload.insert(
        "policy_hash",
        snap.get("policy_hash")
            .cloned()
            .ok_or_else(|| "missing 'policy_snapshot.policy_hash'".to_string())?,
    );
    payload.insert(
        "sub_ledger_merkle_root",
        bundle
            .get("sub_ledger_merkle_root")
            .cloned()
            .ok_or_else(|| "missing 'sub_ledger_merkle_root'".to_string())?,
    );

    let compact = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    Ok(sha256_hex(compact.as_bytes()))
}

fn compute_governance_entry_record_hash(entry: &Value, compact: bool) -> Result<String, String> {
    let mut body = serde_json::Map::new();
    body.insert(
        "decision".to_string(),
        entry.get("decision").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "grant_id".to_string(),
        entry.get("grant_id").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "index".to_string(),
        entry.get("index").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "node".to_string(),
        entry.get("node").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "payload_hash".to_string(),
        entry.get("payload_hash").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "policy_epoch".to_string(),
        entry.get("policy_epoch").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "prev_hash".to_string(),
        entry.get("prev_hash").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "schemes".to_string(),
        entry
            .get("schemes")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    body.insert(
        "stage".to_string(),
        entry.get("stage").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "status".to_string(),
        entry.get("status").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "timestamp_utc".to_string(),
        entry.get("timestamp_utc").cloned().unwrap_or(Value::Null),
    );

    let canonical = if compact {
        canonical_json_with_separators(&Value::Object(body), ",", ":")?
    } else {
        canonical_json_with_separators(&Value::Object(body), ", ", ": ")?
    };
    Ok(sha256_hex(canonical.as_bytes()))
}

fn push_issue(
    errors: &mut Vec<GovernanceVerificationIssue>,
    code: &str,
    message: impl Into<String>,
    entry_index: Option<usize>,
) {
    errors.push(GovernanceVerificationIssue {
        code: code.to_string(),
        message: message.into(),
        entry_index,
    });
}

/// Cryptographically verify a `waqf-governance-anchor-v1` anchor bundle.
pub fn verify_governance_anchor_bundle(bundle: &Value) -> GovernanceVerificationResult {
    let mut errors = Vec::new();

    let contract = bundle.get("contract").and_then(Value::as_str).unwrap_or("");
    let bundle_id = bundle
        .get("bundle_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let node_id = bundle
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let genesis_raw = bundle
        .get("genesis_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let genesis_lower = genesis_raw.to_ascii_lowercase();
    let expected_genesis = "0".repeat(64);
    let entries = bundle
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_entries_array = bundle.get("entries").and_then(Value::as_array).is_some();

    if contract != GOVERNANCE_ANCHOR_CONTRACT {
        push_issue(
            &mut errors,
            "INVALID_CONTRACT",
            format!("Expected contract '{GOVERNANCE_ANCHOR_CONTRACT}', got '{contract}'."),
            None,
        );
    }
    if bundle_id.trim().is_empty() {
        push_issue(
            &mut errors,
            "MISSING_BUNDLE_ID",
            "bundle_id must be a non-empty string.",
            None,
        );
    }
    if node_id.trim().is_empty() {
        push_issue(
            &mut errors,
            "MISSING_NODE_ID",
            "node_id must be a non-empty string.",
            None,
        );
    }
    if !is_hex_64(&genesis_lower) || genesis_lower != expected_genesis {
        push_issue(
            &mut errors,
            "INVALID_GENESIS_HASH",
            format!("genesis_hash must equal {expected_genesis}."),
            None,
        );
    }

    let declared_count = bundle.get("entry_count").and_then(Value::as_u64);
    if !has_entries_array || declared_count != Some(entries.len() as u64) {
        push_issue(
            &mut errors,
            "ENTRY_COUNT_MISMATCH",
            format!(
                "entry_count ({}) does not match entries length ({}).",
                declared_count
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "invalid".to_string()),
                entries.len()
            ),
            None,
        );
    }

    let snap = bundle.get("policy_snapshot").and_then(Value::as_object);
    let policy_epoch = snap
        .and_then(|s| s.get("policy_epoch"))
        .and_then(Value::as_u64)
        .filter(|e| *e >= 1);
    if policy_epoch.is_none() {
        push_issue(
            &mut errors,
            "INVALID_POLICY_EPOCH",
            "policy_snapshot.policy_epoch must be an integer >= 1.",
            None,
        );
    }

    let policy_hash = snap
        .and_then(|s| s.get("policy_hash"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_hex_64(policy_hash) {
        push_issue(
            &mut errors,
            "INVALID_POLICY_HASH",
            "policy_snapshot.policy_hash must be a valid 64-char SHA-256 hex digest.",
            None,
        );
    }

    let ratio = snap
        .and_then(|s| s.get("max_nazhir_share_ratio"))
        .and_then(Value::as_f64);
    match ratio {
        Some(r) if r.is_finite() && (0.0..=MAX_NAZHIR_SHARE_RATIO + FLOAT_EPSILON).contains(&r) => {
        }
        _ => push_issue(
            &mut errors,
            "NAZHIR_SHARE_RATIO_EXCEEDED",
            "policy_snapshot.max_nazhir_share_ratio must be within [0, 0.10].",
            None,
        ),
    }

    let mdr_required = snap
        .and_then(|s| s.get("require_full_mdr_subsidy"))
        .and_then(Value::as_bool)
        == Some(true);
    if !mdr_required {
        push_issue(
            &mut errors,
            "MDR_SUBSIDY_NOT_REQUIRED",
            "policy_snapshot.require_full_mdr_subsidy must be true.",
            None,
        );
    }

    let frozen_stages: HashSet<String> = snap
        .and_then(|s| s.get("frozen_stages"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut expected_prev = if is_hex_64(&genesis_lower) {
        genesis_lower.clone()
    } else {
        expected_genesis
    };
    let mut entry_record_hashes = Vec::with_capacity(entries.len());

    for (i, entry) in entries.iter().enumerate() {
        let entry_idx = entry.get("index").and_then(Value::as_u64);
        if entry_idx != Some(i as u64) {
            push_issue(
                &mut errors,
                "NON_SEQUENTIAL_ENTRY_INDEX",
                format!(
                    "Entry at position {i} has non-sequential index {}.",
                    entry_idx
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "invalid".to_string())
                ),
                Some(i),
            );
        }

        let payload_hash = entry
            .get("payload_hash")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prev_hash = entry.get("prev_hash").and_then(Value::as_str).unwrap_or("");
        let record_hash = entry
            .get("record_hash")
            .and_then(Value::as_str)
            .unwrap_or("");
        let record_lower = record_hash.to_ascii_lowercase();
        entry_record_hashes.push(record_lower.clone());

        if !is_hex_64(payload_hash) || !is_hex_64(prev_hash) || !is_hex_64(&record_lower) {
            push_issue(
                &mut errors,
                "INVALID_ENTRY_HASH",
                format!("Entry #{i} has malformed 64-char hex hash field(s)."),
                Some(i),
            );
        } else {
            if prev_hash.to_ascii_lowercase() != expected_prev {
                push_issue(
                    &mut errors,
                    "ENTRY_PREV_HASH_MISMATCH",
                    format!("Entry #{i} prev_hash mismatch (expected {expected_prev})."),
                    Some(i),
                );
            }

            let py_hash = compute_governance_entry_record_hash(entry, false).unwrap_or_default();
            let compact_hash =
                compute_governance_entry_record_hash(entry, true).unwrap_or_default();
            if record_lower != py_hash && record_lower != compact_hash {
                push_issue(
                    &mut errors,
                    "ENTRY_RECORD_HASH_MISMATCH",
                    format!("Entry #{i} record_hash failed cryptographic verification."),
                    Some(i),
                );
            }
        }

        let entry_epoch = entry.get("policy_epoch").and_then(Value::as_u64);
        let stage = entry
            .get("stage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if let Some(active_epoch) = policy_epoch {
            if entry_epoch == Some(active_epoch)
                && frozen_stages.contains(&stage)
                && matches!(status.as_str(), "ok" | "completed")
            {
                push_issue(
                    &mut errors,
                    "FROZEN_STAGE_EXECUTION_VIOLATION",
                    format!(
                        "Entry #{i} recorded status '{status}' on frozen stage '{stage}' at policy_epoch {active_epoch}."
                    ),
                    Some(i),
                );
            }
        }

        expected_prev = record_lower;
    }

    let expected_head = entry_record_hashes.last().cloned().unwrap_or(genesis_lower);
    let head_lower = bundle
        .get("head_record_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !is_hex_64(&head_lower) {
        push_issue(
            &mut errors,
            "INVALID_HEAD_RECORD_HASH",
            "head_record_hash must be a valid 64-char SHA-256 hex digest.",
            None,
        );
    } else if head_lower != expected_head {
        push_issue(
            &mut errors,
            "HEAD_RECORD_HASH_MISMATCH",
            format!("head_record_hash ({head_lower}) does not match chain tail ({expected_head})."),
            None,
        );
    }

    let expected_merkle = compute_sub_ledger_merkle_root(&entry_record_hashes);
    let actual_merkle = bundle
        .get("sub_ledger_merkle_root")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !is_hex_64(&actual_merkle) || actual_merkle != expected_merkle {
        push_issue(
            &mut errors,
            "SUB_LEDGER_MERKLE_MISMATCH",
            format!("sub_ledger_merkle_root mismatch (expected {expected_merkle})."),
            None,
        );
    }

    let actual_digest = bundle
        .get("bundle_digest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match compute_governance_bundle_digest(bundle) {
        Ok(expected_digest) => {
            if !is_hex_64(&actual_digest) || actual_digest != expected_digest {
                push_issue(
                    &mut errors,
                    "BUNDLE_DIGEST_MISMATCH",
                    format!("bundle_digest mismatch (expected {expected_digest})."),
                    None,
                );
            }
        }
        Err(err) => push_issue(&mut errors, "BUNDLE_DIGEST_ERROR", err, None),
    }

    GovernanceVerificationResult {
        valid: errors.is_empty(),
        bundle_id,
        node_id,
        policy_epoch,
        entry_count: entries.len(),
        head_record_hash: head_lower,
        sub_ledger_merkle_root: expected_merkle,
        bundle_digest: actual_digest,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn build_valid_bundle() -> Value {
        let genesis = "0".repeat(64);
        let policy_hash = "1".repeat(64);
        let payload_0 = "a".repeat(64);
        let payload_1 = "b".repeat(64);

        let mut e0 = json!({
            "index": 0,
            "timestamp_utc": "2026-12-10T07:00:00Z",
            "stage": "preflight",
            "node": "nazhir-node-1",
            "schemes": ["wakaf-air"],
            "status": "ok",
            "payload_hash": payload_0,
            "prev_hash": genesis,
            "policy_epoch": 2,
            "grant_id": null,
            "decision": "allow"
        });
        let r0 = compute_governance_entry_record_hash(&e0, false).unwrap();
        e0.as_object_mut()
            .unwrap()
            .insert("record_hash".to_string(), json!(r0));

        let mut e1 = json!({
            "index": 1,
            "timestamp_utc": "2026-12-10T07:01:00Z",
            "stage": "disbursement",
            "node": "nazhir-node-1",
            "schemes": ["wakaf-air"],
            "status": "blocked",
            "payload_hash": payload_1,
            "prev_hash": r0,
            "policy_epoch": 2,
            "grant_id": "grant-001",
            "decision": "deny"
        });
        let r1 = compute_governance_entry_record_hash(&e1, false).unwrap();
        e1.as_object_mut()
            .unwrap()
            .insert("record_hash".to_string(), json!(r1));

        let merkle = compute_sub_ledger_merkle_root(&[r0, r1.clone()]);
        let mut bundle = json!({
            "contract": GOVERNANCE_ANCHOR_CONTRACT,
            "bundle_id": "bundle-test-01",
            "node_id": "nazhir-node-1",
            "exported_at_utc": "2026-12-10T07:02:00Z",
            "genesis_hash": genesis,
            "entry_count": 2,
            "head_record_hash": r1,
            "sub_ledger_merkle_root": merkle,
            "policy_snapshot": {
                "policy_epoch": 2,
                "updated_at_utc": "2026-12-10T06:55:00Z",
                "frozen_stages": ["disbursement"],
                "max_nazhir_share_ratio": 0.10,
                "require_full_mdr_subsidy": true,
                "block_odoo_mutations": true,
                "policy_hash": policy_hash,
            },
            "entries": [e0, e1],
        });
        let digest = compute_governance_bundle_digest(&bundle).unwrap();
        bundle
            .as_object_mut()
            .unwrap()
            .insert("bundle_digest".to_string(), json!(digest));
        bundle
    }

    #[test]
    fn matches_exact_cross_language_merkle_vectors() {
        let items = |n: usize| -> Vec<String> { (0..n).map(|i| format!("rec-{i}")).collect() };

        assert_eq!(
            compute_sub_ledger_merkle_root(&items(0)),
            "2e1cfa82b035c26cbbbdae632cea070514eb8b773f616aaeaf668e2f0be8f10d"
        );
        assert_eq!(
            compute_sub_ledger_merkle_root(&items(1)),
            "0297e5cfd9bd9c73a9935e749ae749d131ad3c5e0163bd562d3dc5d083b12fbc"
        );
        assert_eq!(
            compute_sub_ledger_merkle_root(&items(2)),
            "32b096fec2755d219e635723e83fa9a289e822236559004eeaa6754dc02b5825"
        );
        assert_eq!(
            compute_sub_ledger_merkle_root(&items(3)),
            "e81e0b7d6a89f32e8b27c0353a05991aefd0b9a9422d259920aebde38790b29a"
        );
        assert_eq!(
            compute_sub_ledger_merkle_root(&items(5)),
            "37bca5d6654f9fe1c73f1ce4b00743ed39dc6d9268c2503b10813b9423467a96"
        );
    }

    #[test]
    fn verifies_valid_bundle_and_rejects_tampering_or_policy_violations() {
        let valid = build_valid_bundle();
        let report = verify_governance_anchor_bundle(&valid);
        assert!(report.valid, "unexpected issues: {:?}", report.errors);
        assert_eq!(report.policy_epoch, Some(2));
        assert_eq!(report.entry_count, 2);

        // Tamper Nazhir share ratio (> 0.10)
        let mut bad_nazhir = valid.clone();
        bad_nazhir["policy_snapshot"]["max_nazhir_share_ratio"] = json!(0.15);
        let r_nazhir = verify_governance_anchor_bundle(&bad_nazhir);
        assert!(!r_nazhir.valid);
        assert!(r_nazhir
            .errors
            .iter()
            .any(|e| e.code == "NAZHIR_SHARE_RATIO_EXCEEDED"));

        // Require full MDR subsidy false
        let mut bad_mdr = valid.clone();
        bad_mdr["policy_snapshot"]["require_full_mdr_subsidy"] = json!(false);
        let r_mdr = verify_governance_anchor_bundle(&bad_mdr);
        assert!(!r_mdr.valid);
        assert!(r_mdr
            .errors
            .iter()
            .any(|e| e.code == "MDR_SUBSIDY_NOT_REQUIRED"));

        // Tamper Merkle root
        let mut bad_merkle = valid.clone();
        bad_merkle["sub_ledger_merkle_root"] = json!("f".repeat(64));
        let r_merkle = verify_governance_anchor_bundle(&bad_merkle);
        assert!(!r_merkle.valid);
        assert!(r_merkle
            .errors
            .iter()
            .any(|e| e.code == "SUB_LEDGER_MERKLE_MISMATCH"));

        // Tamper bundle digest
        let mut bad_digest = valid.clone();
        bad_digest["bundle_digest"] = json!("e".repeat(64));
        let r_digest = verify_governance_anchor_bundle(&bad_digest);
        assert!(!r_digest.valid);
        assert!(r_digest
            .errors
            .iter()
            .any(|e| e.code == "BUNDLE_DIGEST_MISMATCH"));

        // Frozen stage execution on same epoch with status "completed"
        let mut bad_frozen = valid.clone();
        bad_frozen["entries"][1]["status"] = json!("completed");
        let r1_new =
            compute_governance_entry_record_hash(&bad_frozen["entries"][1], false).unwrap();
        bad_frozen["entries"][1]["record_hash"] = json!(r1_new);
        let r0 = bad_frozen["entries"][0]["record_hash"]
            .as_str()
            .unwrap()
            .to_string();
        bad_frozen["head_record_hash"] = json!(r1_new);
        bad_frozen["sub_ledger_merkle_root"] = json!(compute_sub_ledger_merkle_root(&[r0, r1_new]));
        bad_frozen["bundle_digest"] = json!(compute_governance_bundle_digest(&bad_frozen).unwrap());
        let r_frozen = verify_governance_anchor_bundle(&bad_frozen);
        assert!(!r_frozen.valid);
        assert!(r_frozen
            .errors
            .iter()
            .any(|e| e.code == "FROZEN_STAGE_EXECUTION_VIOLATION"));
    }
}
