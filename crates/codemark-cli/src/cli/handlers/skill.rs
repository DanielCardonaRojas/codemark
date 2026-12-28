//! `install-skill` handler: install the codemark agent skill into the
//! directory expected by a chosen AI coding agent.
//!
//! The skill (`extras/skills/codemark`) is embedded in the binary, so a
//! default install works offline and always matches the binary that wrote it.
//! An explicit `--version` for a different release downloads that release's
//! skill asset (`codemark-skill-<version>.zip`) from GitHub instead and pins
//! it: `--check` and `--update` then leave it alone.
//!
//! Every install records the skill's version in a `VERSION` file next to
//! `SKILL.md`. Agents read the copied files, not the binary, so upgrading
//! codemark leaves installed skills behind: `install-skill --check` reports
//! them and `install-skill --update` rewrites them from the embedded copy.

use std::io::{self, Cursor, IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::cli::output::OutputMode;
use crate::cli::{Cli, InstallSkillArgs, SkillAgent, SkillScope};
use codemark_core::error::{Error, Result};
use codemark_core::sync::build_sync_http_client;

const SKILL_NAME: &str = "codemark";
const REPO_SLUG: &str = "DanielCardonaRojas/codemark";

/// File inside the installed skill folder that pins the release version the
/// skill was published for. Written by every `install-skill`, and stamped by
/// `release-skill.yml` into the downloadable archives.
const VERSION_FILE: &str = "VERSION";

/// Marker file of a skill deliberately installed for another release with
/// `--version`. It holds that version; `--check`/`--update` skip such installs.
const PIN_FILE: &str = "PINNED";

/// Version placeholder in the repo copy of the skill, replaced with the real
/// version when the skill is written out (and by the release workflow).
const DEV_PLACEHOLDER: &str = "0.0.0-dev";

/// Version of the running binary.
const BINARY_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The skill shipped with this binary, as `(path inside the skill folder,
/// contents)`. `VERSION` is omitted: it is written from the binary's version.
/// `test_embedded_skill_matches_source_dir` keeps this list in sync with
/// `extras/skills/codemark`.
const EMBEDDED_SKILL: &[(&str, &str)] = &[
    ("SKILL.md", include_str!("../../../../../extras/skills/codemark/SKILL.md")),
    ("examples.md", include_str!("../../../../../extras/skills/codemark/examples.md")),
    ("templates.md", include_str!("../../../../../extras/skills/codemark/templates.md")),
    ("queries/common.md", include_str!("../../../../../extras/skills/codemark/queries/common.md")),
    ("queries/csharp.md", include_str!("../../../../../extras/skills/codemark/queries/csharp.md")),
    ("queries/dart.md", include_str!("../../../../../extras/skills/codemark/queries/dart.md")),
    ("queries/go.md", include_str!("../../../../../extras/skills/codemark/queries/go.md")),
    ("queries/java.md", include_str!("../../../../../extras/skills/codemark/queries/java.md")),
    ("queries/python.md", include_str!("../../../../../extras/skills/codemark/queries/python.md")),
    ("queries/rust.md", include_str!("../../../../../extras/skills/codemark/queries/rust.md")),
    ("queries/swift.md", include_str!("../../../../../extras/skills/codemark/queries/swift.md")),
    (
        "queries/typescript.md",
        include_str!("../../../../../extras/skills/codemark/queries/typescript.md"),
    ),
];

const ALL_AGENTS: [SkillAgent; 4] =
    [SkillAgent::Claude, SkillAgent::Copilot, SkillAgent::Agents, SkillAgent::Gemini];
const ALL_SCOPES: [SkillScope; 2] = [SkillScope::User, SkillScope::Project];

/// Upper bound on the skill archive download size (16 MiB). The skill is a
/// handful of markdown files, so anything larger indicates a wrong/corrupt
/// asset and is rejected before buffering it into memory.
const MAX_ASSET_BYTES: u64 = 16 * 1024 * 1024;

/// Validate a release version/tag before interpolating it into a URL.
///
/// Tags are simple (`0.7.3`); anything with path separators, whitespace, or
/// URL-special characters is a typo and would produce a confusing HTTP error
/// rather than the friendly "asset not published" message.
fn validate_version(version: &str) -> Result<()> {
    let ok = !version.is_empty()
        && version.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'));
    if ok {
        Ok(())
    } else {
        Err(Error::Input(format!(
            "invalid version '{version}': expected a release tag like '0.7.3'"
        )))
    }
}

/// Contents of an embedded skill file, with the version placeholder in
/// `SKILL.md` replaced by `version`.
fn embedded_file(contents: &str, rel: &str, version: &str) -> String {
    if rel == "SKILL.md" {
        contents.replace(DEV_PLACEHOLDER, version)
    } else {
        contents.to_string()
    }
}

/// Handle `codemark install-skill`.
pub async fn handle_install_skill(
    _cli: &Cli,
    mode: &OutputMode,
    args: &InstallSkillArgs,
) -> Result<()> {
    if let Some(file) = &args.print {
        return print_embedded(file);
    }
    if args.check || args.update {
        let installs = collect_installs(args.agent, args.scope, args.dir.as_deref())?;
        let dir = args.dir.as_deref().map(absolute_dir).transpose()?;
        return if args.update {
            handle_update(mode, installs, dir.as_deref())
        } else {
            report_check(mode, &installs, dir.as_deref())
        };
    }
    // clap enforces `--dir` or both `--agent` and `--scope` otherwise.
    let target = match (&args.dir, args.agent, args.scope) {
        (Some(dir), _, _) => InstallTarget::Dir(absolute_dir(dir)?),
        (None, Some(agent), Some(scope)) => InstallTarget::Agent { agent, scope },
        _ => {
            return Err(Error::Input(
                "--dir, or both --agent and --scope, are required to install".to_string(),
            ));
        }
    };

    // The binary's own version comes from the embedded copy; any other
    // release is downloaded and pinned.
    let pinned = match &args.version {
        Some(v) if normalize_version(v) != normalize_version(BINARY_VERSION) => {
            validate_version(v)?;
            Some(v.clone())
        }
        _ => None,
    };
    let version = pinned.clone().unwrap_or_else(|| BINARY_VERSION.to_string());

    // Resolve the directory that will contain the `codemark/` skill folder.
    let skills_root = match &target {
        InstallTarget::Agent { agent, scope } => skill_install_root(*agent, *scope)?,
        InstallTarget::Dir(dir) => dir.clone(),
    };
    let target_dir = skills_root.join(SKILL_NAME);

    tracing::debug!(
        target: "codemark::skill",
        version = %version,
        pinned = pinned.is_some(),
        install_target = ?target,
        target = %target_dir.display(),
        "installing skill"
    );

    // Confirm before clobbering an existing install.
    if target_dir.exists() && !args.force && !confirm_overwrite(mode, &target_dir)? {
        return Err(Error::Operation(format!(
            "skill already installed at {}; re-run with --force to overwrite",
            target_dir.display()
        )));
    }

    match &pinned {
        None => install_staged(&target_dir, stage_embedded)?,
        Some(v) => {
            let bytes = download_skill_archive(v).await?;
            install_staged(&target_dir, |staging_root| stage_archive(&bytes, staging_root, v))?
        }
    };

    // Gemini consumes `.toml` custom commands rather than SKILL.md skills, so
    // drop a thin command file that points the agent at the installed SKILL.md.
    // A `--dir` install has no known agent layout, so it gets the skill only.
    if let InstallTarget::Agent { agent: SkillAgent::Gemini, scope } = target {
        write_gemini_shim(&skills_root, scope).map_err(|e| {
            Error::Operation(format!(
                "skill installed at {}, but the Gemini command was not written: {e}; re-run with --force to retry",
                target_dir.display()
            ))
        })?;
    }

    report_success(mode, target.agent(), &version, pinned.is_some(), &target_dir)
}

/// `--print [FILE]`: write an embedded skill file (default `SKILL.md`) to
/// stdout, for setups that can't run an install (read-only or sandboxed
/// skill directories, Nix derivations).
fn print_embedded(file: &str) -> Result<()> {
    let rel = file.trim_start_matches("./");
    let Some((rel, contents)) = EMBEDDED_SKILL.iter().find(|(r, _)| *r == rel) else {
        let available: Vec<_> = EMBEDDED_SKILL.iter().map(|(r, _)| *r).collect();
        return Err(Error::Input(format!(
            "no skill file '{file}'; available: {}",
            available.join(", ")
        )));
    };
    tracing::debug!(target: "codemark::skill", file = %rel, "printing embedded skill file");
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(embedded_file(contents, rel, BINARY_VERSION).as_bytes())
        .map_err(|e| Error::Operation(format!("failed to write skill file: {e}")))?;
    Ok(())
}

/// Download the skill archive attached to release `version`.
async fn download_skill_archive(version: &str) -> Result<Vec<u8>> {
    let asset_url = format!(
        "https://github.com/{REPO_SLUG}/releases/download/{version}/codemark-skill-{version}.zip"
    );
    tracing::debug!(target: "codemark::http", url = %asset_url, "downloading skill asset");
    let client = build_sync_http_client()?;
    let response = client
        .get(&asset_url)
        .send()
        .await
        .map_err(|e| Error::Operation(format!("failed to download skill asset: {e}")))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(Error::Input(format!(
            "skill asset not published for version {version} — the maintainer may not have attached it to the {version} release"
        )));
    }
    if !response.status().is_success() {
        return Err(Error::Operation(format!(
            "failed to download skill asset: HTTP {}",
            response.status()
        )));
    }

    // Reject oversized assets before buffering them into memory. The skill is a
    // few markdown files, so a large content-length means a wrong/corrupt asset.
    if let Some(len) = response.content_length()
        && len > MAX_ASSET_BYTES
    {
        return Err(Error::Operation(format!(
            "skill asset is too large ({len} bytes, limit {MAX_ASSET_BYTES})"
        )));
    }

    let bytes = response
        .bytes()
        .await
        .map_err(|e| Error::Operation(format!("failed to read skill asset body: {e}")))?;

    // Guard again in case content-length was absent or understated.
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(Error::Operation(format!(
            "skill asset is too large ({} bytes, limit {MAX_ASSET_BYTES})",
            bytes.len()
        )));
    }
    Ok(bytes.to_vec())
}

