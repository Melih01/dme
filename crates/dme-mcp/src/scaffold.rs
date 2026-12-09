//! Game project scaffolding from the templates in `templates/game`.

use std::path::Path;

pub const DEFAULT_GIT: &str = "https://github.com/Melih01/dme";

macro_rules! templates {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../templates/game/", $path, ".tmpl")))),*]
    };
}

/// (output path, contents); both may contain `{{name}}`, `{{Name}}` and `{{git}}`.
const FILES: &[(&str, &str)] = templates![
    "Cargo.toml",
    "rust-toolchain.toml",
    "clippy.toml",
    ".gitignore",
    ".cargo/config.toml",
    "AGENTS.md",
    "CLAUDE.md",
    ".mcp.json",
    ".claude/settings.json",
    ".codex/config.toml",
    ".claude/skills/deploy/SKILL.md",
    "deploy/deploy.sh",
    "crates/game/Cargo.toml",
    "crates/game/src/lib.rs",
    "crates/server/Cargo.toml",
    "crates/server/src/bin/{{name}}-server.rs",
    "crates/server/src/bin/{{name}}-bot.rs",
    "crates/server/src/bin/{{name}}-loadtest.rs",
    "crates/server/src/bin/dme-api.rs",
    "crates/godot/Cargo.toml",
    "crates/godot/src/lib.rs",
    "godot/{{name}}.gdextension",
];

/// Extra copies: Codex reads skills from `.agents/skills`, Claude Code from `.claude/skills`.
const COPIES: &[(&str, &str)] = &[(".claude/skills/deploy/SKILL.md", ".agents/skills/deploy/SKILL.md")];

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !matches!(name, "test" | "core" | "std" | "alloc" | "proc_macro" | "self" | "super" | "crate")
}

fn camel(name: &str) -> String {
    name.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut c = part.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect()
}

pub fn create(dir: &Path, name: &str, git: &str) -> Result<String, String> {
    if !valid_name(name) {
        return Err(format!(
            "invalid name `{name}`: use lowercase letters, digits and underscores, starting with a letter (e.g. `{}`)",
            name.to_ascii_lowercase().replace(['-', ' '], "_")
        ));
    }
    if dir.exists() && dir.read_dir().map_err(|e| e.to_string())?.next().is_some() {
        return Err(format!("{} exists and is not empty", dir.display()));
    }
    let fill = |s: &str| s.replace("{{name}}", name).replace("{{Name}}", &camel(name)).replace("{{git}}", git);
    let mut written = Vec::new();
    for (path, contents) in FILES {
        let rel = fill(path);
        let target = dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&target, fill(contents)).map_err(|e| format!("{}: {e}", target.display()))?;
        #[cfg(unix)]
        if rel.ends_with(".sh") {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        written.push(rel);
    }
    for (from, to) in COPIES {
        let target = dir.join(to);
        std::fs::create_dir_all(target.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
        std::fs::copy(dir.join(from), &target).map_err(|e| format!("{}: {e}", target.display()))?;
        written.push(to.to_string());
    }
    let git_init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let dir = dir.display();
    Ok(format!(
        "Created {} files in {dir}{}:\n  {}\n\nNext steps:\n  cd {dir}\n  cargo test --release\n  \
cargo run --release --bin {name}-server -- --lobby --identity target/dev-srv --players 1\n  \
cargo run --release --bin {name}-bot -- --lobby 127.0.0.1:7777 --cert target/dev-srv.cert.der --id 1\n  \
deploy/deploy.sh --host root@<server-ip>      (or ask the agent: \"deploy to root@<server-ip>\")\n\
Game rules live in crates/game/src/lib.rs; read AGENTS.md for the determinism rules.",
        written.len(),
        if git_init { " (git repository initialized)" } else { "" },
        written.join("\n  ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated_and_converted() {
        assert!(valid_name("space_race") && valid_name("game2"));
        assert!(!valid_name("Space") && !valid_name("my-game") && !valid_name("2game") && !valid_name("core"));
        assert_eq!(camel("space_race"), "SpaceRace");
        assert_eq!(camel("game2"), "Game2");
    }

    #[test]
    fn templates_have_no_unknown_placeholders() {
        for (path, contents) in FILES {
            let filled = contents.replace("{{name}}", "x").replace("{{Name}}", "X").replace("{{git}}", "g");
            assert!(!filled.contains("{{"), "{path} has an unknown placeholder");
        }
    }
}
