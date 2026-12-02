use crate::manifest::PluginError;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub name: String,
    pub repo: String,
    pub commit: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub docs_url: Option<String>,
}

impl CatalogEntry {
    /// Return `docs_url` only when it is a valid `https://` URL with a non-empty authority host.
    pub fn sanitized_docs_url(&self) -> Option<&str> {
        let raw = self.docs_url.as_deref()?.trim();
        if raw.starts_with("https:///") {
            return None;
        }
        let parsed = url::Url::parse(raw).ok()?;
        if parsed.scheme() == "https"
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.host_str().is_some_and(|h| !h.is_empty())
        {
            Some(raw)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemovedCatalog {
    #[serde(default)]
    pub repos: Vec<String>,
}

/// Normalize git/HTTPS/SSH URLs into canonical `host/owner/repo` lowercase form
/// (`plugins/AGENTS.md` `removed.yaml` kill-list rule).
pub fn canonical_repo_slug(url: &str) -> String {
    let mut s = url.trim().to_ascii_lowercase();
    let mut had_scheme = false;
    if let Some(rest) = s.strip_prefix("git@") {
        s = rest.replacen(':', "/", 1);
    } else if let Some(rest) = s
        .strip_prefix("ssh://")
        .or_else(|| s.strip_prefix("https://"))
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("git://"))
    {
        s = rest.to_string();
        had_scheme = true;
    }
    if had_scheme {
        // Strip optional `userinfo@` (tokens, `git@`, `user:pass@`) from the authority only.
        let authority_end = s.find('/').unwrap_or(s.len());
        if let Some(at) = s[..authority_end].rfind('@') {
            s = s[at + 1..].to_string();
        }
        // `ssh://git@host:22/owner/repo` or scp-like `host:owner/repo` after scheme removal.
        let authority_end = s.find('/').unwrap_or(s.len());
        if let Some(colon) = s[..authority_end].find(':') {
            let port_or_path = &s[colon + 1..authority_end];
            if port_or_path.chars().all(|c| c.is_ascii_digit()) {
                s = format!("{}{}", &s[..colon], &s[authority_end..]);
            } else {
                s = s.replacen(':', "/", 1);
            }
        }
    }
    if let Some(rest) = s.strip_prefix("www.") {
        s = rest.to_string();
    }
    s.trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/')
        .to_string()
}

/// Enforce Hermes's mandatory 40-hex SHA commit pin and `removed.yaml` kill list.
pub fn validate_catalog_entry(
    entry: &CatalogEntry,
    removed: &RemovedCatalog,
    allow_removed: bool,
) -> Result<(), PluginError> {
    let sha = entry.commit.trim();
    if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(PluginError::Invalid(format!(
            "catalog entry '{}' must pin a full 40-hex commit SHA, got '{}'",
            entry.name, entry.commit
        )));
    }
    let slug = canonical_repo_slug(&entry.repo);
    let blocked: HashSet<String> = removed
        .repos
        .iter()
        .map(|r| canonical_repo_slug(r))
        .collect();
    if blocked.contains(&slug) && !allow_removed {
        return Err(PluginError::RemovedFromCatalog(slug));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_slug_strips_userinfo_port_and_trailing_git_slash() {
        let want = "github.com/org/repo";
        for url in [
            "https://github.com/org/repo",
            "https://github.com/org/repo.git",
            "https://github.com/org/repo.git/",
            "https://tok@github.com/org/repo.git/",
            "https://user:pass@github.com/org/repo",
            "HTTP://www.GitHub.com/Org/Repo/",
            "ssh://git@github.com/org/repo.git",
            "ssh://git@github.com:22/org/repo.git",
            "git@github.com:org/repo.git",
            "git://github.com/org/repo",
        ] {
            assert_eq!(canonical_repo_slug(url), want, "for {url}");
        }
        // `@` in the path is not userinfo.
        assert_eq!(
            canonical_repo_slug("https://gitlab.com/org/@scoped/repo"),
            "gitlab.com/org/@scoped/repo"
        );
    }

    #[test]
    fn removed_list_matches_tokenized_url() {
        let removed = RemovedCatalog {
            repos: vec!["github.com/org/repo".into()],
        };
        let entry = CatalogEntry {
            name: "x".into(),
            repo: "https://tok@github.com/org/repo.git/".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            description: String::new(),
            docs_url: None,
        };
        assert!(matches!(
            validate_catalog_entry(&entry, &removed, false),
            Err(PluginError::RemovedFromCatalog(_))
        ));
    }
}
