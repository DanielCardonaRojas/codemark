//! `codemark agent`: live agent sessions that answer comment replies.
//!
//! The bus is the repo database (see `codemark_core::engine::agent`). Claude
//! Code sessions are found through their cross-session inbox and need no
//! setup (`sessions`, `send`, `dispatch`). Agents with an extension (pi,
//! opencode) listen on a socket of their own and `register --address` it,
//! so replies are pushed to them the same way; `setup` installs the
//! extension. Agents without one pull: `inbox` hands replies over once, and
//! `mcp <kind>` serves the codemark tools to any MCP client.

use serde::Serialize;

use crate::cli::output::{OutputMode, write_json_success};
use crate::cli::*;
use codemark_agents::{claude_inbox, runtime, server};
use codemark_core::engine::agent::AgentSession;
use codemark_core::error::{Error, Result};
use codemark_core::storage::Workspace;
use codemark_core::storage::agent_repo::MentionTarget;

use super::open_db;

pub async fn handle_agent(cli: &Cli, mode: &OutputMode, args: &AgentArgs) -> Result<()> {
    match &args.command {
        AgentCommand::Sessions(a) => sessions(cli, mode, a),
        AgentCommand::Send(a) => send(cli, mode, a),
        AgentCommand::Dispatch(_) => dispatch(cli, mode),
        AgentCommand::Register(a) => register(cli, a),
        AgentCommand::Inbox(a) => inbox(cli, a),
        AgentCommand::Mcp(a) => mcp(cli, a),
        AgentCommand::Setup(a) => setup(cli, a),
    }
}

#[derive(Serialize)]
struct SessionView<'a> {
    #[serde(flatten)]
    session: &'a AgentSession,
    live: bool,
    /// For a Claude Code session with an inbox: `idle` or `busy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    claude_status: Option<String>,
}

/// The repo's running Claude Code sessions, mirrored into `agent_sessions`
/// (see [`claude_inbox::sync`]), each with its row.
fn synced_claude_sessions(
    db: &codemark_core::storage::db::Database,
) -> Result<Vec<(claude_inbox::ClaudeSession, AgentSession)>> {
    let root = Workspace::project_root(db);
    let found = claude_inbox::sessions_for_repo(claude_inbox::list_sessions(), &root);
    let rows = claude_inbox::sync(db, &found)?;
    Ok(found.into_iter().zip(rows).collect())
}

fn sessions(cli: &Cli, mode: &OutputMode, args: &AgentSessionsArgs) -> Result<()> {
    let db = open_db(cli)?;
    let claude = synced_claude_sessions(&db)?;
    let sessions = db.list_agent_sessions(args.all)?;
    let views: Vec<SessionView> = sessions
        .iter()
        .map(|s| SessionView {
            session: s,
            live: s.is_live(),
            claude_status: claude
                .iter()
                .find(|(_, row)| row.id == s.id)
                .and_then(|(c, _)| c.status.clone()),
        })
        .collect();
    match mode {
        OutputMode::Json => write_json_success(&views)?,
        _ => {
            for v in &views {
                let via = match (&v.session.address, &v.claude_status) {
                    (Some(_), Some(status)) => format!("inbox, {status}"),
                    (Some(_), None) => "inbox".into(),
                    (None, _) if v.session.push => "push".into(),
                    (None, _) => "pull".into(),
                };
                println!(
                    "{}  {:<12} {:<16} {:<8} {}",
                    v.session.id,
                    v.session.kind,
                    v.session.display_name(),
                    if v.live { "live" } else { "offline" },
                    via,
                );
            }
        }
    }
    Ok(())
}