/// Write the embedded skill under `<staging_root>/codemark`, stamped with the
/// binary's version.
fn stage_embedded(staging_root: &Path) -> Result<PathBuf> {
    let skill_dir = staging_root.join(SKILL_NAME);
    for (rel, contents) in EMBEDDED_SKILL {
        let path = skill_dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Operation(format!("failed to create skill directory: {e}")))?;
        }
        std::fs::write(&path, embedded_file(contents, rel, BINARY_VERSION))
            .map_err(|e| Error::Operation(format!("failed to write skill file {rel}: {e}")))?;
    }
    record_installed_version(&skill_dir, BINARY_VERSION)?;
    tracing::debug!(target: "codemark::skill", files = EMBEDDED_SKILL.len(), "staged embedded skill");
    Ok(skill_dir)
}

/// Extract a downloaded release archive under `<staging_root>/codemark` and
/// pin it to `version`.
fn stage_archive(bytes: &[u8], staging_root: &Path, version: &str) -> Result<PathBuf> {
    // The archive's top-level entry is `codemark/` (produced by zipping the
    // `codemark` folder), so files land directly under `<staging_root>/codemark/`.
    extract_skill_archive(bytes, staging_root)?;
    let skill_dir = staging_root.join(SKILL_NAME);
    // Archives published before version stamping lack the file, so it is
    // always written from the tag that was actually downloaded.
    record_installed_version(&skill_dir, version)?;
    pin_skill(&skill_dir, version)?;
    Ok(skill_dir)
}

/// Stage a skill with `stage` (given a fresh staging root, it returns the
/// staged `codemark/` folder) and swap it into the skill folder `target`.
///
/// An existing `target` is resolved through symlinks first, so a skill shared
/// by linking one agent's folder to another's is updated at its destination
/// and the link keeps working, instead of the link being replaced by a copy.
///
/// Staging happens next to the target so a failure partway through (corrupt
/// archive, disk full) never touches an existing install, and the final
/// rename stays on one filesystem.
fn install_staged(target: &Path, stage: impl FnOnce(&Path) -> Result<PathBuf>) -> Result<PathBuf> {
    let target_dir = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if target_dir != target {
        tracing::debug!(
            target: "codemark::skill",
            link = %target.display(),
            resolved = %target_dir.display(),
            "installing through symlinked skill folder"
        );
    }
    let skills_root = target_dir.parent().ok_or_else(|| {
        Error::Operation(format!("invalid skill folder: {}", target_dir.display()))
    })?;
    std::fs::create_dir_all(skills_root)
        .map_err(|e| Error::Operation(format!("failed to create install directory: {e}")))?;

    let staging_root = skills_root.join(format!(".{SKILL_NAME}.tmp-{}", std::process::id()));
    // Clear any leftover staging dir from a previous interrupted run.
    let _ = std::fs::remove_dir_all(&staging_root);
    let staged_skill = match stage(&staging_root) {
        Ok(dir) => dir,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging_root);
            return Err(e);
        }
    };

    // Swap the staged skill into place. The old install is moved aside (not
    // deleted) first, so a failed swap can put it back.
    let backup_dir = skills_root.join(format!(".{SKILL_NAME}.bak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&backup_dir);
    let had_existing = target_dir.exists();
    if had_existing && let Err(e) = std::fs::rename(&target_dir, &backup_dir) {
        let _ = std::fs::remove_dir_all(&staging_root);
        return Err(Error::Operation(format!("failed to move existing skill aside: {e}")));
    }
    if let Err(e) = std::fs::rename(&staged_skill, &target_dir) {
        if had_existing && let Err(restore) = std::fs::rename(&backup_dir, &target_dir) {
            tracing::error!(
                target: "codemark::skill",
                backup = %backup_dir.display(),
                error = %restore,
                "failed to restore previous skill after a failed install"
            );
        }
        let _ = std::fs::remove_dir_all(&staging_root);
        return Err(Error::Operation(format!("failed to install skill: {e}")));
    }
    let _ = std::fs::remove_dir_all(&backup_dir);
    let _ = std::fs::remove_dir_all(&staging_root);
    tracing::debug!(target: "codemark::skill", target = %target_dir.display(), "skill installed");
    Ok(target_dir)
}

/// Mark a staged skill as deliberately pinned to `version`: a `PINNED`
/// marker for `--check`/`--update`, and a note in SKILL.md so the agent's
/// own session check doesn't warn about the difference either.
fn pin_skill(skill_dir: &Path, version: &str) -> Result<()> {
    std::fs::write(skill_dir.join(PIN_FILE), format!("{version}\n"))
        .map_err(|e| Error::Operation(format!("failed to record skill pin: {e}")))?;
    let skill_md = skill_dir.join("SKILL.md");
    let raw = std::fs::read_to_string(&skill_md)
        .map_err(|e| Error::Operation(format!("failed to read SKILL.md: {e}")))?;
    std::fs::write(&skill_md, with_pin_note(&raw, version))
        .map_err(|e| Error::Operation(format!("failed to write SKILL.md: {e}")))?;
    tracing::debug!(target: "codemark::skill", version = %version, "pinned skill");
    Ok(())
}

/// Insert the pin note into SKILL.md: right under the `## Version Check`
/// heading when there is one (every release since version pinning), else
/// after the frontmatter, else at the top.
fn with_pin_note(skill_md: &str, version: &str) -> String {
    let note = format!(
        "> **Pinned:** this skill was installed for codemark {version} on purpose \
         (`install-skill --version {version}`). Don't warn when `codemark --version` \
         differs.\n"
    );
    // Byte offset just past the first line matching `pred`, after `from`.
    let after_line = |from: usize, pred: &dyn Fn(&str) -> bool| {
        let mut offset = from;
        for line in skill_md[from..].split_inclusive('\n') {
            offset += line.len();
            if pred(line) {
                return Some(offset);
            }
        }
        None
    };
    let heading = after_line(0, &|l| l.trim_start().starts_with("## Version Check"));
    let frontmatter = || {
        let first = skill_md.split_inclusive('\n').next()?;
        (first.trim() == "---").then(|| after_line(first.len(), &|l| l.trim() == "---"))?
    };
    match heading.or_else(frontmatter) {
        Some(at) => format!("{}\n{note}{}", &skill_md[..at], &skill_md[at..]),
        None => format!("{note}\n{skill_md}"),
    }
}

/// Write the `VERSION` marker into a staged skill folder.
///
/// An archive stamped with a *different* release than the one requested was
/// attached to the wrong release; installing it under the requested tag would
/// make `--check` vouch for the wrong instructions, so it is rejected (before
/// any existing install is touched). Archives without a marker, or carrying the
/// unstamped `-dev` placeholder, take the requested tag.
fn record_installed_version(skill_dir: &Path, version: &str) -> Result<()> {
    let path = skill_dir.join(VERSION_FILE);
    if let Some(stamped) = read_version_file(skill_dir)
        && !is_dev_version(&stamped)
        && normalize_version(&stamped) != normalize_version(version)
    {
        tracing::warn!(
            target: "codemark::skill",
            stamped = %stamped,
            requested = %version,
            "skill archive is stamped with a different version than its release tag"
        );
        return Err(Error::Operation(format!(
            "skill archive for {version} is stamped as version {stamped}; refusing to install a mismatched skill"
        )));
    }
    std::fs::write(&path, format!("{version}\n"))
        .map_err(|e| Error::Operation(format!("failed to record skill version: {e}")))?;
    tracing::debug!(target: "codemark::skill", version = %version, path = %path.display(), "recorded skill version");
    Ok(())
}

/// Read the `VERSION` marker of an installed skill, if present and non-empty.
fn read_version_file(skill_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(skill_dir.join(VERSION_FILE)).ok()?;
    let v = raw.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// Read the `metadata.codemark-version` frontmatter field of a SKILL.md.
///
/// Fallback for installs whose `VERSION` file was removed; only the
/// frontmatter block (between the leading `---` fences) is scanned.
fn read_frontmatter_version(skill_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(skill_dir.join("SKILL.md")).ok()?;
    let mut lines = raw.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    lines
        .take_while(|l| l.trim() != "---")
        .find_map(|l| l.trim().strip_prefix("codemark-version:"))
        .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        .filter(|v| !v.is_empty())
}

/// The version an installed skill was released for, if it records one.
fn installed_skill_version(skill_dir: &Path) -> Option<String> {
    read_version_file(skill_dir).or_else(|| read_frontmatter_version(skill_dir))
}

/// Strip a leading `v` so `v0.8.0` and `0.8.0` compare equal.
fn normalize_version(v: &str) -> &str {
    v.strip_prefix('v').unwrap_or(v)
}

/// Development builds (`0.0.0-dev` placeholder in the repo copy) never warn.
fn is_dev_version(v: &str) -> bool {
    v.ends_with("-dev")
}

/// How an installed skill relates to the running binary.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SkillStatus {
    /// Skill version equals the binary version.
    Current,
    /// Skill was released for a different version.
    Mismatch,
    /// Skill was deliberately installed for another release (`--version`).
    Pinned,
    /// Skill predates version pinning, so its version is unknown.
    Unversioned,
    /// Either side is a development build; comparison skipped.
    Dev,
}

impl SkillStatus {
    fn as_str(&self) -> &'static str {
        match self {
            SkillStatus::Current => "current",
            SkillStatus::Mismatch => "mismatch",
            SkillStatus::Pinned => "pinned",
            SkillStatus::Unversioned => "unversioned",
            SkillStatus::Dev => "dev",
        }
    }

    fn needs_reinstall(&self) -> bool {
        matches!(self, SkillStatus::Mismatch | SkillStatus::Unversioned)
    }
}

