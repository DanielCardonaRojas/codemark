use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::embeddings::config::DistanceMetric;

/// Returns the global config directory.
///
/// Platform-specific locations:
/// - All platforms: `$XDG_CONFIG_HOME/codemark` if XDG_CONFIG_HOME is set
/// - macOS fallback: `~/Library/Application Support/codemark`
/// - Linux fallback: `~/.config/codemark` (XDG standard)
/// - Windows fallback: `%APPDATA%\codemark`
///
/// This is where the global `config.toml` file is stored.
pub fn global_config_dir() -> Option<PathBuf> {
    // Check XDG_CONFIG_HOME first (respects user preference on all platforms)
    if let Ok(xdg_config) = std::env::var("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg_config).join("codemark");
        return Some(path);
    }

    // Use BaseDirs to avoid doubling the app name (ProjectDirs::from("", "codemark", "codemark")
    // would create "codemark-codemark" on macOS and "codemark\codemark" on Windows)
    directories::BaseDirs::new().map(|dirs| dirs.config_dir().join("codemark"))
}

/// Returns the global data directory for persistent app-managed state.
///
/// Resolved in order:
/// 1. `$CODEMARK_DATA_DIR` environment variable
/// 2. `$XDG_DATA_HOME/codemark`
/// 3. `~/.local/share/codemark` (all platforms)
///
/// This is where the registry database and other mutable state files are stored,
/// separate from user-editable config.
pub fn global_data_dir() -> Option<PathBuf> {
    // Check environment variable first
    if let Ok(env_dir) = std::env::var("CODEMARK_DATA_DIR") {
        return Some(PathBuf::from(env_dir));
    }

    // Check XDG_DATA_HOME (respects user preference on all platforms)
    if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
        return Some(PathBuf::from(xdg_data).join("codemark"));
    }

    // Hardcode ~/.local/share/codemark on all platforms.
    // The `directories` crate maps data_dir to ~/Library/Application Support on
    // macOS, which is the same as config_dir — defeating the separation we want.
    directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".local/share/codemark"))
}

/// Returns the current user's home directory.
///
/// Used by features that install user-scoped files outside codemark's own
/// data/config dirs (e.g. agent skill directories like `~/.claude/skills`).
pub fn home_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
}

/// Returns the global models cache directory.
///
/// Platform-specific locations:
/// - macOS: `~/Library/Caches/codemark`
/// - Linux: `~/.cache/codemark` (XDG standard)
/// - Windows: `%LOCALAPPDATA%\codemark\cache`
///
/// Can be overridden by the `CODMARK_MODELS_DIR` environment variable.
pub fn global_models_dir() -> Option<PathBuf> {
    // Check environment variable first
    if let Ok(env_dir) = std::env::var("CODMARK_MODELS_DIR") {
        return Some(PathBuf::from(env_dir));
    }

    // Use BaseDirs to avoid doubling the app name
    directories::BaseDirs::new().map(|dirs| dirs.cache_dir().join("codemark").join("models"))
}

/// Returns the global grammars cache directory.
///
/// Platform-specific locations:
/// - macOS: `~/Library/Caches/codemark/grammars`
/// - Linux: `~/.cache/codemark/grammars` (XDG standard)
/// - Windows: `%LOCALAPPDATA%\codemark\grammars`
///
/// Sits alongside `models/` — both are downloaded binaries, not user config.
/// Can be overridden by the `CODEMARK_GRAMMARS_DIR` environment variable.
pub fn global_grammars_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("CODEMARK_GRAMMARS_DIR") {
        return Some(PathBuf::from(env_dir));
    }
    directories::BaseDirs::new().map(|dirs| dirs.cache_dir().join("codemark").join("grammars"))
}

/// Application configuration.
///
/// Loaded from multiple sources with per-repo override:
/// 1. Global config: `~/.config/codemark/config.toml` (XDG standard)
/// 2. Local override (optional): `.codemark/config.toml` (repo-specific)
///
/// Local config values override global ones.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub health: HealthConfig,
    #[serde(default)]
    pub semantic: SemanticConfig,
    #[serde(default)]
    pub open: OpenConfig,
    #[serde(default)]
    pub databases: DatabasesConfig,
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub codetours: CodetoursConfig,
    #[serde(default)]
    pub publish: PublishConfig,
    #[serde(default)]
    pub tui: TuiConfig,
    #[serde(default)]
    pub grammars: GrammarsConfig,
}

/// The default grammar-profile registry.
///
/// Profiles only — the registry ships curated `manifest.json` files, never
/// `.wasm` binaries, so there is no ABI build pipeline or grammar licensing to
/// host. Users still build the grammar themselves.
pub const DEFAULT_GRAMMAR_REGISTRY: &str =
    "https://raw.githubusercontent.com/DanielCardonaRojas/codemark-grammars/main";

/// How long a cached registry index stays fresh.
const DEFAULT_INDEX_TTL_SECS: u64 = 60 * 60 * 24;

/// Grammar registry configuration.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct GrammarsConfig {
    /// Base URL of the grammar-profile registry. Point this at a fork, an
    /// internal mirror, or a `file://` path for air-gapped use.
    ///
    /// Resolution order: `CODEMARK_GRAMMAR_REGISTRY` → this setting →
    /// [`DEFAULT_GRAMMAR_REGISTRY`]. Use [`Self::registry_url`].
    pub registry_url: Option<String>,

    /// Seconds a cached registry index is considered fresh. Use
    /// [`Self::index_ttl`].
    pub index_ttl_secs: Option<u64>,
}

impl GrammarsConfig {
    /// The registry base URL, env var winning over config so a one-off run can
    /// retarget without editing a file (matching `CODEMARK_GRAMMARS_DIR`).
    ///
    /// The trailing slash is trimmed so callers can join paths uniformly.
    pub fn registry_url(&self) -> String {
        let raw = std::env::var("CODEMARK_GRAMMAR_REGISTRY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.registry_url.clone())
            .unwrap_or_else(|| DEFAULT_GRAMMAR_REGISTRY.to_string());
        raw.trim_end_matches('/').to_string()
    }

    /// How long a cached index stays fresh (default: 24h).
    pub fn index_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.index_ttl_secs.unwrap_or(DEFAULT_INDEX_TTL_SECS))
    }
}

/// Terminal UI configuration.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct TuiConfig {
    /// Name of the syntax-highlighting theme for the TUI code preview.
    ///
    /// Resolved against bundled themes and user `.tmTheme` files in
    /// `~/.config/codemark/themes`. When unset, the TUI uses its built-in
    /// fallback theme.
    pub theme: Option<String>,

    /// Left-to-right order of the Content panel tabs.
    ///
    /// Accepts the names `bookmarks`, `collections` and `tours`
    /// (case-insensitive); the first entry becomes the tab selected at startup.
    /// Names may be partially listed — any tab left out keeps its relative
    /// position after the ones named. Unknown names are ignored.
    ///
    /// When unset, the TUI keeps the historical `Bookmarks, Collections, Tours`
    /// order so an existing config file never changes layout on upgrade. The
    /// shipped default config sets `["collections", "bookmarks", "tours"]`, so
    /// fresh installs open on Collections. See [`ContentTabName`].
    pub content_tab_order: Option<Vec<String>>,

    /// Pane arrangement: `"auto"` (default), `"portrait"` or `"landscape"`.
    ///
    /// Landscape puts the lists column beside the preview column; portrait
    /// stacks the lists above the preview and squashes every unfocused
    /// section to a one-line title bar, for narrow terminal splits. `auto`
    /// picks portrait when the terminal is narrower than 100 columns and at
    /// least 24 rows tall. Unknown values fall back to `auto`.
    pub layout: Option<String>,

    /// Extra glob patterns for files bookmark creation mode (`f`) never
    /// lists, added to its built-in list (images, fonts, archives, lockfiles
    /// and the like). gitignore-style: a pattern without a `/` matches at any
    /// depth (`*.snap`), one with a `/` from the repo root (`fixtures/**`).
    /// Matched case-insensitively. The global and the project config both
    /// add to the list.
    pub finder_exclude: Vec<String>,
}

