const PREVIEW_MAX_CHARS: usize = 60;
const SKILL_EXCERPT_JOINT: &str = "\n...\n";

/// Matches Hermes `hermes_state_common._shape_preview`.
pub fn shape_preview(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Split on the skill excerpt joint BEFORE flattening newlines, otherwise the joint
    // (`\n...\n`) can never match once `\n` has been replaced with spaces.
    let head = match trimmed.split_once(SKILL_EXCERPT_JOINT) {
        Some((head, _)) => head.trim_end(),
        None => trimmed,
    };
    let base = head.replace(['\n', '\r'], " ");
    let char_count = base.chars().count();
    if char_count > PREVIEW_MAX_CHARS {
        let prefix: String = base.chars().take(PREVIEW_MAX_CHARS).collect();
        format!("{prefix}...")
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_excerpt_joint_is_split_before_newline_flattening() {
        let raw = "/skill git-sync rebase\n...\nhidden skill body that must not show";
        assert_eq!(shape_preview(raw), "/skill git-sync rebase");
    }

    #[test]
    fn plain_multiline_still_flattens() {
        assert_eq!(
            shape_preview("   First line\nSecond line   "),
            "First line Second line"
        );
        assert_eq!(shape_preview("a\r\nb"), "a  b");
        assert_eq!(shape_preview("   "), "");
        let long = "A".repeat(80);
        assert_eq!(shape_preview(&long), format!("{}...", "A".repeat(60)));
    }
}
