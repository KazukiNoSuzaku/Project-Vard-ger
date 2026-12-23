//! `vardoger connect claude-code`: register `vardoger mcp` as an MCP server.
//!
//! Only the one server entry is ever added. Other servers, settings, and environment
//! variables are left untouched, and an existing entry of the same name that points
//! somewhere else is never replaced without `--force`.
//!
//! - `--scope project` merges into `./.mcp.json` directly.
//! - `--scope user|local` goes through `claude mcp add-json`, because Claude Code owns
//!   `~/.claude.json` and may be writing it concurrently.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{CliResult, output};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Only you, only this project (Claude Code's default).
    Local,
    /// You, in every project.
    User,
    /// Everyone who clones this project (writes ./.mcp.json).
    Project,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

#[derive(Debug, Clone, clap::Args)]
pub struct ClaudeCodeArgs {
    #[arg(long, value_enum, default_value_t = Scope::User)]
    pub scope: Scope,
    /// Server name in Claude Code.
    #[arg(long, default_value = "vardoger")]
    pub name: String,
    /// Replace an existing entry of the same name that points elsewhere.
    #[arg(long)]
    pub force: bool,
    /// Show what would change without changing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Emit machine-readable JSON.
    #[arg(long)]
    pub json: bool,
    /// The `claude` executable to use.
    #[arg(long, default_value = "claude", hide = true)]
    pub claude_bin: PathBuf,
    /// The project directory for `--scope project` (defaults to the current one).
    #[arg(long, hide = true)]
    pub project_dir: Option<PathBuf>,
}

/// What registering did, or would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Added,
    Replaced,
    AlreadyRegistered,
}

/// The server entry: just the command. No `env`, so nothing of the user's is shadowed.
pub fn server_entry(exe: &Path) -> Value {
    json!({ "type": "stdio", "command": exe.to_string_lossy(), "args": ["mcp"] })
}

/// Add `entry` as `mcpServers.<name>` in a `.mcp.json`-shaped document, preserving
/// every other key.
///
/// # Errors
/// If the document is not an object, `mcpServers` is not an object, or a different
/// entry of that name exists and `force` is false.
pub fn merge_server(
    doc: &mut Value,
    name: &str,
    entry: &Value,
    force: bool,
) -> Result<Outcome, String> {
    let root = doc
        .as_object_mut()
        .ok_or("the config file is not a JSON object")?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("`mcpServers` is not a JSON object")?;
    match servers.get(name) {
        Some(existing) if existing == entry => Ok(Outcome::AlreadyRegistered),
        Some(existing) if !force => Err(format!(
            "an MCP server named `{name}` already exists ({existing}); pass --force to replace it or --name to pick another name"
        )),
        Some(_) => {
            servers.insert(name.to_owned(), entry.clone());
            Ok(Outcome::Replaced)
        }
        None => {
            servers.insert(name.to_owned(), entry.clone());
            Ok(Outcome::Added)
        }
    }
}

#[derive(Debug, Serialize)]
struct Report {
    scope: Scope,
    name: String,
    command: String,
    outcome: Outcome,
    dry_run: bool,
    /// Where it was written (project scope) or the commands run (other scopes).
    target: String,
}

fn write_atomically(path: &Path, text: &str) -> CliResult {
    let tmp = path.with_extension("json.vardoger-tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn connect_project(args: &ClaudeCodeArgs, entry: &Value) -> CliResult<(Outcome, String)> {
    let dir = match &args.project_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let path = dir.join(".mcp.json");
    let mut doc = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("{} is not valid JSON ({e}); fix it first", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.into()),
    };
    let outcome = merge_server(&mut doc, &args.name, entry, args.force)?;
    if outcome != Outcome::AlreadyRegistered && !args.dry_run {
        write_atomically(&path, &(serde_json::to_string_pretty(&doc)? + "\n"))?;
    }
    Ok((outcome, path.display().to_string()))
}

fn claude(args: &ClaudeCodeArgs, cli_args: &[&str]) -> CliResult<std::process::Output> {
    Command::new(&args.claude_bin).args(cli_args).output().map_err(|e| {
        format!(
            "could not run `{}` ({e}). Install Claude Code, or use --scope project to write .mcp.json",
            args.claude_bin.display()
        )
        .into()
    })
}