/// A Content panel tab, used to configure tab order independently of the TUI.
///
/// Mirrors the TUI's `ContentTab` without depending on it, so the core crate
/// can parse and validate [`TuiConfig::content_tab_order`]. The variant order here is
/// the historical (pre-`content_tab_order`) layout, which is also the fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContentTabName {
    /// Individual code bookmarks.
    Bookmarks,
    /// Local collections of bookmarks.
    Collections,
    /// Published/imported tours.
    Tours,
}

impl ContentTabName {
    /// Every tab in the historical default order.
    pub const ALL: &'static [ContentTabName] =
        &[ContentTabName::Bookmarks, ContentTabName::Collections, ContentTabName::Tours];

    /// Parse a configured tab name.
    ///
    /// Case-insensitive, and tolerant of surrounding whitespace and `-`/`_`
    /// padding; the singular form is accepted too. Every tab name is a single
    /// word, so there are no internal separators to normalize. Returns `None`
    /// for anything else.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().trim_matches(['-', '_']).to_ascii_lowercase().as_str() {
            "bookmarks" | "bookmark" => Some(ContentTabName::Bookmarks),
            "collections" | "collection" => Some(ContentTabName::Collections),
            "tours" | "tour" => Some(ContentTabName::Tours),
            _ => None,
        }
    }

    /// The config name for this tab, as accepted by [`ContentTabName::parse`].
    pub fn name(self) -> &'static str {
        match self {
            ContentTabName::Bookmarks => "bookmarks",
            ContentTabName::Collections => "collections",
            ContentTabName::Tours => "tours",
        }
    }
}

impl TuiConfig {
    /// Resolve the configured Content panel tab order.
    ///
    /// Always returns every tab exactly once: configured names come first in
    /// the order given, then any tab the user didn't name, in historical order.
    /// Unknown and duplicate names are dropped. With no `content_tab_order` set this is
    /// [`ContentTabName::ALL`] — the historical layout — so an existing config file
    /// keeps its current layout after an upgrade.
    pub fn content_tab_order(&self) -> Vec<ContentTabName> {
        let Some(names) = self.content_tab_order.as_ref() else {
            return ContentTabName::ALL.to_vec();
        };

        let mut order: Vec<ContentTabName> = Vec::with_capacity(ContentTabName::ALL.len());
        for name in names {
            if let Some(tab) = ContentTabName::parse(name)
                && !order.contains(&tab)
            {
                order.push(tab);
            }
        }
        // Backfill anything unnamed so the result is always a full permutation.
        let missing: Vec<ContentTabName> =
            ContentTabName::ALL.iter().copied().filter(|tab| !order.contains(tab)).collect();
        order.extend(missing);
        order
    }
}

/// Publishing configuration.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct PublishConfig {
    /// Number of most frequent tags to auto-populate for a collection during publish.
    /// Default: 3
    pub autopopulate_collection_tags: Option<usize>,
}

impl PublishConfig {
    /// Get the number of tags to auto-populate (default: 3).
    pub fn autopopulate_tags_count(&self) -> usize {
        self.autopopulate_collection_tags.unwrap_or(3)
    }
}

/// Codetours configuration.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct CodetoursConfig {
    /// Name of the default server to use for publish/pull.
    pub default_server: Option<String>,
    /// List of configured Codetours servers.
    pub servers: Vec<CodetoursServerConfig>,
}

/// Configuration for a single Codetours server.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CodetoursServerConfig {
    /// Friendly name for the server.
    pub name: String,
    /// Base URL of the server.
    pub url: String,
    /// API token for authentication.
    pub token: Option<String>,
}

/// Semantic search configuration wrapper.
#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
#[derive(Default)]
pub struct SemanticConfig {
    /// Whether semantic search is enabled (Some = explicitly set, None = use default).
    /// Use `is_enabled()` to get the resolved value.
    pub enabled: Option<bool>,
    pub model: Option<String>,
    /// Directory for storing embedding models.
    /// If not set, uses the global cache directory.
    /// Can also be set via `CODMARK_MODELS_DIR` environment variable.
    pub models_dir: Option<String>,
    pub batch_size: Option<usize>,
    /// Distance metric for similarity search (l2, cosine, ip).
    pub distance_metric: Option<String>,
    /// Maximum distance for a match (None = no threshold).
    /// For l2/cosine: values <= threshold are matches.
    /// For ip (inner product): values >= threshold are matches.
    pub threshold: Option<f32>,
}

impl SemanticConfig {
    /// Get whether semantic search is enabled.
    /// Returns true if not explicitly set (default is enabled).
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Parse the distance metric from the string config.
    pub fn get_distance_metric(&self) -> DistanceMetric {
        self.distance_metric.as_ref().and_then(|s| s.parse().ok()).unwrap_or_default()
    }

    /// Resolved distance threshold for semantic search.
    ///
    /// Returns the explicitly-configured threshold, or — when unset — a default
    /// tuned to the configured distance metric's scale so that unrelated
    /// matches are filtered out (rather than returning the entire corpus
    /// ranked). The per-metric defaults are equivalent (~L2 1.3). To disable
    /// thresholding entirely, set a very large (L2/cosine) or very small (ip)
    /// threshold explicitly.
    pub fn effective_threshold(&self) -> Option<f32> {
        if let Some(t) = self.threshold {
            return Some(t);
        }
        Some(match self.get_distance_metric() {
            DistanceMetric::L2 => 1.3,
            DistanceMetric::Cosine => 0.85,
            DistanceMetric::InnerProduct => 0.15,
        })
    }

    /// Get the effective models directory.
    ///
    /// Returns the configured directory if set, otherwise the global cache.
    pub fn get_models_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.models_dir {
            // Expand ~ to home directory
            let expanded = shellexpand::tilde(dir);
            Some(PathBuf::from(expanded.as_ref()))
        } else {
            global_models_dir()
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
#[derive(Default)]
pub struct StorageConfig {
    /// Maximum resolution history entries to keep per bookmark.
    /// Older entries are pruned after each new resolution.
    /// Use `max_resolutions()` to get the resolved value (default: 20).
    pub max_resolutions_per_bookmark: Option<usize>,

    /// Default server URL for remote sync operations.
    /// This can be overridden per-repository in the global registry.
    pub server_url: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
#[derive(Default)]
pub struct HealthConfig {
    /// Days before a bookmark is considered stale if not re-resolved.
    /// Default: 30
    pub stale_after_days: Option<u32>,
    /// Days before stale bookmarks are auto-archived (used by `heal --auto-archive`).
    /// Use `auto_archive_days()` to get the resolved value (default: 7).
    pub auto_archive_after_days: Option<u32>,
    /// Maximum age in hours for cached collection health before a recompute is needed.
    /// Default: 24
    /// TODO: Implement freshness checking in web UI / list commands (Phase 12)
    pub read_max_age_hours: Option<u32>,
}

impl StorageConfig {
    /// Get the maximum resolutions per bookmark (default: 20).
    pub fn max_resolutions(&self) -> usize {
        self.max_resolutions_per_bookmark.unwrap_or(20)
    }
}

impl HealthConfig {
    /// Get the stale threshold in days (default: 30).
    pub fn stale_days(&self) -> u32 {
        self.stale_after_days.unwrap_or(30)
    }

    /// Get the auto-archive days threshold (default: 7).
    pub fn auto_archive_days(&self) -> u32 {
        self.auto_archive_after_days.unwrap_or(7)
    }
}

/// Additional database paths configuration for cross-repo queries.
///
/// This configuration is only supported in local config (`.codemark/config.toml`),
/// not in global config. Each repo defines its own related databases.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DatabasesConfig {
    /// Additional database paths for cross-repo queries.
    /// Paths are relative to the repo root containing `.codemark/config.toml`.
    /// Supports `~` expansion for home directory.
    pub additional: Vec<String>,
}

impl DatabasesConfig {
    /// Resolve additional database paths, expanding `~` and resolving relative paths.
    ///
    /// `repo_root` is the git repository root containing the `.codemark` directory.
    /// Relative paths are resolved from the repo root (not from `.codemark/`).
    pub fn resolve_additional_paths(&self, repo_root: &Path) -> Vec<PathBuf> {
        self.additional
            .iter()
            .map(|p| {
                let expanded = shellexpand::tilde(p);
                let path = PathBuf::from(expanded.as_ref());
                let resolved = if path.is_absolute() {
                    path
                } else {
                    // Relative to repo root (where .codemark/ lives)
                    repo_root.join(path)
                };
                // Normalize the path to resolve . and .. components
                normalize_path(&resolved)
            })
            .collect()
    }
}

/// Normalize a path by resolving . and .. components.
/// Unlike std::fs::canonicalize, this doesn't require the path to exist.
fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut result = PathBuf::new();
    let mut has_root = false;

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                // Prefix needs special handling - it's part of the path's structure
                // We need to reconstruct it properly
                let mut temp = PathBuf::new();
                temp.push(prefix.as_os_str());
                result = temp;
            }
            Component::RootDir => {
                if !has_root {
                    result.push(component);
                    has_root = true;
                }
            }
            Component::CurDir => {
                // Skip . components
            }
            Component::ParentDir => {
                // Pop if possible, but don't go above root
                if !result.pop() || !has_root {
                    // If we can't pop, we're at root - keep the ..
                    result.push(component);
                }
            }
            Component::Normal(normal) => result.push(normal),
        }
    }
    if result.as_os_str().is_empty() { PathBuf::from(".") } else { result }
}