/// Compare an installed skill's version against the binary's.
///
/// Matching is exact (modulo a leading `v`): codemark doesn't follow semver,
/// so any release may change the commands the skill teaches.
fn compare_versions(skill: Option<&str>, binary: &str) -> SkillStatus {
    match skill {
        None => SkillStatus::Unversioned,
        Some(s) if is_dev_version(s) || is_dev_version(binary) => SkillStatus::Dev,
        Some(s) if normalize_version(s) == normalize_version(binary) => SkillStatus::Current,
        Some(_) => SkillStatus::Mismatch,
    }
}

/// Version and status of the skill installed at `skill_dir`. A mismatch is
/// reported as `Pinned` when the install carries a pin for its own version.
fn classify_install(skill_dir: &Path, binary: &str) -> (Option<String>, SkillStatus) {
    let version = installed_skill_version(skill_dir);
    let mut status = compare_versions(version.as_deref(), binary);
    if status == SkillStatus::Mismatch {
        let pin = std::fs::read_to_string(skill_dir.join(PIN_FILE)).ok();
        let pin = pin.as_deref().map(str::trim);
        if pin
            .zip(version.as_deref())
            .is_some_and(|(p, v)| normalize_version(p) == normalize_version(v))
        {
            status = SkillStatus::Pinned;
        }
    }
    (version, status)
}

/// Where a skill is (or will be) installed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InstallTarget {
    /// An agent's conventional skills directory for a scope.
    Agent { agent: SkillAgent, scope: SkillScope },
    /// An explicit skills directory (`--dir`), e.g. a config dir that a
    /// sandbox mounts somewhere other than the agent's default.
    Dir(PathBuf),
}

impl InstallTarget {
    fn agent(&self) -> Option<SkillAgent> {
        match self {
            InstallTarget::Agent { agent, .. } => Some(*agent),
            InstallTarget::Dir(_) => None,
        }
    }

    fn scope(&self) -> Option<SkillScope> {
        match self {
            InstallTarget::Agent { scope, .. } => Some(*scope),
            InstallTarget::Dir(_) => None,
        }
    }

    fn label(&self) -> String {
        match self {
            InstallTarget::Agent { agent, scope } => {
                format!("{} ({})", agent_name(*agent), scope_name(*scope))
            }
            InstallTarget::Dir(_) => "dir".to_string(),
        }
    }
}

/// Stands in for a `--dir` path that can't be pasted into a command verbatim.
const DIR_PLACEHOLDER: &str = "<DIR>";

/// `path` as a string, if every character means the same thing unquoted in
/// POSIX shells, PowerShell, and cmd.exe. `\` is rejected even on Windows,
/// where a POSIX shell (Git Bash, MSYS) would consume it as an escape.
fn shell_safe_path(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    let safe = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:~".contains(c))
        && !s.starts_with(['~', '-']);
    safe.then(|| s.to_string())
}

/// One installed skill found by `--check`/`--update`.
struct SkillInstall {
    target: InstallTarget,
    /// The installed `codemark/` skill folder.
    path: PathBuf,
    version: Option<String>,
    status: SkillStatus,
    /// Gemini skills roots whose `codemark/` resolves to this same folder
    /// (shared by symlink) and were folded into this entry by the scan.
    /// Each still needs its own Gemini command file.
    gemini_aliases: Vec<(PathBuf, SkillScope)>,
}

impl SkillInstall {
    /// The command that refreshes this install from the binary.
    ///
    /// `--update` searches project installs from the current directory up to
    /// the repository root, so no directory to run it from is needed.
    fn update_command(&self) -> String {
        match &self.target {
            InstallTarget::Agent { agent, scope } => format!(
                "codemark install-skill --update --agent {} --scope {}",
                agent_name(*agent),
                scope_name(*scope)
            ),
            InstallTarget::Dir(dir) => {
                // Quoting rules differ across sh, PowerShell, and cmd.exe, so a
                // path that would need quoting is never pasted in: the command
                // keeps a `<DIR>` placeholder and the report names the path.
                let arg = shell_safe_path(dir).unwrap_or_else(|| DIR_PLACEHOLDER.to_string());
                format!("codemark install-skill --update --dir {arg}")
            }
        }
    }
}

/// Directories that may hold a project-scope install, nearest first: `cwd`
/// and its ancestors up to the enclosing repository root (the first directory
/// containing `.git`). Without a repository only `cwd` is searched, so a
/// stray install higher up the filesystem isn't misattributed to this project.
fn project_bases(cwd: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    for dir in cwd.ancestors() {
        bases.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            return bases;
        }
    }
    vec![cwd.to_path_buf()]
}