/// Queue `comment` for the session `--to` names and dispatch it at once.
fn send(cli: &Cli, mode: &OutputMode, args: &AgentSendArgs) -> Result<()> {
    let db = open_db(cli)?;
    let claude = synced_claude_sessions(&db)?;
    let session = match claude_inbox::find_session(&claude, &args.to) {
        Ok((_, row)) => row.clone(),
        // Not a Claude Code session here: any agent session by label or id.
        Err(not_claude) => match db.resolve_mention(args.to.trim_start_matches('@'))? {
            MentionTarget::One(s) => s,
            MentionTarget::Ambiguous(all) => {
                let names: Vec<&str> = all.iter().map(|s| s.display_name()).collect();
                return Err(Error::Input(format!(
                    "{} matches {}; name one",
                    args.to,
                    names.join(", ")
                )));
            }
            MentionTarget::Unknown => match db.get_agent_session(&args.to)? {
                Some(s) => s,
                None => return Err(not_claude),
            },
        },
    };
    let comment = db
        .get_comment_by_prefix(&args.comment_id)?
        .ok_or_else(|| Error::Input(format!("no comment with id {}", args.comment_id)))?;
    let root = runtime::thread_root(&db, &comment.id)?;
    // Atomic: two concurrent sends can't both take an unowned thread.
    db.bind_agent_thread_if_unowned(&root.id, &session.id)?;
    let owner = db.agent_session_for_thread(&root.id)?;
    let delivery = codemark_core::engine::agent::Delivery::new(&comment.id, &root.id, &session.id);
    db.insert_delivery(&delivery)?;
    tracing::info!(target: "codemark::agent", delivery = %delivery.id, session = %session.display_name(), thread = %root.id, "comment sent to agent session");

    let sent = claude_inbox::dispatch(&db, &claude_inbox::ReplyVia::current(db.path()))?;
    let outcome = sent.iter().find(|d| d.delivery_id == delivery.id);
    let status = match (outcome, &session.address) {
        (Some(d), _) if d.error.is_some() => "failed",
        (Some(_), _) => "delivered",
        (None, Some(_)) => "queued",
        (None, None) if session.push => "queued",
        (None, None) => "waiting for its next turn",
    };
    match mode {
        OutputMode::Json => write_json_success(&serde_json::json!({
            "delivery_id": delivery.id,
            "session": session,
            "thread_id": root.id,
            "owner": owner.map(|o| o.id).unwrap_or_else(|| session.id.clone()),
            "status": status,
            "error": outcome.and_then(|d| d.error.clone()),
        }))?,
        _ => {
            println!("{status}: comment {} -> {}", &comment.id[..8], session.display_name());
            if let Some(e) = outcome.and_then(|d| d.error.as_deref()) {
                println!("  {e}");
            }
        }
    }
    Ok(())
}

fn dispatch(cli: &Cli, mode: &OutputMode) -> Result<()> {
    let db = open_db(cli)?;
    let root = Workspace::project_root(&db);
    let sent = claude_inbox::sync_and_dispatch(&db, &root)?;
    match mode {
        OutputMode::Json => write_json_success(&sent)?,
        _ => {
            for d in &sent {
                match &d.error {
                    None => println!("delivered {} -> {}", &d.delivery_id[..8], d.session),
                    Some(e) => println!("failed {} -> {}: {e}", &d.delivery_id[..8], d.session),
                }
            }
            if sent.is_empty() {
                println!("nothing queued for an agent inbox");
            }
        }
    }
    Ok(())
}

fn register(cli: &Cli, args: &AgentRegisterArgs) -> Result<()> {
    let db = open_db(cli)?;
    // Without an address the session fetches its replies itself (`inbox`).
    let push = args.address.is_some();
    let session = runtime::register_session(&db, &args.kind, args.label.clone(), None, push)?;
    if let Some(address) = &args.address {
        let address = claude_inbox::absolute(address);
        if !is_socket(&address) {
            let _ = db.end_agent_session(&session.id);
            return Err(Error::Input(format!("no socket at {}", address.display())));
        }
        let address = address.to_string_lossy();
        db.update_agent_session_address(
            &session.id,
            Some(&address),
            None,
            args.pid.map(i64::from),
        )?;
        db.end_other_sessions_at(&address, &session.id)?;
        tracing::debug!(target: "codemark::agent", session = %session.id, kind = %args.kind, %address, "agent endpoint registered");
        // End the agent's dead sessions first, so this one takes over their
        // threads and what was queued for them; then send it all.
        let root = Workspace::project_root(&db);
        claude_inbox::sync(
            &db,
            &claude_inbox::sessions_for_repo(claude_inbox::list_sessions(), &root),
        )?;
        db.take_over_ended_sessions(&session)?;
        claude_inbox::dispatch(&db, &claude_inbox::ReplyVia::current(db.path()))?;
    }
    println!("{}", session.id);
    Ok(())
}

