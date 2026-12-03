//! `vitna-local init`: registers `vitna-local mcp --public-only` into installed
//! AI coding agents (Claude Code, Claude Desktop, Cursor, Windsurf, Gemini CLI,
//! Codex) with automatic `.bak` backups and `--dry-run` preview support.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
pub struct AgentTarget {
    pub id: &'static str,
    pub label: &'static str,
    pub config_path: PathBuf,
    pub is_toml: bool,
}

#[derive(Debug, Clone)]
pub struct InitAction {
    pub agent: &'static str,
    pub path: PathBuf,
    pub status: String,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn appdata_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|h| h.join("Library").join("Application Support"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".config")))
    }
}

pub fn discover_targets(only_agent: Option<&str>) -> Vec<AgentTarget> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let mut all = vec![
        AgentTarget {
            id: "claude-code",
            label: "Claude Code",
            config_path: home.join(".claude.json"),
            is_toml: false,
        },
        AgentTarget {
            id: "cursor",
            label: "Cursor",
            config_path: home.join(".cursor").join("mcp.json"),
            is_toml: false,
        },
        AgentTarget {
            id: "windsurf",
            label: "Windsurf",
            config_path: home.join(".codeium").join("windsurf").join("mcp_config.json"),
            is_toml: false,
        },
        AgentTarget {
            id: "gemini",
            label: "Gemini CLI",
            config_path: home.join(".gemini").join("settings.json"),
            is_toml: false,
        },
        AgentTarget {
            id: "codex",
            label: "Codex",
            config_path: home.join(".codex").join("config.toml"),
            is_toml: true,
        },
    ];
    if let Some(app) = appdata_dir() {
        all.push(AgentTarget {
            id: "claude-desktop",
            label: "Claude Desktop",
            config_path: app.join("Claude").join("claude_desktop_config.json"),
            is_toml: false,
        });
    }

    if let Some(filter) = only_agent {
        let f = filter.trim().to_ascii_lowercase();
        all.into_iter()
            .filter(|t| t.id == f || t.label.to_ascii_lowercase() == f)
            .collect()
    } else {
        all.into_iter()
            .filter(|t| {
                t.config_path.exists()
                    || t.config_path
                        .parent()
                        .map(|p| p.exists())
                        .unwrap_or(false)
            })
            .collect()
    }
}

pub fn merge_json_mcp(existing: &str, binary_path: &str, public_only: bool) -> Result<String, String> {
    let mut root: Value = if existing.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(existing).map_err(|e| format!("invalid JSON config: {e}"))?
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| "config root must be a JSON object".to_string())?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| "mcpServers must be a JSON object".to_string())?;

    let args: Vec<&str> = if public_only {
        vec!["mcp", "--public-only"]
    } else {
        vec!["mcp"]
    };
    servers_obj.insert(
        "vitna".into(),
        json!({
            "command": binary_path,
            "args": args,
        }),
    );
    serde_json::to_string_pretty(&root).map_err(|e| e.to_string())
}

pub fn merge_codex_toml(existing: &str, binary_path: &str, public_only: bool) -> String {
    if existing.contains("[mcp_servers.vitna]") {
        return existing.to_string();
    }
    let escaped = binary_path.replace('\\', "\\\\").replace('"', "\\\"");
    let args = if public_only {
        r#"["mcp", "--public-only"]"#
    } else {
        r#"["mcp"]"#
    };
    let block = format!(
        "\n[mcp_servers.vitna]\ncommand = \"{escaped}\"\nargs = {args}\n"
    );
    format!("{}{block}", existing.trim_end())
}

pub fn run_init(
    only_agent: Option<&str>,
    dry_run: bool,
    public_only: bool,
) -> Result<Vec<InitAction>, String> {
    let bin = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "vitna-local".to_string());
    let targets = discover_targets(only_agent);
    let mut actions = Vec::new();

    for target in targets {
        let res = apply_target(&target, &bin, dry_run, public_only);
        let status = match res {
            Ok(msg) => msg,
            Err(e) => format!("error: {e}"),
        };
        actions.push(InitAction {
            agent: target.label,
            path: target.config_path,
            status,
        });
    }
    Ok(actions)
}

fn apply_target(
    target: &AgentTarget,
    binary_path: &str,
    dry_run: bool,
    public_only: bool,
) -> Result<String, String> {
    let existing = if target.config_path.exists() {
        std::fs::read_to_string(&target.config_path)
            .map_err(|e| format!("failed reading {}: {e}", target.config_path.display()))?
    } else {
        String::new()
    };

    let updated = if target.is_toml {
        merge_codex_toml(&existing, binary_path, public_only)
    } else {
        merge_json_mcp(&existing, binary_path, public_only)?
    };

    if updated == existing {
        return Ok("already configured".into());
    }
    if dry_run {
        return Ok("would update (dry-run)".into());
    }

    if let Some(parent) = target.config_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
    }
    if target.config_path.exists() {
        let backup = backup_path(&target.config_path);
        std::fs::copy(&target.config_path, &backup)
            .map_err(|e| format!("failed backing up to {}: {e}", backup.display()))?;
    }
    std::fs::write(&target.config_path, format!("{updated}\n"))
        .map_err(|e| format!("failed writing {}: {e}", target.config_path.display()))?;
    Ok("configured (backup saved)".into())
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".vitna.bak");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_json_mcp_preserving_existing_servers() {
        let existing = r#"{"mcpServers":{"other":{"command":"foo","args":[]}},"theme":"dark"}"#;
        let out = merge_json_mcp(existing, "/usr/local/bin/vitna-local", true).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["mcpServers"]["other"]["command"], "foo");
        assert_eq!(v["mcpServers"]["vitna"]["command"], "/usr/local/bin/vitna-local");
        assert_eq!(v["mcpServers"]["vitna"]["args"], json!(["mcp", "--public-only"]));
    }

    #[test]
    fn merges_codex_toml_idempotently() {
        let first = merge_codex_toml("model = \"gpt-5\"\n", r"C:\bin\vitna-local.exe", true);
        assert!(first.contains("[mcp_servers.vitna]"));
        let second = merge_codex_toml(&first, r"C:\bin\vitna-local.exe", true);
        assert_eq!(first, second);
    }
}