/// Scan the install roots (optionally narrowed to one agent/scope) for
/// installed codemark skills and classify each against `binary`.
///
/// User installs live under `home` (Claude's under `claude_config` when
/// `CLAUDE_CONFIG_DIR` is set); project installs are searched from `cwd` up to
/// the repository root so `--check` works from any subdirectory. A scope
/// whose base directory is `None` is skipped.
fn scan_installs(
    agent: Option<SkillAgent>,
    scope: Option<SkillScope>,
    binary: &str,
    home: Option<&Path>,
    cwd: Option<&Path>,
    claude_config: Option<&Path>,
) -> Vec<SkillInstall> {
    // Canonical skill folder -> index into `found`.
    let mut seen: Vec<(PathBuf, usize)> = Vec::new();
    let mut found: Vec<SkillInstall> = Vec::new();
    for a in ALL_AGENTS.into_iter().filter(|a| agent.is_none_or(|x| x == *a)) {
        for s in ALL_SCOPES.into_iter().filter(|s| scope.is_none_or(|x| x == *s)) {
            let roots: Vec<PathBuf> = match (s, home, cwd) {
                (SkillScope::User, home, _) => match user_skills_root(a, home, claude_config) {
                    Some(root) => vec![root],
                    None => continue,
                },
                (SkillScope::Project, _, Some(cwd)) => project_bases(cwd)
                    .into_iter()
                    .map(|base| base.join(skills_rel_dir(a, s)))
                    .collect(),
                _ => continue,
            };
            for root in roots {
                let path = root.join(SKILL_NAME);
                if !path.join("SKILL.md").is_file() {
                    continue;
                }
                // User and project roots coincide when run from $HOME; compare
                // canonical paths so symlinked prefixes (macOS /var ->
                // /private/var) don't report the same install twice.
                let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if let Some(&(_, idx)) = seen.iter().find(|(k, _)| *k == key) {
                    if a == SkillAgent::Gemini && found[idx].target.agent() != Some(a) {
                        found[idx].gemini_aliases.push((root.clone(), s));
                    }
                    continue;
                }
                seen.push((key, found.len()));
                let (version, status) = classify_install(&path, binary);
                tracing::debug!(
                    target: "codemark::skill",
                    agent = ?a,
                    scope = ?s,
                    path = %path.display(),
                    version = ?version,
                    binary = %binary,
                    status = status.as_str(),
                    "checked installed skill"
                );
                found.push(SkillInstall {
                    target: InstallTarget::Agent { agent: a, scope: s },
                    path,
                    version,
                    status,
                    gemini_aliases: Vec::new(),
                });
            }
        }
    }
    tracing::debug!(
        target: "codemark::skill",
        agent = ?agent,
        scope = ?scope,
        home = ?home,
        cwd = ?cwd,
        claude_config = ?claude_config,
        installs = found.len(),
        "skill install scan complete"
    );
    found
}

/// Whether a `--check` over `agent`/`scope` has a user-scope root under the
/// home directory: every agent except Claude with `CLAUDE_CONFIG_DIR` set.
fn user_scan_needs_home(
    agent: Option<SkillAgent>,
    scope: Option<SkillScope>,
    claude_config_set: bool,
) -> bool {
    scope != Some(SkillScope::Project)
        && ALL_AGENTS
            .into_iter()
            .filter(|a| agent.is_none_or(|x| x == *a))
            .any(|a| !(a == SkillAgent::Claude && claude_config_set))
}

/// Check the skill installed in an explicit skills directory (`--dir`).
fn scan_dir(skills_root: &Path, binary: &str) -> Vec<SkillInstall> {
    let path = skills_root.join(SKILL_NAME);
    if !path.join("SKILL.md").is_file() {
        tracing::debug!(target: "codemark::skill", path = %path.display(), "no skill in --dir");
        return Vec::new();
    }
    let (version, status) = classify_install(&path, binary);
    tracing::debug!(
        target: "codemark::skill",
        path = %path.display(),
        version = ?version,
        binary = %binary,
        status = status.as_str(),
        "checked skill in --dir"
    );
    vec![SkillInstall {
        target: InstallTarget::Dir(skills_root.to_path_buf()),
        path,
        version,
        status,
        gemini_aliases: Vec::new(),
    }]
}

/// Find the installs `--check`/`--update` act on: the `--dir`, or the agent
/// roots narrowed by `--agent`/`--scope`.
fn collect_installs(
    agent: Option<SkillAgent>,
    scope: Option<SkillScope>,
    dir: Option<&Path>,
) -> Result<Vec<SkillInstall>> {
    if let Some(dir) = dir {
        return Ok(scan_dir(&absolute_dir(dir)?, BINARY_VERSION));
    }
    // Resolve only the base directories the selected targets need, so e.g.
    // `--scope user` still works when the working directory was deleted, and
    // a Claude check under CLAUDE_CONFIG_DIR needs no home. A needed root that
    // can't be resolved fails rather than being silently skipped.
    let claude_config = claude_config_dir();
    let home = if user_scan_needs_home(agent, scope, claude_config.is_some()) {
        Some(home_dir()?)
    } else {
        None
    };
    let cwd = if scope != Some(SkillScope::User) { Some(current_dir()?) } else { None };
    Ok(scan_installs(
        agent,
        scope,
        BINARY_VERSION,
        home.as_deref(),
        cwd.as_deref(),
        claude_config.as_deref(),
    ))
}

/// JSON fields describing an install, shared by `--check` and `--update`.
fn install_json(i: &SkillInstall) -> serde_json::Value {
    serde_json::json!({
        "agent": i.target.agent().map(agent_name),
        "scope": i.target.scope().map(scope_name),
        "dir": match &i.target {
            InstallTarget::Dir(d) => Some(d.display().to_string()),
            InstallTarget::Agent { .. } => None,
        },
        "path": i.path.display().to_string(),
        "skill_version": i.version,
        "status": i.status.as_str(),
    })
}

/// Handle `codemark install-skill --check`: report installs, change nothing.
fn report_check(mode: &OutputMode, installs: &[SkillInstall], dir: Option<&Path>) -> Result<()> {
    let stale = installs.iter().filter(|i| i.status.needs_reinstall()).count();
    if stale > 0 {
        tracing::info!(target: "codemark::skill", stale, "installed skill(s) don't match the binary");
    }

    match mode {
        OutputMode::Json => {
            let items: Vec<_> = installs
                .iter()
                .map(|i| {
                    let mut item = install_json(i);
                    // Key kept from before `--update` existed; it now holds
                    // the update command.
                    item["reinstall_command"] =
                        serde_json::json!(i.status.needs_reinstall().then(|| i.update_command()));
                    item
                })
                .collect();
            crate::cli::output::write_json_success(&serde_json::json!({
                "binary_version": BINARY_VERSION,
                "ok": stale == 0,
                "installs": items,
            }))?;
        }
        _ => print!("{}", render_check_report(installs, BINARY_VERSION, dir)),
    }
    Ok(())
}

/// Handle `codemark install-skill --update`: rewrite every stale install from
/// the embedded skill. Current, pinned, and development installs are left
/// alone. A Gemini install whose command file is missing gets it rewritten,
/// as a fresh `--agent gemini` install would.
///
/// A symlinked skill folder is updated at its destination, even when that
/// lies outside the scanned scope (e.g. a project install linking to a user
/// one): sharing one skill across agents by linking is intended.
fn handle_update(mode: &OutputMode, installs: Vec<SkillInstall>, dir: Option<&Path>) -> Result<()> {
    let mut updated = Vec::new();
    let mut failures = Vec::new();
    for install in &installs {
        if install.status.needs_reinstall() {
            // Re-check right before replacing: an explicit `--version` install
            // may have pinned (or refreshed) this folder since the scan.
            let (_, now) = classify_install(&install.path, BINARY_VERSION);
            if !now.needs_reinstall() {
                tracing::info!(
                    target: "codemark::skill",
                    path = %install.path.display(),
                    status = now.as_str(),
                    "skill changed since the scan; not updating"
                );
                continue;
            }
            tracing::info!(
                target: "codemark::skill",
                path = %install.path.display(),
                from = ?install.version,
                to = BINARY_VERSION,
                "updating installed skill"
            );
            match install_staged(&install.path, stage_embedded) {
                Ok(_) => updated.push(install.path.clone()),
                Err(e) => {
                    failures.push(format!("{}: {e}", install.path.display()));
                    continue;
                }
            }
        }
        // Every Gemini root that exposes this skill (its own, or one folded
        // into it as a symlinked duplicate) needs its command file.
        let own = match (&install.target, install.path.parent()) {
            (InstallTarget::Agent { agent: SkillAgent::Gemini, scope }, Some(root)) => {
                Some((root.to_path_buf(), *scope))
            }
            _ => None,
        };
        for (skills_root, scope) in own.iter().chain(&install.gemini_aliases) {
            if gemini_command_path(skills_root).is_some_and(|p| p.is_file()) {
                continue;
            }
            tracing::info!(target: "codemark::skill", root = %skills_root.display(), "restoring missing Gemini command");
            if let Err(e) = write_gemini_shim(skills_root, *scope) {
                failures.push(format!("{}: {e}", skills_root.display()));
            }
        }
    }
    if !failures.is_empty() {
        let done = if updated.is_empty() {
            String::new()
        } else {
            format!(" (updated {} other install(s))", updated.len())
        };
        return Err(Error::Operation(format!(
            "failed to update {} skill install(s){done}: {}",
            failures.len(),
            failures.join("; ")
        )));
    }

    match mode {
        OutputMode::Json => {
            let items: Vec<_> = installs
                .iter()
                .map(|i| {
                    let mut item = install_json(i);
                    let did_update = updated.contains(&i.path);
                    item["updated"] = serde_json::json!(did_update);
                    if did_update {
                        // `skill_version`/`status` describe the install now,
                        // as in `--check`; the scan's view moves to `previous_*`.
                        item["previous_skill_version"] = item["skill_version"].clone();
                        item["previous_status"] = item["status"].clone();
                        item["skill_version"] = serde_json::json!(BINARY_VERSION);
                        item["status"] = serde_json::json!(SkillStatus::Current.as_str());
                    }
                    item
                })
                .collect();
            crate::cli::output::write_json_success(&serde_json::json!({
                "binary_version": BINARY_VERSION,
                "updated": updated.len(),
                "installs": items,
            }))?;
        }
        _ => print!("{}", render_update_report(&installs, &updated, BINARY_VERSION, dir)),
    }
    Ok(())
}