/// Whether `path` is a Unix socket (a regular file there would keep the
/// session looking live while every send to it fails).
#[cfg(unix)]
fn is_socket(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_socket(_path: &std::path::Path) -> bool {
    false
}

fn inbox(cli: &Cli, args: &AgentInboxArgs) -> Result<()> {
    let db = open_db(cli)?;
    db.get_agent_session(&args.session)?
        .ok_or_else(|| Error::Input(format!("no agent session {}", args.session)))?;
    // Pulling counts as being alive.
    db.heartbeat_agent_session(&args.session)?;
    let events = runtime::claim_pending(&db, &args.session)?;
    write_json_success(&events)?;
    Ok(())
}

fn mcp(cli: &Cli, args: &AgentMcpArgs) -> Result<()> {
    let path = runtime::current_db_path(cli.db.first().map(|p| p.as_path()))?;
    let label = args.label.clone().unwrap_or_else(|| args.kind.clone());
    server::run_pull(&path, &args.kind, Some(label), std::env::current_exe().ok())
}

/// This binary's path, for agent configs; `codemark` when it can't be found.
fn exe_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "codemark".into())
}

/// The `mcpServers` entry that runs `codemark agent <args>`.
fn mcp_entry(args: &[&str]) -> serde_json::Value {
    serde_json::json!({"command": exe_path(), "args": args})
}

/// The Codex `config.toml` table that runs the pull server.
fn codex_entry() -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    format!(
        "[mcp_servers.codemark]\ncommand = {}\nargs = [\"agent\", \"mcp\", \"codex\"]\n",
        quote(&exe_path())
    )
}

/// Where a repo-scoped agent config goes: the worktree you're in (agents read
/// their config from the directory they start in, which may not hold the
/// shared database), else the database's project root.
fn config_root(cli: &Cli) -> Result<std::path::PathBuf> {
    let cwd = std::env::current_dir()?;
    Ok(match codemark_core::git::context::worktree_root(&cwd) {
        Some(root) => root,
        None => Workspace::project_root(&open_db(cli)?),
    })
}

/// Set `mcpServers.codemark` to `entry` in the JSON file at `path`, keeping
/// everything else in it.
/// Set `<servers_key>.codemark` to `entry` in the JSON config at `path`,
/// keeping everything else in the file.
fn write_mcp_json(
    path: &std::path::Path,
    servers_key: &str,
    entry: serde_json::Value,
) -> Result<()> {
    let mut cfg: serde_json::Value = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| Error::Input(format!("{} is not valid JSON: {e}", path.display())))?,
        Err(_) => serde_json::json!({}),
    };
    if !cfg.is_object() {
        return Err(Error::Input(format!("{} is not a JSON object", path.display())));
    }
    if !cfg[servers_key].is_object() {
        cfg[servers_key] = serde_json::json!({});
    }
    cfg[servers_key]["codemark"] = entry;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(&cfg).unwrap_or_default();
    std::fs::write(path, text + "\n")?;
    tracing::debug!(target: "codemark::agent", path = %path.display(), "wrote mcp server config");
    Ok(())
}

/// Whether Codex's config already defines `mcp_servers.codemark`, in any
/// spelling TOML allows (`[mcp_servers.codemark]`, a quoted key, a trailing
/// comment, an inline table). A file that isn't valid TOML is not touched:
/// appending to it could only make it worse.
fn codex_has_codemark_server(path: &std::path::Path, existing: &str) -> Result<bool> {
    let parsed: toml::Table = existing.parse().map_err(|e| {
        Error::Input(format!(
            "{} is not valid TOML, so codemark won't add to it: {e}",
            path.display()
        ))
    })?;
    Ok(parsed
        .get("mcp_servers")
        .and_then(|v| v.as_table())
        .is_some_and(|servers| servers.contains_key("codemark")))
}

/// Codex's config file: `$CODEX_HOME/config.toml`, else `~/.codex/config.toml`.
fn codex_config_path() -> Result<std::path::PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|h| !h.is_empty()) {
        return Ok(std::path::PathBuf::from(home).join("config.toml"));
    }
    codemark_core::config::home_dir()
        .map(|h| h.join(".codex").join("config.toml"))
        .ok_or_else(|| Error::Input("cannot find your home directory; set CODEX_HOME".into()))
}

/// `~/.config/<app>` (or `$XDG_CONFIG_HOME/<app>`), where opencode keeps
/// its user config on every platform.
fn user_config_dir(app: &str) -> Result<std::path::PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        return Ok(std::path::PathBuf::from(x).join(app));
    }
    codemark_core::config::home_dir()
        .map(|h| h.join(".config").join(app))
        .ok_or_else(|| Error::Input("cannot find your home directory".into()))
}

/// Write an embedded extension file, replacing an older copy.
fn write_asset(path: &std::path::Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)?;
    tracing::debug!(target: "codemark::agent", path = %path.display(), "wrote agent extension");
    Ok(())
}

