//! Live agent bridge adapters.
//!
//! The bus itself (sessions, thread bindings, deliveries) lives in
//! `codemark-core` (`engine::agent`, `storage::agent_repo`) so the TUI can use
//! it without linking this crate. This crate holds what talks to agents:
//!
//! - [`runtime`]: what every adapter shares: register a session, claim
//!   queued deliveries, build the event an agent sees, write its answer.
//! - [`mcp`]: a minimal stdio MCP (JSON-RPC) server.
//! - [`server`]: the codemark MCP server any agent spawns: its tools, and
//!   whether replies are pushed (Claude) or pulled with `codemark_inbox`
//!   (Codex, Gemini CLI, opencode and other MCP clients).
//! - [`claude_inbox`]: Claude Code's cross-session inbox socket as a
//!   transport: find the repo's running sessions in Claude Code's registry,
//!   mirror them as agent sessions, and write queued replies to their inbox.
//!   The TUI links this crate for it, and dispatches in-process.
//!
//! Adapters in other languages (the pi extension, the opencode plugin)
//! listen on a socket of their own that speaks the same inbox frame, and
//! register it with `codemark agent register --address`; [`assets`] carries
//! their sources so `codemark agent setup` installs the version that matches
//! this binary.

pub mod claude_inbox;
pub mod mcp;
pub mod runtime;
pub mod server;

/// Agent extension sources, embedded so `codemark agent setup` installs the
/// ones matching this binary.
pub mod assets {
    /// The pi extension (`~/.pi/agent/extensions/codemark/`).
    pub const PI_EXTENSION: &[(&str, &str)] = &[
        ("index.ts", include_str!("../../../extras/pi-extension/index.ts")),
        ("package.json", include_str!("../../../extras/pi-extension/package.json")),
    ];
    /// The opencode plugin (`.opencode/plugins/codemark.ts`).
    pub const OPENCODE_PLUGIN: &str = include_str!("../../../extras/opencode-plugin/codemark.ts");
}