/// Message for a scan that found no install.
fn no_install_message(dir: Option<&Path>) -> String {
    match dir {
        Some(dir) => format!(
            "No codemark skill installed in {}. Install one with: codemark install-skill --dir <dir>\n",
            dir.display()
        ),
        None => "No codemark skill installed. Install one with: codemark install-skill --agent <agent> --scope <scope> (or --dir <dir> for a custom location)\n".to_string(),
    }
}

/// Human-readable `--update` report. `updated` holds the installs that were
/// rewritten to `binary`; a stale install missing from it changed between the
/// scan and the update.
fn render_update_report(
    installs: &[SkillInstall],
    updated: &[PathBuf],
    binary: &str,
    dir: Option<&Path>,
) -> String {
    use std::fmt::Write as _;
    if installs.is_empty() {
        return no_install_message(dir);
    }
    let mut out = String::new();
    for i in installs {
        let label = i.target.label();
        let shown = i.version.as_deref().unwrap_or("unknown");
        let line = match i.status {
            SkillStatus::Mismatch | SkillStatus::Unversioned if updated.contains(&i.path) => {
                format!("updated   {label}: skill {shown} -> {binary}")
            }
            SkillStatus::Mismatch | SkillStatus::Unversioned => {
                format!("skipped   {label}: changed since the scan (pinned or refreshed meanwhile)")
            }
            SkillStatus::Current => format!("ok        {label}: skill {shown} already current"),
            SkillStatus::Pinned => {
                format!("pinned    {label}: kept skill {shown} (installed with --version)")
            }
            SkillStatus::Dev => {
                format!("dev       {label}: skill {shown} (development build, left alone)")
            }
        };
        let _ = writeln!(out, "{line}\n          {}", i.path.display());
    }
    out
}

/// Human-readable `--check` report. `dir` is the `--dir` that was checked.
fn render_check_report(installs: &[SkillInstall], binary: &str, dir: Option<&Path>) -> String {
    use std::fmt::Write as _;
    if installs.is_empty() {
        return no_install_message(dir);
    }
    let mut out = String::new();
    for i in installs {
        let label = i.target.label();
        let shown = i.version.as_deref().unwrap_or("unknown");
        match i.status {
            SkillStatus::Current => {
                let _ = writeln!(out, "ok        {label}: skill {shown} matches codemark {binary}");
            }
            SkillStatus::Dev => {
                let _ = writeln!(
                    out,
                    "dev       {label}: skill {shown}, codemark {binary} (development build, not compared)"
                );
            }
            SkillStatus::Pinned => {
                let _ = writeln!(
                    out,
                    "pinned    {label}: skill {shown} was installed with --version on purpose (codemark {binary}); --update leaves it alone"
                );
            }
            SkillStatus::Mismatch | SkillStatus::Unversioned => {
                let summary = if i.status == SkillStatus::Unversioned {
                    format!(
                        "unversioned {label}: your codemark skill's version is unknown (it predates version pinning) and may not match the codemark binary ({binary})"
                    )
                } else {
                    format!(
                        "mismatch  {label}: your codemark skill ({shown}) doesn't match the codemark binary ({binary})"
                    )
                };
                let command = i.update_command();
                let _ = write!(out, "{summary}. Run: {command}");
                if let InstallTarget::Dir(dir) = &i.target
                    && command.contains(DIR_PLACEHOLDER)
                {
                    let _ = write!(out, " (with {DIR_PLACEHOLDER} = {})", dir.display());
                }
                let _ = writeln!(out);
            }
        }
        let _ = writeln!(out, "          {}", i.path.display());
    }
    out
}

fn agent_name(agent: SkillAgent) -> &'static str {
    match agent {
        SkillAgent::Claude => "claude",
        SkillAgent::Copilot => "copilot",
        SkillAgent::Agents => "agents",
        SkillAgent::Gemini => "gemini",
    }
}

fn scope_name(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::User => "user",
        SkillScope::Project => "project",
    }
}

/// Resolve the skills *root* directory (the parent that will contain the
/// `codemark/` skill folder) for a given agent and scope.
fn skill_install_root(agent: SkillAgent, scope: SkillScope) -> Result<PathBuf> {
    match scope {
        SkillScope::User => {
            let claude_config = claude_config_dir();
            let home = if claude_config.is_some() && agent == SkillAgent::Claude {
                None
            } else {
                Some(home_dir()?)
            };
            user_skills_root(agent, home.as_deref(), claude_config.as_deref())
                .ok_or_else(|| Error::Operation("could not determine home directory".to_string()))
        }
        SkillScope::Project => Ok(current_dir()?.join(skills_rel_dir(agent, scope))),
    }
}

/// User-scope skills root for `agent`. Claude Code reads its config (skills
/// included) from `CLAUDE_CONFIG_DIR` when set — sandboxes such as
/// agent-sandbox.nix rely on it — so that wins over `~/.claude`.
fn user_skills_root(
    agent: SkillAgent,
    home: Option<&Path>,
    claude_config: Option<&Path>,
) -> Option<PathBuf> {
    match (agent, claude_config) {
        (SkillAgent::Claude, Some(config)) => Some(config.join("skills")),
        _ => home.map(|h| h.join(skills_rel_dir(agent, SkillScope::User))),
    }
}

/// `CLAUDE_CONFIG_DIR`, if set to a non-empty value, made absolute.
fn claude_config_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty())?;
    let dir = std::path::absolute(&raw).unwrap_or_else(|_| PathBuf::from(raw));
    tracing::debug!(target: "codemark::skill", dir = %dir.display(), "using CLAUDE_CONFIG_DIR");
    Some(dir)
}

/// Make a `--dir` argument absolute so reports and reinstall commands work
/// from any directory.
fn absolute_dir(dir: &Path) -> Result<PathBuf> {
    std::path::absolute(dir)
        .map_err(|e| Error::Input(format!("invalid --dir '{}': {e}", dir.display())))
}

/// Path of the skills root relative to the scope's base directory.
fn skills_rel_dir(agent: SkillAgent, scope: SkillScope) -> &'static str {
    match (agent, scope) {
        (SkillAgent::Claude, _) => ".claude/skills",
        (SkillAgent::Copilot, SkillScope::User) => ".copilot/skills",
        (SkillAgent::Copilot, SkillScope::Project) => ".github/skills",
        (SkillAgent::Agents, _) => ".agents/skills",
        (SkillAgent::Gemini, _) => ".gemini/skills",
    }
}

fn home_dir() -> Result<PathBuf> {
    codemark_core::config::home_dir()
        .ok_or_else(|| Error::Operation("could not determine home directory".to_string()))
}

fn current_dir() -> Result<PathBuf> {
    std::env::current_dir()
        .map_err(|e| Error::Operation(format!("could not determine current directory: {e}")))
}

/// Extract a zip archive into `dest`.
fn extract_skill_archive(bytes: &[u8], dest: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| Error::Operation(format!("failed to open skill archive: {e}")))?;
    archive
        .extract(dest)
        .map_err(|e| Error::Operation(format!("failed to extract skill archive: {e}")))?;
    Ok(())
}

/// Write a Gemini CLI custom command that delegates to the installed SKILL.md.
///
/// For project scope the SKILL.md reference is written as a path relative to the
/// commands file so the `.gemini/` directory stays portable when committed and
/// shared with teammates; for user scope an absolute path under the home
/// directory is fine and unambiguous.
/// The Gemini command file for a skills root (`<base>/.gemini/skills`):
/// `<base>/.gemini/commands/codemark.toml`.
fn gemini_command_path(skills_root: &Path) -> Option<PathBuf> {
    Some(skills_root.parent()?.join("commands").join(format!("{SKILL_NAME}.toml")))
}