fn connect_with_cli(
    args: &ClaudeCodeArgs,
    exe: &str,
    entry: &Value,
) -> CliResult<(Outcome, String)> {
    let scope = args.scope.as_str();
    let existing = claude(args, &["mcp", "get", &args.name])?;
    let exists = existing.status.success();
    let ours = exists && String::from_utf8_lossy(&existing.stdout).contains(exe);
    let outcome = match (exists, ours) {
        (true, true) => Outcome::AlreadyRegistered,
        (true, false) if !args.force => {
            return Err(format!(
                "Claude Code already has an MCP server named `{}` that runs something else; pass --force to replace it or --name to pick another name",
                args.name
            )
            .into());
        }
        (true, false) => Outcome::Replaced,
        (false, _) => Outcome::Added,
    };
    let entry_text = entry.to_string();
    let mut steps = Vec::new();
    if outcome == Outcome::Replaced {
        steps.push(vec!["mcp", "remove", args.name.as_str(), "-s", scope]);
    }
    if outcome != Outcome::AlreadyRegistered {
        steps.push(vec![
            "mcp",
            "add-json",
            args.name.as_str(),
            entry_text.as_str(),
            "-s",
            scope,
        ]);
    }
    let shown: Vec<String> = steps
        .iter()
        .map(|s| format!("{} {}", args.claude_bin.display(), s.join(" ")))
        .collect();
    if !args.dry_run {
        for step in &steps {
            let out = claude(args, step)?;
            if !out.status.success() {
                return Err(format!(
                    "`claude {}` failed: {}",
                    step.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                )
                .into());
            }
        }
    }
    Ok((outcome, shown.join("; ")))
}

pub fn claude_code(args: &ClaudeCodeArgs) -> CliResult {
    let exe = std::env::current_exe()?.canonicalize()?;
    let entry = server_entry(&exe);
    let command = exe.to_string_lossy().into_owned();
    let (outcome, target) = match args.scope {
        Scope::Project => connect_project(args, &entry)?,
        Scope::User | Scope::Local => connect_with_cli(args, &command, &entry)?,
    };
    let report = Report {
        scope: args.scope,
        name: args.name.clone(),
        command,
        outcome,
        dry_run: args.dry_run,
        target,
    };
    if args.json {
        return output::json(&report);
    }
    let verb = match (report.outcome, report.dry_run) {
        (Outcome::AlreadyRegistered, _) => "already registered",
        (Outcome::Added, false) => "registered",
        (Outcome::Replaced, false) => "replaced",
        (Outcome::Added, true) => "would register",
        (Outcome::Replaced, true) => "would replace",
    };
    output::line(&format!(
        "{verb}: MCP server `{}` ({} scope) -> {} mcp",
        report.name,
        report.scope.as_str(),
        report.command
    ));
    output::line(&format!("  via: {}", report.target));
    if !report.dry_run && report.outcome != Outcome::AlreadyRegistered {
        output::line("  Restart Claude Code (or run /mcp) to load it.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Value {
        server_entry(Path::new("/opt/vardoger"))
    }

    #[test]
    fn adds_to_an_empty_document() {
        let mut doc = json!({});
        assert_eq!(
            merge_server(&mut doc, "vardoger", &entry(), false),
            Ok(Outcome::Added)
        );
        assert_eq!(doc["mcpServers"]["vardoger"], entry());
    }

    #[test]
    fn keeps_other_servers_settings_and_env() {
        let mut doc = json!({
            "mcpServers": {
                "github": { "command": "gh-mcp", "env": { "GITHUB_TOKEN": "secret" } }
            },
            "someSetting": true
        });
        let before = doc.clone();
        merge_server(&mut doc, "vardoger", &entry(), false).unwrap();
        assert_eq!(doc["mcpServers"]["github"], before["mcpServers"]["github"]);
        assert_eq!(doc["someSetting"], json!(true));
        assert_eq!(doc["mcpServers"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn entry_has_no_env_to_shadow_the_users() {
        assert!(entry().get("env").is_none());
    }

    #[test]
    fn same_entry_is_a_no_op() {
        let mut doc = json!({ "mcpServers": { "vardoger": entry() } });
        let before = doc.clone();
        assert_eq!(
            merge_server(&mut doc, "vardoger", &entry(), false),
            Ok(Outcome::AlreadyRegistered)
        );
        assert_eq!(doc, before);
    }

    #[test]
    fn different_entry_needs_force() {
        let other = json!({ "command": "something-else" });
        let mut doc = json!({ "mcpServers": { "vardoger": other } });
        let before = doc.clone();
        assert!(merge_server(&mut doc, "vardoger", &entry(), false).is_err());
        assert_eq!(doc, before, "a refused merge must not change anything");
        assert_eq!(
            merge_server(&mut doc, "vardoger", &entry(), true),
            Ok(Outcome::Replaced)
        );
        assert_eq!(doc["mcpServers"]["vardoger"], entry());
    }

    #[test]
    fn rejects_malformed_documents() {
        assert!(merge_server(&mut json!([]), "vardoger", &entry(), false).is_err());
        assert!(
            merge_server(&mut json!({ "mcpServers": 3 }), "vardoger", &entry(), false).is_err()
        );
    }
}
