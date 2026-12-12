use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::errors::{PhontrolError, Result};
use crate::state::atomic_write_text;

pub const BUNDLED_SKILL_MD: &str = include_str!("../SKILL.md");

fn is_phontrol_owned_skill(content: &str) -> bool {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return false;
    }
    let mut found_name = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            return found_name;
        }
        if let Some(rest) = trimmed.strip_prefix("name:")
            && rest.trim().trim_matches(|c| c == '"' || c == '\'') == "phontrol"
        {
            found_name = true;
        }
    }
    false
}

pub fn install_skill(target: &str, force: bool, home_override: Option<&Path>) -> Result<Value> {
    let home = home_override
        .map(Path::to_path_buf)
        .or_else(dirs::home_dir)
        .ok_or_else(|| {
            PhontrolError::new("home_not_found", "Could not determine home directory.")
        })?;

    let dirs_to_install: Vec<PathBuf> = match target {
        "agents" => vec![home.join(".agents").join("skills").join("phontrol")],
        "claude" => vec![home.join(".claude").join("skills").join("phontrol")],
        "both" => vec![
            home.join(".agents").join("skills").join("phontrol"),
            home.join(".claude").join("skills").join("phontrol"),
        ],
        other => {
            return Err(PhontrolError::validation(
                "invalid_target",
                format!("Invalid skill target {other:?}; expected agents, claude, or both."),
            ));
        }
    };

    // Preflight check ALL destinations before mutating any of them.
    let mut targets: Vec<PathBuf> = Vec::new();
    for dir in &dirs_to_install {
        let dest = dir.join("SKILL.md");
        if dest.exists() {
            let existing = fs::read_to_string(&dest).unwrap_or_default();
            if !force && !is_phontrol_owned_skill(&existing) {
                return Err(PhontrolError::validation(
                    "skill_conflict",
                    format!(
                        "Refusing to overwrite non-phontrol file at {}. Pass --force to replace it.",
                        dest.display()
                    ),
                ));
            }
        }
        targets.push(dest);
    }

    let mut installed = Vec::new();
    for dest in targets {
        // Resolve symlinked directory cleanly without breaking user symlinks (e.g. ~/.claude/skills/phontrol -> ~/.agents/skills/phontrol).
        atomic_write_text(&dest, BUNDLED_SKILL_MD)?;
        installed.push(dest.to_string_lossy().to_string());
    }

    Ok(json!({
        "target": target,
        "installed": installed,
    }))
}