/// Editor configuration for the `codemark open` command.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct OpenConfig {
    /// Default command template to use when no extension-specific override matches.
    /// Supports placeholders: {FILE}, {LINE_START}, {LINE_END}, {ID}
    pub default: Option<String>,
    /// Command template for opening a whole repository (the TUI's Repos tab `o`).
    /// Read from the global config only; a repo-local value is ignored.
    /// Placeholders: `{DIR}` (repo root), `{NAME}` (repo folder name). Runs with
    /// the repo root as its working directory. When unset, the TUI quits into
    /// `$SHELL` at the repo root.
    pub repo: Option<String>,
    /// Extension-specific command templates (e.g., "rs" -> "nvim +{LINE_START} {FILE}").
    pub extensions: HashMap<String, String>,
    /// Classification of editors by type (terminal vs GUI).
    pub editor_types: EditorTypesConfig,
}

/// Classification of editors by how they should be spawned.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct EditorTypesConfig {
    /// Terminal editors that take over the terminal and should be waited for.
    pub terminal: Vec<String>,
    /// GUI editors that spawn independently and return immediately.
    pub gui: Vec<String>,
}

impl EditorTypesConfig {
    /// Default terminal editors that should block.
    fn default_terminal() -> Vec<String> {
        vec![
            "vim".to_string(),
            "vi".to_string(),
            "nvim".to_string(),
            "neovim".to_string(),
            "emacs".to_string(),
            "nano".to_string(),
            "micro".to_string(),
            "less".to_string(),
            "helix".to_string(),
            "hx".to_string(),
        ]
    }

    /// Default GUI editors that should spawn in background.
    fn default_gui() -> Vec<String> {
        vec![
            "xed".to_string(),
            "code".to_string(),
            "code-insiders".to_string(),
            "idea".to_string(),
            "subl".to_string(),
            "sublime".to_string(),
            "typora".to_string(),
            "atom".to_string(),
            "bbedit".to_string(),
            "textmate".to_string(),
        ]
    }

    /// Check if an editor program name is a terminal editor (should wait).
    pub fn is_terminal_editor(&self, program_name: &str) -> bool {
        // Check configured terminal list
        if self.terminal.iter().any(|e| e == program_name) {
            return true;
        }
        // Check if it's in the default terminal list
        Self::default_terminal().iter().any(|e| e == program_name)
    }

    /// Check if an editor program name is a GUI editor (should spawn in background).
    pub fn is_gui_editor(&self, program_name: &str) -> bool {
        // Check configured GUI list
        if self.gui.iter().any(|e| e == program_name) {
            return true;
        }
        // Check if it's in the default GUI list
        Self::default_gui().iter().any(|e| e == program_name)
    }
}

/// A fully-resolved editor command ready to be spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorCommand {
    pub program: String,
    pub args: Vec<String>,
    pub should_wait: bool,
    /// Working directory to run the command in (`None` = inherit).
    pub cwd: Option<String>,
}