/// An `opencode.json` that still runs the codemark MCP server (an earlier
/// `setup opencode`) would register a second, pull-only session beside the
/// plugin's.
fn warn_opencode_mcp(path: &std::path::Path) {
    let has_mcp = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v["mcp"]["codemark"].is_object());
    if has_mcp {
        println!(
            "Note: {} still runs the codemark MCP server; remove its mcp.codemark entry, or \
             opencode registers twice.",
            path.display()
        );
    }
}

fn setup(cli: &Cli, args: &AgentSetupArgs) -> Result<()> {
    match args.agent {
        SetupAgent::Gemini => {
            let entry = mcp_entry(&["agent", "mcp", "gemini"]);
            if args.print {
                let cfg = serde_json::json!({"mcpServers": {"codemark": entry}});
                println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
                return Ok(());
            }
            let path = config_root(cli)?.join(".gemini").join("settings.json");
            write_mcp_json(&path, "mcpServers", entry)?;
            println!("Wrote the codemark MCP server to {}", path.display());
            println!("Start Gemini CLI in this repo; it fetches replies with codemark_inbox.");
            Ok(())
        }
        SetupAgent::Opencode => {
            if args.print {
                print!("{}", codemark_agents::assets::OPENCODE_PLUGIN);
                return Ok(());
            }
            let dir = if args.global {
                user_config_dir("opencode")?.join("plugins")
            } else {
                config_root(cli)?.join(".opencode").join("plugins")
            };
            let path = dir.join("codemark.ts");
            write_asset(&path, codemark_agents::assets::OPENCODE_PLUGIN)?;
            println!("Wrote the codemark plugin to {}", path.display());
            println!(
                "Start opencode in a repo with a codemark database; comments are pushed to it."
            );
            warn_opencode_mcp(&config_root(cli)?.join("opencode.json"));
            Ok(())
        }
        SetupAgent::Pi => {
            if args.print {
                for (name, text) in codemark_agents::assets::PI_EXTENSION {
                    println!("==> {name} <==\n{text}");
                }
                return Ok(());
            }
            // pi loads user extensions from ~/.pi/agent/extensions; the
            // bridge is wanted in every repo, and stays idle outside one.
            let dir = codemark_core::config::home_dir()
                .ok_or_else(|| Error::Input("cannot find your home directory".into()))?
                .join(".pi")
                .join("agent")
                .join("extensions")
                .join("codemark");
            for (name, text) in codemark_agents::assets::PI_EXTENSION {
                write_asset(&dir.join(name), text)?;
            }
            println!("Wrote the codemark extension to {}", dir.display());
            println!("Start pi in a repo with a codemark database; comments are pushed to it.");
            Ok(())
        }
        SetupAgent::Codex => {
            let entry = codex_entry();
            if args.print {
                print!("{entry}");
                return Ok(());
            }
            let path = codex_config_path()?;
            let existing = std::fs::read_to_string(&path).unwrap_or_default();
            // Codex's config is the user's own TOML, comments and all: add the
            // table, never rewrite the file.
            if codex_has_codemark_server(&path, &existing)? {
                println!(
                    "{} already has [mcp_servers.codemark]; leaving it alone. It should read:\n\n{entry}",
                    path.display()
                );
                return Ok(());
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let sep = match existing.as_str() {
                "" => "",
                s if s.ends_with("\n\n") => "",
                s if s.ends_with('\n') => "\n",
                _ => "\n\n",
            };
            std::fs::write(&path, format!("{existing}{sep}{entry}"))?;
            tracing::debug!(target: "codemark::agent", path = %path.display(), "wrote codex mcp server config");
            println!("Added the codemark MCP server to {}", path.display());
            println!(
                "Codex starts it in the directory you run codex from, so start codex inside a \
                 repo with a codemark database. It fetches replies with codemark_inbox."
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_server_is_found_however_the_table_is_spelled() {
        let p = std::path::Path::new("config.toml");
        for found in [
            "[mcp_servers.codemark]\ncommand = \"codemark\"\n",
            "[mcp_servers.codemark] # local bridge\ncommand = \"codemark\"\n",
            "[mcp_servers.\"codemark\"]\ncommand = \"codemark\"\n",
            "mcp_servers = { codemark = { command = \"codemark\" } }\n",
        ] {
            assert!(codex_has_codemark_server(p, found).unwrap(), "{found}");
        }
        for missing in ["", "model = \"o3\"\n", "[mcp_servers.other]\ncommand = \"x\"\n"] {
            assert!(!codex_has_codemark_server(p, missing).unwrap(), "{missing}");
        }
        assert!(codex_has_codemark_server(p, "[mcp_servers\n").is_err());
    }
}