fn write_gemini_shim(skills_root: &Path, scope: SkillScope) -> Result<()> {
    // skills_root is `<base>/.gemini/skills`; commands live in `<base>/.gemini/commands`.
    let Some(gemini_root) = skills_root.parent() else {
        return Ok(());
    };
    let commands_dir = gemini_root.join("commands");
    std::fs::create_dir_all(&commands_dir)
        .map_err(|e| Error::Operation(format!("failed to create Gemini commands dir: {e}")))?;

    // Commands live in `.gemini/commands` and the skill in `.gemini/skills/codemark`,
    // so the path from a command file to the skill is `../skills/<name>/SKILL.md`.
    let skill_ref = match scope {
        SkillScope::Project => format!("../skills/{SKILL_NAME}/SKILL.md"),
        SkillScope::User => skills_root.join(SKILL_NAME).join("SKILL.md").display().to_string(),
    };
    let toml = format!(
        "description = \"Manage structural code bookmarks with codemark\"\nprompt = \"\"\"\nFollow the instructions in the codemark skill at {skill_ref} to fulfill the user's request.\n\"\"\"\n"
    );
    let command_path = commands_dir.join(format!("{SKILL_NAME}.toml"));
    std::fs::write(&command_path, toml)
        .map_err(|e| Error::Operation(format!("failed to write Gemini command: {e}")))?;

    tracing::debug!(
        target: "codemark::skill",
        command = %command_path.display(),
        "wrote Gemini command shim"
    );
    Ok(())
}