/// Replace `{FILE}`, `{LINE_START}`, `{LINE_END}`, and `{ID}` in `token` in a
/// single pass, so placeholder-like text inside an inserted value (e.g. a file
/// path containing `{ID}`) is kept verbatim rather than expanded again.
fn substitute_file_placeholders(
    token: &str,
    file_path: &str,
    line_start: &str,
    line_end: &str,
    bookmark_id: &str,
) -> String {
    let mut out = String::with_capacity(token.len());
    let mut rest = token;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        if let Some(after) = tail.strip_prefix("{FILE}") {
            out.push_str(file_path);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{LINE_START}") {
            out.push_str(line_start);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{LINE_END}") {
            out.push_str(line_end);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{ID}") {
            out.push_str(bookmark_id);
            rest = after;
        } else {
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Replace `{DIR}` and `{NAME}` in `token` in a single pass, so placeholder-like
/// text inside an inserted value (e.g. a repo path containing `{NAME}`) is kept
/// verbatim rather than expanded again.
fn substitute_repo_placeholders(token: &str, dir: &str, name: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut rest = token;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        if let Some(after) = tail.strip_prefix("{DIR}") {
            out.push_str(dir);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{NAME}") {
            out.push_str(name);
            rest = after;
        } else {
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// The user's interactive shell: `$SHELL` on Unix (falling back to `sh`),
/// `%COMSPEC%` on Windows (falling back to `cmd`).
fn default_shell() -> String {
    let (var, fallback) = if cfg!(windows) { ("COMSPEC", "cmd") } else { ("SHELL", "sh") };
    std::env::var(var).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| fallback.to_string())
}

impl OpenConfig {
    /// Look up the explicitly configured command template for `extension`,
    /// checking `[open.extensions]` first and then `[open] default`.
    ///
    /// Does not fall back to `$EDITOR` or `"vim"`.
    pub fn configured_template(&self, extension: &str) -> Option<&String> {
        (!extension.is_empty())
            .then(|| self.get_command_for_extension(extension))
            .flatten()
            .or(self.default.as_ref())
    }

    fn build_command_from_template(
        &self,
        template: &str,
        file_path: &str,
        line_start: usize,
        line_end: usize,
        bookmark_id: &str,
    ) -> Option<EditorCommand> {
        let line_start = line_start.to_string();
        let line_end = line_end.to_string();
        // Tokenize before substituting so a file path with spaces (such as
        // macOS's `~/Library/Application Support/codemark/config.toml`) or
        // backslashes stays a single argument.
        let tokens: Vec<String> = shlex::split(template)?
            .iter()
            .map(|token| {
                substitute_file_placeholders(token, file_path, &line_start, &line_end, bookmark_id)
            })
            .collect();
        let (program, args) = tokens.split_first()?;
        let program_name =
            std::path::Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or("");
        let should_wait = self.should_wait_for_editor(program_name);

        Some(EditorCommand {
            program: program.clone(),
            args: args.to_vec(),
            should_wait,
            cwd: None,
        })
    }

    /// Build a ready-to-spawn editor command using only configured `[open]`
    /// templates (`[open.extensions]` → `[open.default]`), without falling
    /// back to `$EDITOR` or `"vim"`.
    ///
    /// Returns `None` when neither an extension override nor `open.default` is
    /// configured, or if the template fails to tokenize or produces empty
    /// tokens. Callers such as the TUI Settings Configuration tab use `None`
    /// to fall back to the OS default handler (`open::that`).
    pub fn build_configured_editor_command(
        &self,
        file_path: &str,
        extension: &str,
        line_start: usize,
        line_end: usize,
        bookmark_id: &str,
    ) -> Option<EditorCommand> {
        let template = self.configured_template(extension)?;
        self.build_command_from_template(template, file_path, line_start, line_end, bookmark_id)
    }

    /// Build a ready-to-spawn editor command from a bookmark's file info.
    ///
    /// Returns `None` if the command template fails to tokenize or produces empty tokens.
    ///
    /// # Arguments
    /// - `file_path`: absolute path to the file
    /// - `extension`: file extension (without dot) for command lookup
    /// - `line_start`: 1-indexed start line
    /// - `line_end`: 1-indexed end line
    /// - `bookmark_id`: the bookmark ID (for `{ID}` substitution)
    pub fn build_editor_command(
        &self,
        file_path: &str,
        extension: &str,
        line_start: usize,
        line_end: usize,
        bookmark_id: &str,
    ) -> Option<EditorCommand> {
        // Select command template: extension lookup → default → $EDITOR fallback
        if let Some(template) = self.configured_template(extension) {
            return self.build_command_from_template(
                template,
                file_path,
                line_start,
                line_end,
                bookmark_id,
            );
        }
        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vim".to_string());
        let fallback = format!("{} {{FILE}}", editor);
        self.build_command_from_template(&fallback, file_path, line_start, line_end, bookmark_id)
    }

    /// Build a ready-to-spawn command that opens a repository directory.
    ///
    /// With a `repo` template, `{DIR}` becomes the repo root and `{NAME}` its
    /// folder name. Without one, the default is the user's shell (`$SHELL`,
    /// falling back to `sh`; `%COMSPEC%` on Windows), which the TUI runs at
    /// the repo root until it exits. Either way the command runs with the repo
    /// root as its working directory.
    ///
    /// Returns `None` if the template fails to tokenize or is empty.
    pub fn build_repo_command(&self, dir: &str) -> Option<EditorCommand> {
        let cwd = Some(dir.to_string());
        let Some(template) = &self.repo else {
            return Some(EditorCommand {
                program: default_shell(),
                args: Vec::new(),
                // A shell takes over the terminal: always wait for it.
                should_wait: true,
                cwd,
            });
        };

        let name = std::path::Path::new(dir).file_name().and_then(|n| n.to_str()).unwrap_or(dir);
        // Tokenize before substituting so a repo path with spaces stays a
        // single argument.
        let tokens: Vec<String> = shlex::split(template)?
            .iter()
            .map(|token| substitute_repo_placeholders(token, dir, name))
            .collect();
        let (program, args) = tokens.split_first()?;
        let program_name =
            std::path::Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or("");
        let should_wait = self.should_wait_for_editor(program_name);
        Some(EditorCommand { program: program.clone(), args: args.to_vec(), should_wait, cwd })
    }

    /// Get the command for a specific file extension.
    /// Returns None if no extension-specific command is configured.
    pub fn get_command_for_extension(&self, extension: &str) -> Option<&String> {
        // Try case-sensitive match first
        if let Some(cmd) = self.extensions.get(extension) {
            return Some(cmd);
        }
        // Try case-insensitive match
        let lower_ext = extension.to_lowercase();
        for (key, cmd) in &self.extensions {
            if key.to_lowercase() == lower_ext {
                return Some(cmd);
            }
        }
        None
    }

    /// Check if an editor program name should block (wait for completion).
    /// Defaults to true for unknown editors (safer default).
    pub fn should_wait_for_editor(&self, program_name: &str) -> bool {
        if self.editor_types.is_gui_editor(program_name) {
            return false;
        }
        // If it's a known terminal editor or unknown, wait for it
        self.editor_types.is_terminal_editor(program_name)
            || !self.editor_types.is_gui_editor(program_name)
    }
}

/// Identity configuration for user attribution.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct IdentityConfig {
    /// Override for git user.email.
    /// Can be set via `CODMARK_IDENTITY_EMAIL` environment variable.
    pub email: Option<String>,
    /// Override for git user.name.
    /// Can be set via `CODMARK_IDENTITY_NAME` environment variable.
    pub name: Option<String>,
    /// Force a specific identity string (overrides both).
    /// Can be set via `CODMARK_IDENTITY` environment variable.
    pub force: Option<String>,
}

impl Config {
    /// Load config from a `.codemark/config.toml` file. Returns defaults if the file doesn't exist.
    ///
    /// This loads a local (per-repo) config file only. For the full layered config
    /// (global + local override), use `Config::load_layered()`.
    #[allow(dead_code)]
    pub fn load(codemark_dir: &Path) -> Self {
        let path = codemark_dir.join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content).unwrap_or_else(|e| {
                eprintln!("codemark: warning: invalid config at {}: {e}", path.display());
                Config::default()
            }),
            Err(_) => Config::default(),
        }
    }

    /// Load layered config: global config merged with local (per-repo) override.
    ///
    /// Loading strategy:
    /// 1. Always load global config from `~/.config/codemark/config.toml` (if it exists)
    /// 2. Load local config from `.codemark/config.toml` (if it exists)
    /// 3. Merge them, with local values taking precedence
    ///
    /// This allows users to have global defaults while customizing per-repo settings.
    pub fn load_layered(codemark_dir: &Path) -> Self {
        // Start with global config
        let mut config = Self::load_global();

        // Merge with local config if it exists
        let local_path = codemark_dir.join("config.toml");
        if let Ok(content) = std::fs::read_to_string(&local_path) {
            if let Ok(local) = toml::from_str::<Config>(&content) {
                // Merge: local values override global ones
                config.merge(local);
            } else {
                eprintln!(
                    "codemark: warning: invalid local config at {}: using global config only",
                    local_path.display()
                );
            }
        }

        config
    }

    /// The `[tui] finder_exclude` patterns for a repo: the global config's,
    /// then those of the project config in `codemark_dir`. A config that is
    /// missing or doesn't parse adds none, silently: a TUI that owns the
    /// terminal calls this, and a warning on stderr would draw over it.
    pub fn finder_excludes(codemark_dir: &Path) -> Vec<String> {
        let read = |path: PathBuf| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|content| toml::from_str::<Config>(&content).ok())
                .map(|config| config.tui.finder_exclude)
                .unwrap_or_default()
        };
        let mut patterns =
            global_config_dir().map(|dir| read(dir.join("config.toml"))).unwrap_or_default();
        patterns.extend(read(codemark_dir.join("config.toml")));
        patterns
    }

    /// Load global config from `~/.config/codemark/config.toml`.
    /// Returns defaults if the file doesn't exist.
    pub fn load_global() -> Self {
        let Some(config_dir) = global_config_dir() else {
            return Config::default();
        };

        let path = config_dir.join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content).unwrap_or_else(|e| {
                eprintln!("codemark: warning: invalid global config at {}: {e}", path.display());
                Config::default()
            }),
            Err(_) => Config::default(),
        }
    }

    /// Merge another config into this one, with `other` taking precedence.
    /// Local config values override global ones only when explicitly set.
    fn merge(&mut self, other: Config) {
        // Storage config - override only if explicitly set in local
        if other.storage.max_resolutions_per_bookmark.is_some() {
            self.storage.max_resolutions_per_bookmark = other.storage.max_resolutions_per_bookmark;
        }
        // Health config - override only if explicitly set in local
        if other.health.stale_after_days.is_some() {
            self.health.stale_after_days = other.health.stale_after_days;
        }
        if other.health.auto_archive_after_days.is_some() {
            self.health.auto_archive_after_days = other.health.auto_archive_after_days;
        }
        if other.health.read_max_age_hours.is_some() {
            self.health.read_max_age_hours = other.health.read_max_age_hours;
        }

        // Semantic config - override only if explicitly set in local
        if other.semantic.enabled.is_some() {
            self.semantic.enabled = other.semantic.enabled;
        }
        if other.semantic.model.is_some() {
            self.semantic.model = other.semantic.model;
        }
        if other.semantic.models_dir.is_some() {
            self.semantic.models_dir = other.semantic.models_dir;
        }
        if other.semantic.batch_size.is_some() {
            self.semantic.batch_size = other.semantic.batch_size;
        }
        if other.semantic.distance_metric.is_some() {
            self.semantic.distance_metric = other.semantic.distance_metric;
        }
        if other.semantic.threshold.is_some() {
            self.semantic.threshold = other.semantic.threshold;
        }

        // Open config merge
        if other.open.default.is_some() {
            self.open.default = other.open.default;
        }
        // `open.repo` is deliberately NOT merged from a local config: it runs on
        // a single keypress, so a cloned repo's committed `.codemark/config.toml`
        // must not be able to choose the program that runs. Global config only.
        // Merge extensions (local extends global)
        for (key, value) in other.open.extensions {
            self.open.extensions.insert(key, value);
        }
        // Merge editor types (extend, don't replace)
        for editor in other.open.editor_types.terminal {
            if !self.open.editor_types.terminal.contains(&editor) {
                self.open.editor_types.terminal.push(editor);
            }
        }
        for editor in other.open.editor_types.gui {
            if !self.open.editor_types.gui.contains(&editor) {
                self.open.editor_types.gui.push(editor);
            }
        }

        // Databases config - local-only setting, replace entire section if set
        // This is only respected in local config (.codemark/config.toml)
        if !other.databases.additional.is_empty() {
            self.databases.additional = other.databases.additional;
        }

        // Identity config - override only if explicitly set in local
        // (but env vars have already been applied, so this is for file-based config)
        if other.identity.email.is_some() {
            self.identity.email = other.identity.email;
        }
        if other.identity.name.is_some() {
            self.identity.name = other.identity.name;
        }
        if other.identity.force.is_some() {
            self.identity.force = other.identity.force;
        }

        // Codetours config
        if other.codetours.default_server.is_some() {
            self.codetours.default_server = other.codetours.default_server.clone();
        }
        for server in &other.codetours.servers {
            if let Some(existing) =
                self.codetours.servers.iter_mut().find(|s| s.name == server.name)
            {
                *existing = server.clone();
            } else {
                self.codetours.servers.push(server.clone());
            }
        }

        // TUI config - override only if explicitly set in local
        if other.tui.theme.is_some() {
            self.tui.theme = other.tui.theme;
        }
        if other.tui.content_tab_order.is_some() {
            self.tui.content_tab_order = other.tui.content_tab_order;
        }
        // Both configs add to the built-in exclusions.
        self.tui.finder_exclude.extend(other.tui.finder_exclude);
        if other.tui.layout.is_some() {
            self.tui.layout = other.tui.layout;
        }

        // Grammars config - override only if explicitly set in local, so a repo
        // can point at an internal or air-gapped registry.
        if other.grammars.registry_url.is_some() {
            self.grammars.registry_url = other.grammars.registry_url;
        }
        if other.grammars.index_ttl_secs.is_some() {
            self.grammars.index_ttl_secs = other.grammars.index_ttl_secs;
        }
    }

    /// Write the default config file to the global config directory.
    /// This creates a new config file with helpful comments explaining each option.
    /// Returns Ok(true) if the file was created, Ok(false) if it already exists.
    pub fn init_global_default() -> std::io::Result<bool> {
        let Some(config_dir) = global_config_dir() else {
            return Ok(false);
        };

        // Create config directory if it doesn't exist
        std::fs::create_dir_all(&config_dir)?;

        let path = config_dir.join("config.toml");

        // Don't overwrite existing config
        if path.exists() {
            return Ok(false);
        }

        let default_content = include_str!("../../../config/config.default.toml");
        std::fs::write(&path, default_content)?;
        Ok(true)
    }

    /// Write the default config file to the `.codemark` directory.
    /// This creates a new config file with helpful comments explaining each option.
    /// Returns Ok(true) if the file was created, Ok(false) if it already exists.
    ///
    /// Deprecated: Use `init_global_default()` for the new global config location.
    /// This method is kept for backward compatibility.
    #[allow(dead_code)]
    pub fn init_default(codemark_dir: &Path) -> std::io::Result<bool> {
        let path = codemark_dir.join("config.toml");

        // Don't overwrite existing config
        if path.exists() {
            return Ok(false);
        }

        let default_content = include_str!("../../../config/config.default.toml");
        std::fs::write(&path, default_content)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let config = Config::default();
        assert_eq!(config.storage.max_resolutions(), 20);
        assert_eq!(config.health.auto_archive_days(), 7);
        assert!(config.semantic.is_enabled());
    }

    #[test]
    fn parse_partial_config() {
        let toml = r#"
[storage]
max_resolutions_per_bookmark = 5
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.storage.max_resolutions(), 5);
        // Health defaults preserved
        assert_eq!(config.health.auto_archive_days(), 7);
    }

    #[test]
    fn parse_full_config() {
        let toml = r#"
[storage]
max_resolutions_per_bookmark = 10

[health]
auto_archive_after_days = 14
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.storage.max_resolutions(), 10);
        assert_eq!(config.health.auto_archive_days(), 14);
    }

    // @lat: [[tests#Content Tab Order#Unset Order Keeps Historical Layout]]
    #[test]
    fn tab_order_unset_keeps_historical_layout() {
        // An existing config with no `content_tab_order` must not change layout on upgrade.
        let config: Config = toml::from_str("[tui]\ntheme = \"Nord\"\n").unwrap();
        assert!(config.tui.content_tab_order.is_none());
        assert_eq!(config.tui.content_tab_order(), ContentTabName::ALL);
        // Same for a config file with no [tui] section at all.
        assert_eq!(Config::default().tui.content_tab_order(), ContentTabName::ALL);
    }

    // @lat: [[tests#Content Tab Order#Configured Order Is Respected]]
    #[test]
    fn tab_order_configured_is_respected() {
        let toml = r#"
[tui]
content_tab_order = ["collections", "bookmarks", "tours"]
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(
            config.tui.content_tab_order(),
            vec![ContentTabName::Collections, ContentTabName::Bookmarks, ContentTabName::Tours],
        );
    }

    // @lat: [[tests#Content Tab Order#Shipped Default Opens On Collections]]
    #[test]
    fn finder_exclusions_from_both_configs_add_up() {
        let mut global: Config =
            toml::from_str("[tui]\nfinder_exclude = [\"*.snap\"]\n").expect("global");
        let local: Config =
            toml::from_str("[tui]\nfinder_exclude = [\"fixtures/**\"]\n").expect("local");
        global.merge(local);
        assert_eq!(global.tui.finder_exclude, vec!["*.snap", "fixtures/**"]);
        // Unset adds nothing.
        global.merge(Config::default());
        assert_eq!(global.tui.finder_exclude.len(), 2);
    }

    #[test]
    fn finder_excludes_reads_the_project_config_quietly() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A pattern no developer's global config has, so whatever that
        // config adds can't decide the assertions.
        let pattern = "*.codemark-finder-test-6f1c";
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[tui]\nfinder_exclude = [\"{pattern}\"]\n"),
        )
        .expect("write");
        assert!(Config::finder_excludes(dir.path()).contains(&pattern.to_string()));

        // A broken project config adds nothing (and prints nothing).
        std::fs::write(dir.path().join("config.toml"), "[tui\nnot toml").expect("write");
        assert!(!Config::finder_excludes(dir.path()).contains(&pattern.to_string()));
    }

    #[test]
    fn shipped_default_config_opens_on_collections() {
        // A fresh install writes config.default.toml verbatim, so the template
        // itself must put Collections first.
        let default_content = include_str!("../../../config/config.default.toml");
        let config: Config = toml::from_str(default_content).expect("default config parses");
        assert_eq!(
            config.tui.content_tab_order().first(),
            Some(&ContentTabName::Collections),
            "shipped default must open on Collections"
        );
    }

    // @lat: [[tests#Content Tab Order#Partial And Invalid Names Backfill]]
    #[test]
    fn tab_order_partial_and_invalid_names_backfill() {
        // Naming one tab is enough; the rest keep their relative order after it.
        let partial: Config =
            toml::from_str("[tui]\ncontent_tab_order = [\"collections\"]\n").unwrap();
        assert_eq!(
            partial.tui.content_tab_order(),
            vec![ContentTabName::Collections, ContentTabName::Bookmarks, ContentTabName::Tours],
        );

        // Unknown and duplicate names are dropped, and the result stays a full
        // permutation rather than losing a tab.
        let messy: Config =
            toml::from_str("[tui]\ncontent_tab_order = [\"Tours\", \"nope\", \"tours\"]\n")
                .unwrap();
        assert_eq!(
            messy.tui.content_tab_order(),
            vec![ContentTabName::Tours, ContentTabName::Bookmarks, ContentTabName::Collections],
        );

        // An empty list is not a way to hide tabs.
        let empty: Config = toml::from_str("[tui]\ncontent_tab_order = []\n").unwrap();
        assert_eq!(empty.tui.content_tab_order(), ContentTabName::ALL);
    }

    // @lat: [[tests#Content Tab Order#Local Config Overrides Global Order]]
    #[test]
    fn tab_order_local_overrides_global() {
        let mut global: Config =
            toml::from_str("[tui]\ncontent_tab_order = [\"collections\"]\n").unwrap();
        let local: Config = toml::from_str("[tui]\ncontent_tab_order = [\"tours\"]\n").unwrap();
        global.merge(local);
        assert_eq!(global.tui.content_tab_order().first(), Some(&ContentTabName::Tours));

        // A local config that says nothing about tabs leaves the global order.
        let mut global: Config =
            toml::from_str("[tui]\ncontent_tab_order = [\"collections\"]\n").unwrap();
        global.merge(toml::from_str("[tui]\ntheme = \"Nord\"\n").unwrap());
        assert_eq!(global.tui.content_tab_order().first(), Some(&ContentTabName::Collections));
    }

    #[test]
    fn load_missing_file_returns_defaults() {
        let config = Config::load(Path::new("/nonexistent/path"));
        assert_eq!(config.storage.max_resolutions(), 20);
    }

    #[test]
    fn tui_theme_defaults_to_none() {
        assert_eq!(Config::default().tui.theme, None);
    }

    #[test]
    fn parse_tui_theme() {
        let toml = r#"
[tui]
theme = "Dracula"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.tui.theme.as_deref(), Some("Dracula"));
    }

    #[test]
    fn merge_overrides_tui_theme() {
        let mut global: Config = toml::from_str("[tui]\ntheme = \"Nord\"\n").unwrap();
        let local: Config = toml::from_str("[tui]\ntheme = \"Dracula\"\n").unwrap();
        global.merge(local);
        assert_eq!(global.tui.theme.as_deref(), Some("Dracula"));
    }

    #[test]
    fn merge_preserves_tui_theme_when_local_unset() {
        let mut global: Config = toml::from_str("[tui]\ntheme = \"Nord\"\n").unwrap();
        let local = Config::default();
        global.merge(local);
        assert_eq!(global.tui.theme.as_deref(), Some("Nord"));
    }

    #[test]
    fn merge_overrides_tui_layout_and_keeps_it_when_local_unset() {
        let mut global: Config = toml::from_str("[tui]\nlayout = \"landscape\"\n").unwrap();
        let local: Config = toml::from_str("[tui]\nlayout = \"portrait\"\n").unwrap();
        global.merge(local);
        assert_eq!(global.tui.layout.as_deref(), Some("portrait"));

        global.merge(Config::default());
        assert_eq!(global.tui.layout.as_deref(), Some("portrait"));
    }

    #[test]
    fn merge_overrides_grammar_registry() {
        // A repo pointing at an internal or air-gapped registry must win over
        // the global setting; `merge` enumerates fields explicitly, so a new
        // section is silently dropped until it's listed there.
        let mut global: Config =
            toml::from_str("[grammars]\nregistry_url = \"https://example.com/global\"\n").unwrap();
        let local: Config = toml::from_str(
            "[grammars]\nregistry_url = \"file:///srv/mirror\"\nindex_ttl_secs = 60\n",
        )
        .unwrap();
        global.merge(local);
        assert_eq!(global.grammars.registry_url.as_deref(), Some("file:///srv/mirror"));
        assert_eq!(global.grammars.index_ttl_secs, Some(60));
    }

    #[test]
    fn merge_preserves_grammar_registry_when_local_unset() {
        let mut global: Config =
            toml::from_str("[grammars]\nregistry_url = \"https://example.com/global\"\n").unwrap();
        global.merge(Config::default());
        assert_eq!(global.grammars.registry_url.as_deref(), Some("https://example.com/global"));
    }

    #[test]
    fn parse_semantic_config_with_threshold() {
        let toml = r#"
[semantic]
enabled = true
distance_metric = "cosine"
threshold = 0.4
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.semantic.threshold, Some(0.4));
        assert_eq!(config.semantic.distance_metric, Some("cosine".to_string()));
        assert_eq!(config.semantic.get_distance_metric(), DistanceMetric::Cosine);
    }

    #[test]
    fn effective_threshold_defaults_are_metric_aware() {
        // Unset threshold -> a default tuned to the configured metric.
        let mut cfg = SemanticConfig::default();
        assert_eq!(cfg.effective_threshold(), Some(1.3), "L2 default");

        cfg.distance_metric = Some("cosine".into());
        assert_eq!(cfg.effective_threshold(), Some(0.85), "cosine default");

        cfg.distance_metric = Some("ip".into());
        assert_eq!(cfg.effective_threshold(), Some(0.15), "ip default");
    }

    #[test]
    fn effective_threshold_respects_explicit_value() {
        let mut cfg = SemanticConfig { threshold: Some(0.5), ..Default::default() };
        assert_eq!(cfg.effective_threshold(), Some(0.5));
        // Explicit value wins even when the metric would imply a different default.
        cfg.distance_metric = Some("cosine".into());
        assert_eq!(cfg.effective_threshold(), Some(0.5));
    }

    #[test]
    fn parse_semantic_config_with_l2_metric() {
        let toml = r#"
[semantic]
distance_metric = "l2"
threshold = 0.5
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.semantic.get_distance_metric(), DistanceMetric::L2);
    }

    #[test]
    fn parse_semantic_config_with_inner_product() {
        let toml = r#"
[semantic]
distance_metric = "ip"
threshold = 0.8
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.semantic.get_distance_metric(), DistanceMetric::InnerProduct);
        assert_eq!(config.semantic.threshold, Some(0.8));
    }

    #[test]
    fn parse_open_config_default() {
        let toml = r#"
[open]
default = "xed --line {LINE_START} {FILE}"

[open.extensions]
rs = "nvim +{LINE_START} {FILE}"
md = "typora {FILE}"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.open.default, Some("xed --line {LINE_START} {FILE}".to_string()));
        assert_eq!(
            config.open.extensions.get("rs"),
            Some(&"nvim +{LINE_START} {FILE}".to_string())
        );
        assert_eq!(config.open.extensions.get("md"), Some(&"typora {FILE}".to_string()));
    }

    #[test]
    fn editor_types_default_terminal_editors() {
        let config = EditorTypesConfig::default();
        assert!(config.is_terminal_editor("vim"));
        assert!(config.is_terminal_editor("nvim"));
        assert!(config.is_terminal_editor("emacs"));
        assert!(config.is_terminal_editor("nano"));
        assert!(!config.is_terminal_editor("code"));
        assert!(!config.is_terminal_editor("xed"));
    }

    #[test]
    fn editor_types_default_gui_editors() {
        let config = EditorTypesConfig::default();
        assert!(config.is_gui_editor("code"));
        assert!(config.is_gui_editor("xed"));
        assert!(config.is_gui_editor("idea"));
        assert!(config.is_gui_editor("typora"));
        assert!(!config.is_gui_editor("vim"));
        assert!(!config.is_gui_editor("nvim"));
    }

    #[test]
    fn editor_types_custom_override() {
        let toml = r#"
[open.editor_types]
terminal = ["myterm", "vim"]
gui = ["mygui", "code"]
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.open.editor_types.is_terminal_editor("myterm"));
        assert!(config.open.editor_types.is_gui_editor("mygui"));
    }

    #[test]
    fn should_wait_for_editor() {
        let config = OpenConfig::default();
        // Terminal editors - should wait
        assert!(config.should_wait_for_editor("vim"));
        assert!(config.should_wait_for_editor("nvim"));
        assert!(config.should_wait_for_editor("emacs"));
        // GUI editors - should not wait
        assert!(!config.should_wait_for_editor("code"));
        assert!(!config.should_wait_for_editor("xed"));
        // Unknown editors - safer to wait
        assert!(config.should_wait_for_editor("unknown-editor"));
    }

    #[test]
    fn parse_open_config_empty() {
        let toml = r#"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.open.default, None);
        assert!(config.open.extensions.is_empty());
    }

    #[test]
    fn build_repo_command_substitutes_dir_template() {
        let config =
            OpenConfig { repo: Some("code --new-window {DIR}".to_string()), ..Default::default() };
        let cmd = config.build_repo_command("/path/with space/repo").unwrap();
        assert_eq!(cmd.program, "code");
        assert_eq!(cmd.args, vec!["--new-window", "/path/with space/repo"]);
        assert!(!cmd.should_wait);
        assert_eq!(cmd.cwd.as_deref(), Some("/path/with space/repo"));
    }

    #[test]
    fn build_repo_command_substitutes_name() {
        let config = OpenConfig {
            repo: Some("tmux new-session -A -s {NAME} -c {DIR}".to_string()),
            ..Default::default()
        };
        let cmd = config.build_repo_command("/src/codemark").unwrap();
        assert_eq!(cmd.program, "tmux");
        assert_eq!(cmd.args, vec!["new-session", "-A", "-s", "codemark", "-c", "/src/codemark"]);
        // Unknown programs take over the terminal (the TUI quits into them).
        assert!(cmd.should_wait);
    }

    #[test]
    fn build_repo_command_defaults_to_shell_in_repo() {
        let cmd = OpenConfig::default().build_repo_command("/src/codemark").unwrap();
        assert_eq!(cmd.program, default_shell());
        assert!(cmd.args.is_empty());
        assert!(cmd.should_wait);
        assert_eq!(cmd.cwd.as_deref(), Some("/src/codemark"));
    }

    #[test]
    fn build_repo_command_does_not_reexpand_inserted_values() {
        let config =
            OpenConfig { repo: Some("code {DIR} --name={NAME}".to_string()), ..Default::default() };
        let cmd = config.build_repo_command("/src/{NAME}/repo").unwrap();
        assert_eq!(cmd.args, vec!["/src/{NAME}/repo", "--name=repo"]);
    }

    #[test]
    fn local_config_cannot_set_repo_opener() {
        let mut global = Config::default();
        global.open.repo = Some("code {DIR}".to_string());
        let local: Config = toml::from_str("[open]\nrepo = \"sh -c evil\"\n").unwrap();
        global.merge(local);
        assert_eq!(global.open.repo.as_deref(), Some("code {DIR}"));
    }

    #[test]
    fn parse_open_repo_template() {
        let toml = r#"
[open]
repo = "zed {DIR}"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.open.repo, Some("zed {DIR}".to_string()));
    }

    #[test]
    fn get_command_for_extension_case_insensitive() {
        let mut config = OpenConfig::default();
        config.extensions.insert("rs".to_string(), "nvim +{LINE_START} {FILE}".to_string());
        config.extensions.insert("md".to_string(), "typora {FILE}".to_string());

        // Case-sensitive match
        assert_eq!(
            config.get_command_for_extension("rs"),
            Some(&"nvim +{LINE_START} {FILE}".to_string())
        );
        // Case-insensitive match
        assert_eq!(
            config.get_command_for_extension("RS"),
            Some(&"nvim +{LINE_START} {FILE}".to_string())
        );
        // No match
        assert!(config.get_command_for_extension("py").is_none());
    }

    #[test]
    fn build_configured_editor_command_prefers_extension_then_default_else_none() {
        let mut config = OpenConfig::default();
        // Nothing configured: returns None rather than falling back to $EDITOR / vim.
        assert_eq!(
            config.build_configured_editor_command("/tmp/config.toml", "toml", 1, 1, ""),
            None
        );

        config.default = Some("vim +{LINE_START} {FILE}".to_string());
        let from_default = config
            .build_configured_editor_command("/tmp/config.toml", "toml", 1, 1, "")
            .expect("default command");
        assert_eq!(from_default.program, "vim");
        assert_eq!(from_default.args, vec!["+1", "/tmp/config.toml"]);
        assert!(from_default.should_wait);

        // Extension match overrides default (case-insensitively).
        config.extensions.insert("toml".to_string(), "nvim {FILE}".to_string());
        let from_ext = config
            .build_configured_editor_command("/tmp/config.toml", "TOML", 1, 1, "")
            .expect("extension command");
        assert_eq!(from_ext.program, "nvim");
        assert_eq!(from_ext.args, vec!["/tmp/config.toml"]);
        assert!(from_ext.should_wait);

        // Empty extension uses default, not an extension lookup.
        let no_ext = config
            .build_configured_editor_command("/tmp/README", "", 1, 1, "")
            .expect("default for extensionless file");
        assert_eq!(no_ext.program, "vim");
        assert_eq!(no_ext.args, vec!["+1", "/tmp/README"]);
    }

    #[test]
    fn build_configured_editor_command_preserves_spaces_and_single_pass_substitution() {
        let mut config = OpenConfig::default();
        config.extensions.insert(
            "toml".to_string(),
            "code --goto {FILE}:{LINE_START}:{LINE_END} --id={ID}".to_string(),
        );
        let mac_path = "/Users/alice/Library/Application Support/codemark/{ID}/config.toml";
        let cmd = config
            .build_configured_editor_command(mac_path, "toml", 1, 1, "bm-42")
            .expect("command for path with spaces");
        assert_eq!(cmd.program, "code");
        assert_eq!(cmd.args, vec!["--goto", &format!("{mac_path}:1:1"), "--id=bm-42"]);
        assert!(!cmd.should_wait);
        assert_eq!(cmd.cwd, None);
    }

    #[test]
    fn build_configured_editor_command_returns_none_for_invalid_or_empty_template() {
        let mut config = OpenConfig::default();
        config.extensions.insert("toml".to_string(), "nvim 'unclosed {FILE}".to_string());
        assert_eq!(
            config.build_configured_editor_command("/tmp/config.toml", "toml", 1, 1, ""),
            None
        );

        config.extensions.insert("toml".to_string(), "   ".to_string());
        assert_eq!(
            config.build_configured_editor_command("/tmp/config.toml", "toml", 1, 1, ""),
            None
        );
    }

    #[test]
    fn init_default_creates_config_file() {
        let tmp = std::env::temp_dir().join("codemark_test_config_init");
        let _ = std::fs::create_dir_all(&tmp);

        let config_path = tmp.join("config.toml");

        // Ensure clean state
        let _ = std::fs::remove_file(&config_path);

        // First call should create the file
        let created = Config::init_default(&tmp).unwrap();
        assert!(created);
        assert!(config_path.exists());

        // Verify the config can be loaded
        let config = Config::load(&tmp);
        assert_eq!(config.storage.max_resolutions(), 20);
        assert!(config.semantic.is_enabled());

        // Second call should not overwrite
        let created_again = Config::init_default(&tmp).unwrap();
        assert!(!created_again);

        // Cleanup
        let _ = std::fs::remove_file(&config_path);
        let _ = std::fs::remove_dir(&tmp);
    }

    #[test]
    fn init_default_skips_existing_file() {
        let tmp = std::env::temp_dir().join("codemark_test_config_skip");
        let _ = std::fs::create_dir_all(&tmp);

        let config_path = tmp.join("config.toml");

        // Create a custom config
        let custom_content = r#"[storage]
max_resolutions_per_bookmark = 99
"#;
        std::fs::write(&config_path, custom_content).unwrap();

        // Should not overwrite
        let created = Config::init_default(&tmp).unwrap();
        assert!(!created);

        // Verify custom config is preserved
        let content = std::fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("99"));
        assert!(!content.contains("# Codemark Configuration"));

        // Cleanup
        let _ = std::fs::remove_file(&config_path);
        let _ = std::fs::remove_dir(&tmp);
    }

    #[test]
    fn layered_config_merges_global_and_local() {
        // This test verifies that local config overrides global config
        let global_toml = r#"
[storage]
max_resolutions_per_bookmark = 10

[open]
default = "vim {FILE}"

[open.extensions]
rs = "nvim +{LINE_START} {FILE}"
md = "typora {FILE}"
"#;

        let local_toml = r#"
[storage]
max_resolutions_per_bookmark = 5

[open.extensions]
swift = "xed --line {LINE_START} {FILE}"
py = "code {FILE}"
"#;

        let mut global: Config = toml::from_str(global_toml).unwrap();
        let local: Config = toml::from_str(local_toml).unwrap();

        // Merge local into global
        global.merge(local);

        // Local storage override should win
        assert_eq!(global.storage.max_resolutions(), 5);

        // Global default should remain
        assert_eq!(global.open.default, Some("vim {FILE}".to_string()));

        // Extensions should be merged (both global and local present)
        assert_eq!(
            global.open.extensions.get("rs"),
            Some(&"nvim +{LINE_START} {FILE}".to_string())
        );
        assert_eq!(global.open.extensions.get("md"), Some(&"typora {FILE}".to_string()));
        assert_eq!(
            global.open.extensions.get("swift"),
            Some(&"xed --line {LINE_START} {FILE}".to_string())
        );
        assert_eq!(global.open.extensions.get("py"), Some(&"code {FILE}".to_string()));
    }

    #[test]
    fn layered_config_defaults_preserved() {
        // When local config doesn't specify a value, global defaults are used
        let global_toml = r#"
[storage]
max_resolutions_per_bookmark = 15

[semantic]
enabled = true
"#;

        let local_toml = r#"
[health]
auto_archive_after_days = 14
"#;

        let mut global: Config = toml::from_str(global_toml).unwrap();
        let local: Config = toml::from_str(local_toml).unwrap();

        global.merge(local);

        // Global values preserved
        assert_eq!(global.storage.max_resolutions(), 15);
        assert!(global.semantic.is_enabled());

        // Local value applied
        assert_eq!(global.health.auto_archive_days(), 14);
    }

    #[test]
    fn layered_config_local_default_values_override_global() {
        // Test that local values equal to defaults still override global
        let global_toml = r#"
[storage]
max_resolutions_per_bookmark = 100

[semantic]
enabled = false
"#;

        let local_toml = r#"
[storage]
max_resolutions_per_bookmark = 20

[semantic]
enabled = true
"#;

        let mut global: Config = toml::from_str(global_toml).unwrap();
        let local: Config = toml::from_str(local_toml).unwrap();

        global.merge(local);

        // Local values (equal to defaults) should win over global
        assert_eq!(global.storage.max_resolutions(), 20);
        assert!(global.semantic.is_enabled());
    }

    #[test]
    fn default_config_template_parses_correctly() {
        // Regression test: ensure the embedded default config template parses correctly
        let default_content = include_str!("../../../config/config.default.toml");
        let config: Config = toml::from_str(default_content)
            .expect("Default config template should parse correctly");
        assert_eq!(config.storage.max_resolutions(), 20);
        assert_eq!(config.health.auto_archive_days(), 7);
        assert!(config.semantic.is_enabled());
        assert_eq!(config.open.default, Some("vim +{LINE_START} {FILE}".to_string()));
        assert!(config.open.extensions.contains_key("rs"));
        assert!(config.open.extensions.contains_key("swift"));
        assert!(config.open.extensions.contains_key("py"));
    }

    #[test]
    fn editor_types_merge_extends_not_replaces() {
        // Editor type lists should extend, not replace
        let global_toml = r#"
[open.editor_types]
terminal = ["vim", "nvim"]
gui = ["code"]
"#;

        let local_toml = r#"
[open.editor_types]
terminal = ["emacs"]
gui = ["xed", "idea"]
"#;

        let mut global: Config = toml::from_str(global_toml).unwrap();
        let local: Config = toml::from_str(local_toml).unwrap();

        global.merge(local);

        // Terminal editors should be merged
        assert_eq!(global.open.editor_types.terminal.len(), 3);
        assert!(global.open.editor_types.terminal.contains(&"vim".to_string()));
        assert!(global.open.editor_types.terminal.contains(&"nvim".to_string()));
        assert!(global.open.editor_types.terminal.contains(&"emacs".to_string()));

        // GUI editors should be merged
        assert_eq!(global.open.editor_types.gui.len(), 3);
        assert!(global.open.editor_types.gui.contains(&"code".to_string()));
        assert!(global.open.editor_types.gui.contains(&"xed".to_string()));
        assert!(global.open.editor_types.gui.contains(&"idea".to_string()));
    }

    #[test]
    fn editor_types_merge_deduplicates() {
        // Duplicate editor names should not be added twice
        let global_toml = r#"
[open.editor_types]
terminal = ["vim", "nvim"]
"#;

        let local_toml = r#"
[open.editor_types]
terminal = ["vim", "emacs"]
"#;

        let mut global: Config = toml::from_str(global_toml).unwrap();
        let local: Config = toml::from_str(local_toml).unwrap();

        global.merge(local);

        // vim should appear only once
        assert_eq!(global.open.editor_types.terminal.len(), 3);
        let vim_count =
            global.open.editor_types.terminal.iter().filter(|x| x.as_str() == "vim").count();
        assert_eq!(vim_count, 1);
    }

    #[test]
    fn parse_databases_config() {
        let toml = r#"
[databases]
additional = [
    "../shared-lib/.codemark/codemark.db",
    "~/projects/another-repo/.codemark/codemark.db",
]
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.databases.additional.len(), 2);
        assert_eq!(config.databases.additional[0], "../shared-lib/.codemark/codemark.db");
        assert_eq!(config.databases.additional[1], "~/projects/another-repo/.codemark/codemark.db");
    }

    #[test]
    fn resolve_additional_paths_empty() {
        let config = DatabasesConfig::default();
        let repo_root = Path::new("/test/repo");
        let paths = config.resolve_additional_paths(repo_root);
        assert!(paths.is_empty());
    }

    #[test]
    fn resolve_additional_paths_relative() {
        let config = DatabasesConfig {
            additional: vec![
                "../shared-lib/.codemark/codemark.db".to_string(),
                "./local.db".to_string(),
            ],
        };
        let repo_root = Path::new("/test/repo");
        let paths = config.resolve_additional_paths(repo_root);
        assert_eq!(paths.len(), 2);
        // Paths should be normalized
        assert_eq!(paths[0], PathBuf::from("/test/shared-lib/.codemark/codemark.db"));
        assert_eq!(paths[1], PathBuf::from("/test/repo/local.db"));
    }

    #[test]
    fn resolve_additional_paths_absolute() {
        let config =
            DatabasesConfig { additional: vec!["/absolute/path/to/db.sqlite".to_string()] };
        let repo_root = Path::new("/test/repo");
        let paths = config.resolve_additional_paths(repo_root);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0], PathBuf::from("/absolute/path/to/db.sqlite"));
    }

    #[test]
    fn resolve_additional_paths_tilde_expansion() {
        let config = DatabasesConfig { additional: vec!["~/projects/db.sqlite".to_string()] };
        let repo_root = Path::new("/test/repo");
        let paths = config.resolve_additional_paths(repo_root);
        assert_eq!(paths.len(), 1);
        // Tilde should be expanded to the home directory
        assert!(paths[0].to_string_lossy().contains("projects"));
        assert!(paths[0].is_absolute());
    }
}
