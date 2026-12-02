use crate::frontmatter::{
    extract_metadata, extract_skill_description, parse_frontmatter, validate_skill_description,
    SkillMetadata,
};
use crate::threat::{first_threat_message, ThreatScope};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
];

const SUPPORT_DIRS: &[&str] = &["references", "templates", "assets", "scripts"];

#[derive(Debug, Error)]
pub enum SkillError {
    #[error("skill not found: {0}")]
    NotFound(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("skill '{0}' is pinned and cannot be deleted")]
    PinnedProtected(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDocument {
    pub name: String,
    pub path: PathBuf,
    pub category: Option<String>,
    pub prompt_description: String,
    pub metadata: SkillMetadata,
    pub body: String,
    pub raw: String,
}

#[derive(Clone)]
pub struct SkillStore {
    skills_dir: PathBuf,
    disabled_skills: HashSet<String>,
}

impl SkillStore {
    pub fn new(skills_dir: PathBuf, disabled: &[String]) -> Self {
        Self {
            skills_dir,
            disabled_skills: disabled.iter().cloned().collect(),
        }
    }

    pub fn skills_dir(&self) -> &Path {
        &self.skills_dir
    }

    pub fn list_skills(&self) -> Vec<SkillDocument> {
        let mut files = Vec::new();
        collect_skill_files(&self.skills_dir, &mut files);
        files.sort();

        let mut docs = Vec::new();
        for path in files {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let (fm, body) = parse_frontmatter(&raw);
            let meta = extract_metadata(&fm);
            let name = meta.name.clone().unwrap_or_else(|| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("unnamed")
                    .to_string()
            });
            if self.disabled_skills.contains(&name) {
                continue;
            }
            let prompt_description = extract_skill_description(&fm);
            docs.push(SkillDocument {
                name,
                path,
                category: meta.category.clone(),
                prompt_description,
                metadata: meta,
                body,
                raw,
            });
        }
        docs
    }

    pub fn view_skill(&self, name: &str) -> Result<SkillDocument, SkillError> {
        if self.disabled_skills.contains(name) {
            return Err(SkillError::NotFound(name.to_string()));
        }
        self.list_skills()
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| SkillError::NotFound(name.to_string()))
    }

    pub fn create_skill(
        &self,
        name: &str,
        description: &str,
        body: &str,
        category: Option<&str>,
    ) -> Result<PathBuf, SkillError> {
        validate_skill_name(name)?;
        validate_skill_description(description).map_err(SkillError::Validation)?;
        let content = format!(
            "---\nname: {}\ndescription: {}\ncreated_by: agent\n{}---\n\n{body}\n",
            yaml_quote(name),
            yaml_quote(description.trim()),
            category
                .map(|c| format!("category: {}\n", yaml_quote(c)))
                .unwrap_or_default()
        );
        if let Some(threat_msg) = first_threat_message(&content, ThreatScope::Strict) {
            return Err(SkillError::Validation(threat_msg));
        }

        let dir = self.skills_dir.join(name);
        fs::create_dir_all(&dir)?;
        let skill_md = dir.join("SKILL.md");
        fs::write(&skill_md, content)?;
        Ok(skill_md)
    }

    pub fn patch_skill(
        &self,
        name: &str,
        old_text: &str,
        new_text: &str,
    ) -> Result<PathBuf, SkillError> {
        let doc = self.view_skill(name)?;
        if !doc.raw.contains(old_text) {
            return Err(SkillError::Validation(format!(
                "old_text not found in skill '{name}'"
            )));
        }
        let updated = doc.raw.replacen(old_text, new_text, 1);
        let (fm, _) = parse_frontmatter(&updated);
        let new_desc = fm
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if doc.metadata.description.as_deref() != Some(new_desc) {
            validate_skill_description(new_desc).map_err(SkillError::Validation)?;
        }
        if let Some(threat_msg) = first_threat_message(&updated, ThreatScope::Strict) {
            return Err(SkillError::Validation(threat_msg));
        }
        fs::write(&doc.path, updated)?;
        Ok(doc.path)
    }

    pub fn delete_skill(&self, name: &str, pinned: bool) -> Result<(), SkillError> {
        if pinned {
            return Err(SkillError::PinnedProtected(name.to_string()));
        }
        let doc = self.view_skill(name)?;
        if let Some(parent) = doc.path.parent() {
            fs::remove_dir_all(parent)?;
        }
        Ok(())
    }
}

fn validate_skill_name(name: &str) -> Result<(), SkillError> {
    let invalid = name.trim().is_empty()
        || name != name.trim()
        || name == "."
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains(['/', '\\', '\n', '\r', '\0'])
        || name.contains("..");
    if invalid {
        return Err(SkillError::Validation(format!(
            "invalid skill name: {name:?}"
        )));
    }
    Ok(())
}

/// Render a YAML scalar safely (double-quoted with escapes) so user-provided names,
/// descriptions, and categories can never inject extra frontmatter keys or break parsing.
fn yaml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn collect_skill_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let skill_md = dir.join("SKILL.md");
    let has_skill_md = skill_md.is_file();
    if has_skill_md {
        out.push(skill_md);
    }
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if EXCLUDED_DIRS.contains(&name) {
            continue;
        }
        if has_skill_md && SUPPORT_DIRS.contains(&name) {
            continue;
        }
        collect_skill_files(&path, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rejects_dot_and_control_names() {
        for bad in [
            ".",
            "..",
            ".hidden",
            "trailing.",
            "a/b",
            "a\\b",
            "a\nb",
            "a\rb",
            "",
            "  ",
            " pad",
            "a..b",
        ] {
            assert!(
                validate_skill_name(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
        for ok in ["git-sync", "my_skill", "v1.2-tool"] {
            assert!(validate_skill_name(ok).is_ok(), "{ok:?} must be accepted");
        }
    }

    #[test]
    fn create_skill_quotes_yaml_scalars() {
        let tmp = TempDir::new().unwrap();
        let store = SkillStore::new(tmp.path().to_path_buf(), &[]);
        let path = store
            .create_skill(
                "quoting",
                "Handles key: value \"quotes\" safely.",
                "Body text.",
                Some("ops\ninjected: true"),
            )
            .unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        let (fm, body) = parse_frontmatter(&raw);
        assert_eq!(fm.get("name").and_then(|v| v.as_str()), Some("quoting"));
        assert_eq!(
            fm.get("description").and_then(|v| v.as_str()),
            Some("Handles key: value \"quotes\" safely.")
        );
        assert_eq!(
            fm.get("category").and_then(|v| v.as_str()),
            Some("ops\ninjected: true")
        );
        assert!(!fm.contains_key("injected"));
        assert_eq!(body.trim(), "Body text.");

        let doc = store.view_skill("quoting").unwrap();
        assert_eq!(doc.metadata.created_by.as_deref(), Some("agent"));
    }
}