/// Prompt the user to confirm overwriting an existing install.
///
/// In JSON mode or when stdin is not a TTY, refuse rather than block.
fn confirm_overwrite(mode: &OutputMode, target: &Path) -> Result<bool> {
    if matches!(mode, OutputMode::Json) || !io::stdin().is_terminal() {
        return Ok(false);
    }

    print!("Skill already installed at {}. Overwrite? [y/N] ", target.display());
    io::stdout().flush().ok();
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| Error::Operation(format!("failed to read confirmation: {e}")))?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Print a success message in the active output mode.
fn report_success(
    mode: &OutputMode,
    agent: Option<SkillAgent>,
    version: &str,
    pinned: bool,
    target: &Path,
) -> Result<()> {
    let agent_name = agent.map(agent_name);
    let for_agent = agent_name.map(|a| format!(" for {a}")).unwrap_or_default();
    let pin_note = if pinned {
        format!(" (pinned: codemark is {BINARY_VERSION}; --check and --update leave it alone)")
    } else {
        String::new()
    };

    match mode {
        OutputMode::Json => {
            crate::cli::output::write_json_success(&serde_json::json!({
                "message": format!("Installed codemark skill {version}{for_agent}{pin_note}"),
                "agent": agent_name,
                "version": version,
                "pinned": pinned,
                "path": target.display().to_string(),
            }))?;
        }
        _ => {
            println!(
                "Installed codemark skill {version}{for_agent} at {}{pin_note}",
                target.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_skill_install_root_paths() {
        // Project roots don't depend on CLAUDE_CONFIG_DIR, so they can go
        // through the env-reading resolver.
        let cwd = std::env::current_dir().unwrap();
        let project = [
            (SkillAgent::Claude, ".claude/skills"),
            (SkillAgent::Copilot, ".github/skills"),
            (SkillAgent::Agents, ".agents/skills"),
            (SkillAgent::Gemini, ".gemini/skills"),
        ];
        for (agent, rel) in project {
            assert_eq!(skill_install_root(agent, SkillScope::Project).unwrap(), cwd.join(rel));
        }

        let home = Path::new("/h");
        let user = [
            (SkillAgent::Claude, ".claude/skills"),
            (SkillAgent::Copilot, ".copilot/skills"),
            (SkillAgent::Agents, ".agents/skills"),
            (SkillAgent::Gemini, ".gemini/skills"),
        ];
        for (agent, rel) in user {
            assert_eq!(user_skills_root(agent, Some(home), None), Some(home.join(rel)));
        }
        assert_eq!(user_skills_root(SkillAgent::Claude, None, None), None);
    }

    #[test]
    fn test_user_skills_root_honors_claude_config_dir() {
        let home = Path::new("/h");
        let config = Path::new("/sandbox/claude");
        assert_eq!(
            user_skills_root(SkillAgent::Claude, Some(home), Some(config)),
            Some(config.join("skills"))
        );
        // No home needed when the config dir is known.
        assert_eq!(
            user_skills_root(SkillAgent::Claude, None, Some(config)),
            Some(config.join("skills"))
        );
        // Only Claude reads CLAUDE_CONFIG_DIR.
        assert_eq!(
            user_skills_root(SkillAgent::Agents, Some(home), Some(config)),
            Some(home.join(".agents/skills"))
        );
    }

    #[test]
    fn test_validate_version() {
        for ok in ["0.7.3", "1.2.3-rc.1", "v0.1.0", "2024_01", "1.0.0+build.5"] {
            assert!(validate_version(ok).is_ok(), "expected '{ok}' to be valid");
        }
        for bad in ["", "../etc", "0.7.3/foo", "1 2", "a;b", "tag?x=1"] {
            assert!(validate_version(bad).is_err(), "expected '{bad}' to be invalid");
        }
    }
    #[test]
    fn test_compare_versions() {
        assert_eq!(compare_versions(Some("0.8.0"), "0.8.0"), SkillStatus::Current);
        assert_eq!(compare_versions(Some("v0.8.0"), "0.8.0"), SkillStatus::Current);
        assert_eq!(compare_versions(Some("0.7.30"), "0.8.0"), SkillStatus::Mismatch);
        assert_eq!(compare_versions(Some("0.8.0"), "0.8.1"), SkillStatus::Mismatch);
        assert_eq!(compare_versions(None, "0.8.0"), SkillStatus::Unversioned);
        assert_eq!(compare_versions(Some("0.0.0-dev"), "0.8.0"), SkillStatus::Dev);
        assert_eq!(compare_versions(Some("0.8.0"), "0.9.0-dev"), SkillStatus::Dev);
        assert!(SkillStatus::Mismatch.needs_reinstall());
        assert!(SkillStatus::Unversioned.needs_reinstall());
        assert!(!SkillStatus::Current.needs_reinstall());
        assert!(!SkillStatus::Dev.needs_reinstall());
    }

    #[test]
    fn test_installed_version_prefers_version_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("SKILL.md"),
            "---\nname: codemark\nmetadata:\n  codemark-version: \"0.7.0\"\n---\n# body\n",
        )
        .unwrap();
        assert_eq!(installed_skill_version(dir.path()).as_deref(), Some("0.7.0"));

        std::fs::write(dir.path().join(VERSION_FILE), "0.8.0\n").unwrap();
        assert_eq!(installed_skill_version(dir.path()).as_deref(), Some("0.8.0"));
    }

    #[test]
    fn test_frontmatter_version_ignores_body() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("SKILL.md"),
            "---\nname: codemark\n---\ncodemark-version: 1.2.3\n",
        )
        .unwrap();
        assert_eq!(installed_skill_version(dir.path()), None);
    }

    #[test]
    fn test_repo_skill_carries_dev_placeholder() {
        // The release workflow rewrites this placeholder; keep both markers in sync.
        let skill = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extras/skills/codemark");
        assert_eq!(read_version_file(&skill).as_deref(), Some("0.0.0-dev"));
        assert_eq!(read_frontmatter_version(&skill).as_deref(), Some("0.0.0-dev"));
    }

    #[test]
    fn test_record_installed_version_pins_unmarked_archive() {
        // Archives published before release stamping carry no VERSION file.
        let dir = tempfile::tempdir().unwrap();
        record_installed_version(dir.path(), "0.7.30").unwrap();
        assert_eq!(read_version_file(dir.path()).as_deref(), Some("0.7.30"));
    }

    #[test]
    fn test_render_check_report() {
        let installs = vec![
            SkillInstall {
                target: InstallTarget::Agent { agent: SkillAgent::Claude, scope: SkillScope::User },
                path: PathBuf::from("/h/.claude/skills/codemark"),
                version: Some("0.7.30".into()),
                status: SkillStatus::Mismatch,
                gemini_aliases: Vec::new(),
            },
            SkillInstall {
                target: InstallTarget::Agent {
                    agent: SkillAgent::Copilot,
                    scope: SkillScope::Project,
                },
                path: PathBuf::from("/p/.github/skills/codemark"),
                version: Some("0.8.0".into()),
                status: SkillStatus::Current,
                gemini_aliases: Vec::new(),
            },
        ];
        let out = render_check_report(&installs, "0.8.0", None);
        assert!(out.contains(
            "your codemark skill (0.7.30) doesn't match the codemark binary (0.8.0). Run: codemark install-skill --update --agent claude --scope user"
        ));
        assert!(out.contains("ok        copilot (project): skill 0.8.0 matches codemark 0.8.0"));

        let unversioned = [SkillInstall {
            target: InstallTarget::Agent { agent: SkillAgent::Agents, scope: SkillScope::User },
            path: PathBuf::from("/h/.agents/skills/codemark"),
            version: None,
            status: SkillStatus::Unversioned,
            gemini_aliases: Vec::new(),
        }];
        let out = render_check_report(&unversioned, "0.8.0", None);
        assert!(
            out.starts_with("unversioned agents (user): your codemark skill's version is unknown")
        );
        assert!(!out.contains("mismatch"));
        assert!(out.contains("Run: codemark install-skill --update --agent agents --scope user"));
        assert!(render_check_report(&[], "0.8.0", None).starts_with("No codemark skill installed"));
    }
    fn install_skill_at(skills_root: &Path, version: Option<&str>) {
        let dir = skills_root.join(SKILL_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: codemark\n---\n").unwrap();
        if let Some(v) = version {
            std::fs::write(dir.join(VERSION_FILE), v).unwrap();
        }
    }

    #[test]
    fn test_scan_finds_project_install_above_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let sub = repo.join("src/deep");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        install_skill_at(&repo.join(".claude/skills"), Some("0.7.30"));
        install_skill_at(&home.join(".agents/skills"), None);

        let found = scan_installs(None, None, "0.8.0", Some(&home), Some(&sub), None);
        assert_eq!(found.len(), 2);

        let project = found.iter().find(|i| i.target.scope() == Some(SkillScope::Project)).unwrap();
        assert_eq!(project.target.agent(), Some(SkillAgent::Claude));
        assert_eq!(project.status, SkillStatus::Mismatch);
        // `--update` searches up to the repo root, so it runs from anywhere below.
        assert_eq!(
            project.update_command(),
            "codemark install-skill --update --agent claude --scope project"
        );
        assert_eq!(project.path, repo.join(".claude/skills").join(SKILL_NAME));

        let user = found.iter().find(|i| i.target.scope() == Some(SkillScope::User)).unwrap();
        assert_eq!(user.status, SkillStatus::Unversioned);
        assert_eq!(
            user.update_command(),
            "codemark install-skill --update --agent agents --scope user"
        );

        // Filters narrow the scan.
        assert!(
            scan_installs(Some(SkillAgent::Gemini), None, "0.8.0", Some(&home), Some(&sub), None)
                .is_empty()
        );
        assert_eq!(
            scan_installs(None, Some(SkillScope::User), "0.8.0", Some(&home), None, None).len(),
            1
        );
    }

    #[test]
    fn test_scan_stops_at_repo_root_and_dedupes_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let repo = home.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        install_skill_at(&home.join(".claude/skills"), Some("0.8.0"));

        // The install above the repo root belongs to the user scope only.
        let found = scan_installs(None, None, "0.8.0", Some(&home), Some(&repo), None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target.scope(), Some(SkillScope::User));

        // Run from $HOME: user and project roots coincide, reported once.
        let found = scan_installs(None, None, "0.8.0", Some(&home), Some(&home), None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].status, SkillStatus::Current);
    }

    #[test]
    fn test_scan_uses_claude_config_dir_for_user_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config = tmp.path().join("mounted-claude");
        install_skill_at(&home.join(".claude/skills"), Some("0.8.0"));
        install_skill_at(&config.join("skills"), Some("0.7.30"));

        // With CLAUDE_CONFIG_DIR set, Claude ignores ~/.claude, and so does the scan.
        let found = scan_installs(
            Some(SkillAgent::Claude),
            Some(SkillScope::User),
            "0.8.0",
            Some(&home),
            None,
            Some(&config),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, config.join("skills").join(SKILL_NAME));
        assert_eq!(found[0].status, SkillStatus::Mismatch);
        // The reinstall command resolves the same root from the same env.
        assert_eq!(
            found[0].update_command(),
            "codemark install-skill --update --agent claude --scope user"
        );

        // Without a home, the config dir alone still works.
        let found = scan_installs(
            Some(SkillAgent::Claude),
            Some(SkillScope::User),
            "0.8.0",
            None,
            None,
            Some(&config),
        );
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn test_scan_dir_reports_dir_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("my skills");
        assert!(scan_dir(&root, "0.8.0").is_empty());
        assert!(
            render_check_report(&[], "0.8.0", Some(&root))
                .starts_with(&format!("No codemark skill installed in {}", root.display()))
        );

        install_skill_at(&root, Some("0.7.30"));
        let found = scan_dir(&root, "0.8.0");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target, InstallTarget::Dir(root.clone()));
        assert_eq!(found[0].status, SkillStatus::Mismatch);
        // A path with a space would need shell-specific quoting.
        assert_eq!(found[0].update_command(), "codemark install-skill --update --dir <DIR>");
        let out = render_check_report(&found, "0.8.0", Some(&root));
        assert!(out.starts_with("mismatch  dir: your codemark skill (0.7.30)"), "{out}");
        assert!(out.contains(&format!("--dir <DIR> (with <DIR> = {})", root.display())), "{out}");

        let plain = InstallTarget::Dir(PathBuf::from("/sandbox/claude/skills"));
        let install = SkillInstall {
            target: plain,
            path: PathBuf::from("/sandbox/claude/skills/codemark"),
            version: None,
            status: SkillStatus::Unversioned,
            gemini_aliases: Vec::new(),
        };
        assert_eq!(
            install.update_command(),
            "codemark install-skill --update --dir /sandbox/claude/skills"
        );
        assert!(!render_check_report(&[install], "0.8.0", None).contains("<DIR>"));
    }

    #[test]
    fn test_user_scan_needs_home() {
        // Claude alone under CLAUDE_CONFIG_DIR is the only home-free user scan.
        assert!(!user_scan_needs_home(Some(SkillAgent::Claude), None, true));
        assert!(user_scan_needs_home(Some(SkillAgent::Claude), None, false));
        // The override is Claude's only: other agents still need home.
        assert!(user_scan_needs_home(Some(SkillAgent::Copilot), Some(SkillScope::User), true));
        assert!(user_scan_needs_home(None, None, true));
        // Project-only scans never need home.
        assert!(!user_scan_needs_home(None, Some(SkillScope::Project), false));
    }

    #[test]
    fn test_shell_safe_path() {
        assert!(shell_safe_path(Path::new("/a/b-c_d.e/skills")).is_some());
        assert_eq!(shell_safe_path(Path::new("C:\\Users\\me")), None);
        for bad in [
            "/home/o'connor/skills",
            "/a b/skills",
            "/a/$HOME",
            "/a/`x`",
            "/a/b;c",
            "~/s",
            "/a/b,c",
            "/a/@b",
        ] {
            assert_eq!(shell_safe_path(Path::new(bad)), None, "{bad}");
        }
    }

    #[test]
    fn test_record_installed_version_rejects_conflicting_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(VERSION_FILE), "0.7.30\n").unwrap();
        assert!(record_installed_version(dir.path(), "0.8.0").is_err());
        assert_eq!(read_version_file(dir.path()).as_deref(), Some("0.7.30"));

        // Matching (modulo `v`) and dev-placeholder markers are accepted.
        assert!(record_installed_version(dir.path(), "v0.7.30").is_ok());
        std::fs::write(dir.path().join(VERSION_FILE), "0.0.0-dev\n").unwrap();
        record_installed_version(dir.path(), "0.8.0").unwrap();
        assert_eq!(read_version_file(dir.path()).as_deref(), Some("0.8.0"));
    }

    #[test]
    fn test_embedded_skill_matches_source_dir() {
        // Every file in extras/skills/codemark (except VERSION, which is
        // written from the binary's version) must be embedded, and vice versa.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extras/skills/codemark");
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, root, out);
                } else {
                    let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    out.push(rel);
                }
            }
        }
        let mut on_disk = Vec::new();
        walk(&root, &root, &mut on_disk);
        on_disk.retain(|r| r != VERSION_FILE);
        on_disk.sort();
        let mut embedded: Vec<_> = EMBEDDED_SKILL.iter().map(|(r, _)| r.to_string()).collect();
        embedded.sort();
        assert_eq!(embedded, on_disk, "update EMBEDDED_SKILL to match extras/skills/codemark");
    }

    #[test]
    fn test_stage_embedded_stamps_binary_version() {
        let tmp = tempfile::tempdir().unwrap();
        let skill = stage_embedded(tmp.path()).unwrap();
        assert_eq!(read_version_file(&skill).as_deref(), Some(BINARY_VERSION));
        assert_eq!(read_frontmatter_version(&skill).as_deref(), Some(BINARY_VERSION));
        let md = std::fs::read_to_string(skill.join("SKILL.md")).unwrap();
        assert!(!md.contains(DEV_PLACEHOLDER));
        assert!(skill.join("queries/rust.md").is_file());
        assert!(!skill.join(PIN_FILE).exists());
        assert_eq!(classify_install(&skill, BINARY_VERSION).1, SkillStatus::Current);
    }

    #[test]
    fn test_install_staged_replaces_existing_install() {
        let tmp = tempfile::tempdir().unwrap();
        install_skill_at(tmp.path(), Some("0.1.0"));
        std::fs::write(tmp.path().join(SKILL_NAME).join("stale.md"), "old").unwrap();

        let target = install_staged(&tmp.path().join(SKILL_NAME), stage_embedded).unwrap();
        assert_eq!(read_version_file(&target).as_deref(), Some(BINARY_VERSION));
        assert!(!target.join("stale.md").exists());
        // No staging or backup dirs are left behind.
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [SKILL_NAME]);

        // A failed stage leaves the existing install untouched.
        let err =
            install_staged(&tmp.path().join(SKILL_NAME), |_| Err(Error::Operation("boom".into())));
        assert!(err.is_err());
        assert_eq!(read_version_file(&target).as_deref(), Some(BINARY_VERSION));
    }

    #[cfg(unix)]
    #[test]
    fn test_install_staged_updates_symlinked_skill_at_destination() {
        // `.claude/skills/codemark` -> `.agents/skills/codemark`: one shared skill.
        let tmp = tempfile::tempdir().unwrap();
        let agents = tmp.path().join(".agents/skills");
        let claude = tmp.path().join(".claude/skills");
        install_skill_at(&agents, Some("0.1.0"));
        std::fs::create_dir_all(&claude).unwrap();
        std::os::unix::fs::symlink(agents.join(SKILL_NAME), claude.join(SKILL_NAME)).unwrap();

        // The scan dedupes them into one stale install (the Claude path)...
        let found =
            scan_installs(None, Some(SkillScope::User), "0.2.0", Some(tmp.path()), None, None);
        assert_eq!(found.len(), 1);

        // ...and updating it refreshes the shared folder, keeping the link.
        install_staged(&found[0].path, stage_embedded).unwrap();
        assert!(claude.join(SKILL_NAME).symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(read_version_file(&agents.join(SKILL_NAME)).as_deref(), Some(BINARY_VERSION));
        assert_eq!(read_version_file(&claude.join(SKILL_NAME)).as_deref(), Some(BINARY_VERSION));
    }

    #[test]
    fn test_update_rewrites_stale_skill_and_missing_gemini_command() {
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join(".gemini/skills");
        install_skill_at(&skills, Some("0.0.1"));
        let installs = scan_installs(
            Some(SkillAgent::Gemini),
            Some(SkillScope::User),
            BINARY_VERSION,
            Some(tmp.path()),
            None,
            None,
        );
        assert_eq!(installs[0].status, SkillStatus::Mismatch);

        handle_update(&OutputMode::Line, installs, None).unwrap();
        let skill = skills.join(SKILL_NAME);
        assert_eq!(classify_install(&skill, BINARY_VERSION).1, SkillStatus::Current);
        assert!(gemini_command_path(&skills).unwrap().is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_update_restores_gemini_command_for_shared_skill() {
        // `.gemini/skills/codemark` -> `.claude/skills/codemark`, no command file.
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join(".claude/skills");
        let gemini = tmp.path().join(".gemini/skills");
        install_skill_at(&claude, Some(BINARY_VERSION));
        std::fs::create_dir_all(&gemini).unwrap();
        std::os::unix::fs::symlink(claude.join(SKILL_NAME), gemini.join(SKILL_NAME)).unwrap();

        let installs = scan_installs(
            None,
            Some(SkillScope::User),
            BINARY_VERSION,
            Some(tmp.path()),
            None,
            None,
        );
        assert_eq!(installs.len(), 1);
        assert_eq!(installs[0].target.agent(), Some(SkillAgent::Claude));
        assert_eq!(installs[0].gemini_aliases, [(gemini.clone(), SkillScope::User)]);

        handle_update(&OutputMode::Line, installs, None).unwrap();
        assert!(gemini_command_path(&gemini).unwrap().is_file());
    }

    #[test]
    fn test_update_skips_install_pinned_after_the_scan() {
        let tmp = tempfile::tempdir().unwrap();
        install_skill_at(tmp.path(), Some("0.0.1"));
        let installs = scan_dir(tmp.path(), BINARY_VERSION);
        assert_eq!(installs[0].status, SkillStatus::Mismatch);

        // An explicit `--version 0.0.1` lands between the scan and the swap.
        let skill = tmp.path().join(SKILL_NAME);
        pin_skill(&skill, "0.0.1").unwrap();
        handle_update(&OutputMode::Line, installs, None).unwrap();
        assert_eq!(read_version_file(&skill).as_deref(), Some("0.0.1"));
        assert!(skill.join(PIN_FILE).is_file());
    }

    #[test]
    fn test_pinned_install_is_not_stale() {
        let tmp = tempfile::tempdir().unwrap();
        install_skill_at(tmp.path(), Some("0.7.30"));
        let skill = tmp.path().join(SKILL_NAME);
        assert_eq!(classify_install(&skill, "0.8.0").1, SkillStatus::Mismatch);

        pin_skill(&skill, "0.7.30").unwrap();
        let found = scan_dir(tmp.path(), "0.8.0");
        assert_eq!(found[0].status, SkillStatus::Pinned);
        assert!(!found[0].status.needs_reinstall());
        assert!(
            render_check_report(&found, "0.8.0", None).starts_with("pinned    dir: skill 0.7.30")
        );
        let md = std::fs::read_to_string(skill.join("SKILL.md")).unwrap();
        assert!(md.contains("> **Pinned:** this skill was installed for codemark 0.7.30"));

        // A pin for a different version than the install's doesn't count.
        std::fs::write(skill.join(VERSION_FILE), "0.6.0\n").unwrap();
        assert_eq!(classify_install(&skill, "0.8.0").1, SkillStatus::Mismatch);
    }

    #[test]
    fn test_with_pin_note_placement() {
        let note = "> **Pinned:** this skill was installed for codemark 0.9.0";
        let md = "---\nname: codemark\n---\n# Codemark\n\n## Version Check (run once)\n\nRun it.\n";
        let out = with_pin_note(md, "0.9.0");
        let heading = out.find("## Version Check").unwrap();
        let pin = out.find(note).unwrap();
        assert!(pin > heading && pin < out.find("Run it.").unwrap(), "{out}");

        // No heading: right after the frontmatter, which stays first.
        let out = with_pin_note("---\nname: codemark\n---\n# Codemark\n", "0.9.0");
        assert!(out.starts_with("---\nname: codemark\n---\n\n> **Pinned:**"), "{out}");

        // No frontmatter either: at the top.
        assert!(with_pin_note("# Codemark\n", "0.9.0").starts_with(note));
    }

    #[test]
    fn test_render_update_report() {
        let installs = [
            SkillInstall {
                target: InstallTarget::Agent { agent: SkillAgent::Claude, scope: SkillScope::User },
                path: PathBuf::from("/h/.claude/skills/codemark"),
                version: Some("0.7.30".into()),
                status: SkillStatus::Mismatch,
                gemini_aliases: Vec::new(),
            },
            SkillInstall {
                target: InstallTarget::Dir(PathBuf::from("/s")),
                path: PathBuf::from("/s/codemark"),
                version: Some("0.7.0".into()),
                status: SkillStatus::Pinned,
                gemini_aliases: Vec::new(),
            },
        ];
        let updated = [PathBuf::from("/h/.claude/skills/codemark")];
        let out = render_update_report(&installs, &updated, "0.8.0", None);
        assert!(out.contains("updated   claude (user): skill 0.7.30 -> 0.8.0"), "{out}");
        assert!(out.contains("pinned    dir: kept skill 0.7.0"), "{out}");

        // A stale install that wasn't rewritten changed after the scan.
        let out = render_update_report(&installs, &[], "0.8.0", None);
        assert!(out.contains("skipped   claude (user): changed since the scan"), "{out}");
    }
}
