//! Copying text to the system clipboard.
//!
//! Two transports:
//!
//! - **Native** (`copypasta`): the local OS clipboard (pasteboard on macOS, the
//!   X11/Wayland selection on Linux, the Windows clipboard).
//! - **OSC 52**: an escape sequence the *terminal emulator* interprets, setting
//!   the clipboard of the machine the user is sitting at. It is the only
//!   transport that works over SSH (a native copy there lands on the remote
//!   host's clipboard, if one exists at all) and on headless Linux.
//!
//! Over SSH, OSC 52 goes first; elsewhere native goes first and OSC 52 is the
//! fallback when native fails.
//!
//! Inside tmux an application's OSC 52 only reaches the outer terminal through
//! a DCS passthrough, which tmux drops unless `allow-passthrough` is on (off
//! by default). So inside tmux the terminal path first hands the text to
//! `tmux load-buffer -w`, which sets tmux's buffer and (with `set-clipboard`)
//! forwards it to the outer terminal itself; the passthrough wrapper is the
//! fallback, and only when tmux would actually pass it through. The OSC 52 write happens once per explicit user
//! action, so it never breaks the "idle TUI writes nothing" invariant.

use std::io::Write;

/// Which transport delivered a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyVia {
    Native,
    Osc52,
    /// `tmux load-buffer -w`: tmux's buffer, forwarded to the outer terminal.
    Tmux,
}

/// The result of a successful copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyOutcome {
    /// Number of characters copied (not bytes).
    pub chars: usize,
    pub via: CopyVia,
}

impl CopyOutcome {
    /// A short notification line, e.g. `Copied 12 chars`.
    pub fn message(&self) -> String {
        let unit = if self.chars == 1 { "char" } else { "chars" };
        format!("Copied {} {unit}", self.chars)
    }
}

/// The clipboard, holding the native context alive between copies (X11 only
/// serves the selection while its owner lives).
#[derive(Default)]
pub struct Clipboard {
    native: Option<copypasta::ClipboardContext>,
}

impl Clipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Copy `text`, choosing the transport for the current environment.
    pub fn copy(&mut self, text: &str) -> Result<CopyOutcome, String> {
        let chars = text.chars().count();
        if is_remote_session() {
            tracing::debug!(target: "codemark::clipboard", chars, "SSH session: copying via the terminal");
            let via = copy_via_terminal(text)?;
            return Ok(CopyOutcome { chars, via });
        }
        match self.copy_native(text) {
            Ok(()) => {
                tracing::debug!(target: "codemark::clipboard", chars, "copied via the native clipboard");
                Ok(CopyOutcome { chars, via: CopyVia::Native })
            }
            Err(native_err) => {
                tracing::warn!(
                    target: "codemark::clipboard",
                    error = %native_err,
                    "native clipboard failed; falling back to OSC 52"
                );
                let via = copy_via_terminal(text).map_err(|e| format!("{native_err}; {e}"))?;
                Ok(CopyOutcome { chars, via })
            }
        }
    }

    fn copy_native(&mut self, text: &str) -> Result<(), String> {
        use copypasta::ClipboardProvider;
        if self.native.is_none() {
            self.native = Some(
                copypasta::ClipboardContext::new()
                    .map_err(|e| format!("Failed to access clipboard: {e}"))?,
            );
        }
        let ctx = self.native.as_mut().expect("initialized above");
        ctx.set_contents(text.to_owned())
            .map_err(|e| format!("Failed to set clipboard contents: {e}"))
    }
}

/// Whether we run inside an SSH session, where the native clipboard is the
/// remote host's and only OSC 52 reaches the user's machine.
fn is_remote_session() -> bool {
    ["SSH_TTY", "SSH_CONNECTION"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

fn inside_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

/// Copy through the terminal emulator rather than the local OS clipboard:
/// tmux's own clipboard path inside tmux, else OSC 52. Errors (rather than
/// claiming success) when tmux would silently drop the escape sequence.
fn copy_via_terminal(text: &str) -> Result<CopyVia, String> {
    if inside_tmux() {
        match tmux_load_buffer(text) {
            Ok(()) => {
                tracing::debug!(target: "codemark::clipboard", "copied via tmux load-buffer -w");
                return Ok(CopyVia::Tmux);
            }
            Err(e) => {
                tracing::warn!(target: "codemark::clipboard", error = %e, "tmux load-buffer failed; trying OSC 52 passthrough");
            }
        }
        if tmux_option("allow-passthrough").as_deref() == Some("off") {
            return Err("tmux drops clipboard escapes: add `set -g allow-passthrough on` to \
                        tmux.conf, or use tmux 3.2+ for `load-buffer -w`"
                .to_string());
        }
    }
    write_osc52(text).map_err(|e| format!("Failed to copy via OSC 52: {e}"))?;
    Ok(CopyVia::Osc52)
}

/// `tmux load-buffer -w -` with `text` on stdin (tmux 3.2+ for `-w`).
fn tmux_load_buffer(text: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("tmux")
        .args(["load-buffer", "-w", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run tmux: {e}"))?;
    // Write, then always reap the child (even when the write failed, e.g.
    // tmux exited early rejecting `-w`) so no zombie is left behind. The
    // stdin handle drops at the end of the statement, closing the pipe.
    let written = match child.stdin.take() {
        Some(mut stdin) => {
            stdin.write_all(text.as_bytes()).map_err(|e| format!("failed to write to tmux: {e}"))
        }
        None => Err("tmux stdin unavailable".to_string()),
    };
    let output = child.wait_with_output().map_err(|e| format!("tmux failed: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    written
}

/// A global tmux option's value (`tmux show -gv <name>`), if readable.
fn tmux_option(name: &str) -> Option<String> {
    let output = std::process::Command::new("tmux").args(["show", "-gv", name]).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn write_osc52(text: &str) -> std::io::Result<()> {
    let seq = osc52_sequence(text, inside_tmux());
    let mut out = std::io::stdout().lock();
    out.write_all(seq.as_bytes())?;
    out.flush()
}

/// The OSC 52 "set clipboard" sequence for `text`. Inside tmux the sequence is
/// wrapped in a DCS passthrough (with inner ESCs doubled) so tmux forwards it
/// to the outer terminal.
pub(crate) fn osc52_sequence(text: &str, inside_tmux: bool) -> String {
    let osc = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    if inside_tmux { format!("\x1bPtmux;{}\x1b\\", osc.replace('\x1b', "\x1b\x1b")) } else { osc }
}

/// Standard (RFC 4648) base64 with padding. Small enough not to warrant a
/// dependency for this one call site.
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "input {input:?}");
        }
    }

    #[test]
    fn base64_handles_multibyte_utf8() {
        assert_eq!(base64_encode("é→".as_bytes()), "w6nihpI=");
    }

    #[test]
    fn osc52_plain_sequence() {
        assert_eq!(osc52_sequence("foo", false), "\x1b]52;c;Zm9v\x07");
    }

    #[test]
    fn osc52_tmux_passthrough_doubles_inner_escapes() {
        assert_eq!(osc52_sequence("foo", true), "\x1bPtmux;\x1b\x1b]52;c;Zm9v\x07\x1b\\");
    }

    #[test]
    fn outcome_message_pluralizes() {
        let one = CopyOutcome { chars: 1, via: CopyVia::Native };
        let many = CopyOutcome { chars: 12, via: CopyVia::Osc52 };
        assert_eq!(one.message(), "Copied 1 char");
        assert_eq!(many.message(), "Copied 12 chars");
    }
}
