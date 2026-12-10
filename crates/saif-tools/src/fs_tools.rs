use crate::fuzzy_match::fuzzy_find_and_replace;
use crate::patch_parser::{apply_v4a_operations, parse_v4a_patch};
use crate::registry::{ToolContext, ToolError};
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

fn resolve_path(raw: &str, cwd: &Path) -> Result<PathBuf, ToolError> {
    let p = Path::new(raw);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        crate::env::ensure_existing_cwd(cwd)?;
        Ok(cwd.join(p))
    }
}

/// Resolve the longest existing ancestor via `canonicalize` so symlinks into pseudo-filesystems
/// cannot conceal `/dev`, `/proc`, or `/sys` write targets.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let norm = saif_config::profile::normalize_lexical_path(path);
    if let Ok(c) = norm.canonicalize() {
        return c;
    }
    let mut suffix = Vec::new();
    let mut cur = norm.as_path();
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        if let Ok(mut base) = parent.canonicalize() {
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    norm
}

fn check_pseudo_fs_candidate(norm: &Path) -> bool {
    let s = norm.to_string_lossy();
    if s == "/dev/shm" || s.starts_with("/dev/shm/") {
        return false;
    }
    matches!(s.as_ref(), "/dev" | "/proc" | "/sys")
        || s.starts_with("/dev/")
        || s.starts_with("/proc/")
        || s.starts_with("/sys/")
}

/// True when `target` mutates `/dev`, `/proc`, or `/sys` (exempting `/dev/shm` scratch tmpfs),
/// matching Hermes `agent/file_safety.py::is_pseudo_filesystem_write_path`.
pub fn is_pseudo_filesystem_write_path(target: &Path) -> bool {
    let lexical = saif_config::profile::normalize_lexical_path(target);
    let resolved = canonicalize_best_effort(&lexical);
    check_pseudo_fs_candidate(&lexical) || check_pseudo_fs_candidate(&resolved)
}

/// Guard writes to pseudo-filesystems and protected agent instruction / secret files
/// (`tools/file_tools_write_guards.py`, `agent/file_safety.py`).
fn check_protected_write(target: &Path, ctx: &ToolContext) -> Result<(), ToolError> {
    if is_pseudo_filesystem_write_path(target) {
        return Err(ToolError::Execution(format!(
            "Write guard blocked device or kernel pseudo-filesystem path: {} (use terminal if intentional)",
            target.display()
        )));
    }
    let home = &ctx.profile.home_dir;
    let protected = [
        home.join(".env"),
        home.join("config.yaml"),
        home.join("SOUL.md"),
    ];
    let norm_target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    for p in protected {
        let norm_p = p.canonicalize().unwrap_or(p);
        if norm_target == norm_p && ctx.is_delegated_child {
            return Err(ToolError::Execution(format!(
                "Write guard blocked delegated child modification of protected instruction/secret file: {}",
                target.display()
            )));
        }
    }
    Ok(())
}

pub fn handle_read_file(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let path_str = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'path'".to_string()))?;
    let path = resolve_path(path_str, &ctx.cwd)?;
    let content = fs::read_to_string(&path)
        .map_err(|e| ToolError::Execution(format!("cannot read '{}': {e}", path.display())))?;

    let lines: Vec<&str> = content.lines().collect();
    let offset = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .map(|v| v.saturating_sub(1) as usize)
        .unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(lines.len());

    let end = (offset + limit).min(lines.len());
    let slice = if offset < lines.len() {
        lines[offset..end]
            .iter()
            .enumerate()
            .map(|(i, ln)| format!("{:>4}| {ln}", offset + i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    };

    Ok(json!({
        "success": true,
        "path": path.display().to_string(),
        "total_lines": lines.len(),
        "content": slice
    })
    .to_string())
}

pub fn handle_write_file(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let path_str = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'path'".to_string()))?;
    let content = args
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'content'".to_string()))?;
    let path = resolve_path(path_str, &ctx.cwd)?;
    check_protected_write(&path, ctx)?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ToolError::Execution(format!("mkdir failed: {e}")))?;
    }
    fs::write(&path, content).map_err(|e| ToolError::Execution(format!("write failed: {e}")))?;

    Ok(json!({
        "success": true,
        "path": path.display().to_string(),
        "bytes_written": content.len()
    })
    .to_string())
}

