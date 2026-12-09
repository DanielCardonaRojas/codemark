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
//!   (Codex, Gemini CLI and other MCP clients).
//! - [`claude`]: the Claude Code channel: the server plus a `claude/channel`
//!   push of each reply as `notifications/claude/channel`.
//!
//! - [`claude_inbox`]: Claude Code's cross-session inbox socket as a
//!   transport: find the repo's running sessions in Claude Code's registry,
//!   mirror them as agent sessions, and write queued replies to their inbox.
//!   The TUI links this crate for it, and dispatches in-process.
//!
//! Adapters in other languages (the pi extension) wrap the CLI's
//! `codemark agent watch`, which streams [`runtime::DeliveryEvent`]s.

pub mod claude;
pub mod claude_inbox;
pub mod mcp;
pub mod runtime;
pub mod server;