pub fn handle_patch(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("replace");
    if mode == "patch" || args.get("patch").and_then(|v| v.as_str()).is_some() {
        let patch_text = args
            .get("patch")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("missing 'patch'".to_string()))?;
        let ops = parse_v4a_patch(patch_text).map_err(ToolError::Execution)?;
        for op in &ops {
            check_protected_write(&resolve_path(&op.file_path, &ctx.cwd)?, ctx)?;
            if let Some(dest) = op.new_path.as_deref() {
                check_protected_write(&resolve_path(dest, &ctx.cwd)?, ctx)?;
            }
        }
        crate::env::ensure_existing_cwd(&ctx.cwd)?;
        let applied = apply_v4a_operations(&ops, &ctx.cwd).map_err(ToolError::Execution)?;
        return Ok(json!({
            "success": true,
            "mode": "patch",
            "applied": applied
        })
        .to_string());
    }

    let path_str = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'path'".to_string()))?;
    let old_string = args
        .get("old_string")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'old_string'".to_string()))?;
    let new_string = args
        .get("new_string")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'new_string'".to_string()))?;
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let path = resolve_path(path_str, &ctx.cwd)?;
    check_protected_write(&path, ctx)?;
    let content = fs::read_to_string(&path)
        .map_err(|e| ToolError::Execution(format!("cannot read '{}': {e}", path.display())))?;

    let res = fuzzy_find_and_replace(&content, old_string, new_string, replace_all);
    if let Some(err) = res.error {
        return Ok(json!({
            "success": false,
            "error": err
        })
        .to_string());
    }
    fs::write(&path, &res.content)
        .map_err(|e| ToolError::Execution(format!("cannot write '{}': {e}", path.display())))?;

    Ok(json!({
        "success": true,
        "path": path.display().to_string(),
        "matches": res.match_count,
        "strategy": res.strategy
    })
    .to_string())
}

pub fn handle_search_files(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'pattern'".to_string()))?;
    let target = args
        .get("target")
        .and_then(|v| v.as_str())
        .unwrap_or("content");
    let root = match args.get("path").and_then(|v| v.as_str()) {
        Some(s) => resolve_path(s, &ctx.cwd)?,
        None => {
            crate::env::ensure_existing_cwd(&ctx.cwd)?;
            ctx.cwd.clone()
        }
    };
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;

    let re = Regex::new(pattern)
        .map_err(|e| ToolError::InvalidArgs(format!("invalid regex '{pattern}': {e}")))?;

    let mut matches = Vec::new();
    for entry in WalkBuilder::new(&root).hidden(false).build().flatten() {
        if matches.len() >= limit {
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .display()
            .to_string();
        if target == "files" {
            if re.is_match(&rel) {
                matches.push(json!({ "path": rel }));
            }
        } else if let Ok(text) = fs::read_to_string(path) {
            for (idx, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    matches.push(json!({
                        "path": rel,
                        "line": idx + 1,
                        "text": line.chars().take(240).collect::<String>()
                    }));
                    if matches.len() >= limit {
                        break;
                    }
                }
            }
        }
    }

    Ok(json!({
        "success": true,
        "target": target,
        "count": matches.len(),
        "matches": matches
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_ctx;
    use saif_config::SaifConfig;
    use tempfile::TempDir;

    #[test]
    fn v4a_move_blocks_protected_destination_for_delegated_child() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx(tmp.path(), true, SaifConfig::default());
        fs::write(ctx.cwd.join("src.txt"), "payload").unwrap();
        let env_file = ctx.profile.home_dir.join(".env");
        fs::write(&env_file, "SECRET=1\n").unwrap();

        let patch = format!(
            "*** Begin Patch\n*** Move File: src.txt -> {}\n*** End Patch",
            env_file.display()
        );
        let err = handle_patch(&json!({ "mode": "patch", "patch": patch }), &ctx).unwrap_err();
        assert!(err.to_string().contains("Write guard blocked"), "{err}");
        assert_eq!(fs::read_to_string(&env_file).unwrap(), "SECRET=1\n");
        assert!(ctx.cwd.join("src.txt").exists());
    }

    #[test]
    fn v4a_move_blocks_protected_source_for_delegated_child() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx(tmp.path(), true, SaifConfig::default());
        let cfg_file = ctx.profile.home_dir.join("config.yaml");
        fs::write(&cfg_file, "model: x\n").unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Move File: {} -> moved.yaml\n*** End Patch",
            cfg_file.display()
        );
        assert!(handle_patch(&json!({ "mode": "patch", "patch": patch }), &ctx).is_err());
        assert!(cfg_file.exists());
    }

    #[test]
    fn v4a_move_between_ordinary_files_still_works() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx(tmp.path(), true, SaifConfig::default());
        fs::write(ctx.cwd.join("a.txt"), "hello").unwrap();
        let patch = "*** Begin Patch\n*** Move File: a.txt -> b.txt\n*** End Patch";
        handle_patch(&json!({ "mode": "patch", "patch": patch }), &ctx).unwrap();
        assert!(ctx.cwd.join("b.txt").exists());
        assert!(!ctx.cwd.join("a.txt").exists());
    }

    #[test]
    fn deleted_cwd_blocks_relative_paths_but_allows_absolute_reads() {
        let tmp = TempDir::new().unwrap();
        let abs_file = tmp.path().join("existing.txt");
        fs::write(&abs_file, "hello\n").unwrap();

        let mut ctx = test_ctx(tmp.path(), false, SaifConfig::default());
        let gone = tmp.path().join("gone-dir");
        fs::create_dir(&gone).unwrap();
        fs::remove_dir(&gone).unwrap();
        ctx.cwd = gone;

        let rel_err = handle_read_file(&json!({ "path": "rel.txt" }), &ctx).unwrap_err();
        assert!(
            rel_err.to_string().contains("no longer exists on disk"),
            "{rel_err}"
        );

        let abs_out =
            handle_read_file(&json!({ "path": abs_file.to_string_lossy() }), &ctx).unwrap();
        assert!(abs_out.contains("hello"), "{abs_out}");
    }

    #[test]
    fn pseudo_filesystem_guard_blocks_dev_proc_sys_but_allows_dev_shm() {
        assert!(is_pseudo_filesystem_write_path(Path::new("/dev/sda")));
        assert!(is_pseudo_filesystem_write_path(Path::new(
            "/dev/shm/../sda"
        )));
        assert!(is_pseudo_filesystem_write_path(Path::new(
            "/proc/sys/kernel/hostname"
        )));
        assert!(is_pseudo_filesystem_write_path(Path::new(
            "/sys/kernel/uevent_helper"
        )));
        assert!(!is_pseudo_filesystem_write_path(Path::new(
            "/dev/shm/ok.txt"
        )));

        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx(tmp.path(), false, SaifConfig::default());
        let err =
            handle_write_file(&json!({ "path": "/dev/null", "content": "hi" }), &ctx).unwrap_err();
        assert!(err.to_string().contains("pseudo-filesystem"), "{err}");

        // Atomic V4A validation (#156063): an Add before a refused Move/Delete must not write anything.
        let patch = "*** Begin Patch\n*** Add File: should_not_exist.txt\n+hi\n*** Move File: should_not_exist.txt -> /proc/1/mem\n*** End Patch";
        let perr = handle_patch(&json!({ "mode": "patch", "patch": patch }), &ctx).unwrap_err();
        assert!(perr.to_string().contains("pseudo-filesystem"), "{perr}");
        assert!(!ctx.cwd.join("should_not_exist.txt").exists());
    }
}
