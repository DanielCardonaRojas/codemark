//! Configuration info shown in the help overlay's Configuration tab.
//!
//! Surfaces the important on-disk locations and resolved settings a user (or an
//! agent helping them) might need: the active database, the layered config
//! files, data/templates/models directories, the log file, and the embeddings
//! model. Values are resolved fresh on each call so they reflect the active
//! database and the current layered configuration.

use std::path::Path;

use codemark_core::config::{self, Config};
use codemark_core::templates;

use crate::browser::BrowserLayout;

/// Render a path with the home directory collapsed to `~` for brevity.
///
/// Uses [`Path::strip_prefix`] (component-wise) rather than a string prefix so a
/// sibling like `/home/alice2` isn't mistaken for being under `/home/alice`.
fn abbreviate(path: &Path) -> String {
    if let Some(home) = config::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

/// The running binary's install location, for the Configuration tab.
///
/// Codemark ships through several installers (Homebrew, mise, cargo, the
/// install scripts), each landing the binary somewhere different, so showing
/// where *this* process lives tells the user which install they're running.
/// Symlinks (Homebrew's `bin/` link, shims) are resolved so the row names the
/// real install directory. The open target is the containing directory rather
/// than the binary itself, since "opening" an executable would launch it.
fn executable_row() -> (String, Option<String>) {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            tracing::warn!(target: "codemark::ui", error = %e, "could not resolve current executable");
            return ("<unavailable>".to_string(), None);
        }
    };
    // An unresolved path still names the install, so fall back to it rather
    // than hiding the row when symlink resolution fails.
    let exe = std::fs::canonicalize(&exe).unwrap_or_else(|e| {
        tracing::debug!(target: "codemark::ui", error = %e, path = %exe.display(), "could not canonicalize executable path");
        exe
    });
    let dir = exe.parent().map(|d| d.to_string_lossy().to_string());
    (abbreviate(&exe), dir)
}

use crate::settings::{ConfigRow, ConfigTarget};

impl BrowserLayout {
    /// Re-apply the active syntax theme to the right-pane code previews.
    ///
    /// The Settings overlay's Theme tab swaps the process-wide preview theme,
    /// but already-built previews captured the old one — this pushes the new
    /// theme into them so the code re-highlights in step with the chrome.
    pub fn reapply_preview_theme(&mut self) {
        self.right_pane.reapply_theme();
    }

    /// Build the labeled rows shown in the help overlay's Configuration tab.
    ///
    /// Each entry is a `(label, value)` pair; missing paths render as
    /// `<unavailable>` rather than being omitted, so the set of rows is stable.
    /// Paths under the home directory are abbreviated with `~`.
    pub fn config_info(&self) -> Vec<ConfigRow> {
        self.config_info_with_open().0
    }

    /// Load the active layered `[open]` configuration (global + repo-local).
    pub fn open_config(&self) -> codemark_core::config::OpenConfig {
        self.db().path().parent().map(Config::load_layered).unwrap_or_else(Config::load_global).open
    }

    /// Build the Configuration tab rows alongside the active layered `[open]`
    /// config from a single config load.
    pub(crate) fn config_info_with_open(
        &self,
    ) -> (Vec<ConfigRow>, codemark_core::config::OpenConfig) {
        let db_path = self.db().path();
        let codemark_dir = db_path.parent();
        let config = codemark_dir.map(Config::load_layered).unwrap_or_else(Config::load_global);

        let path_tuple = |p: Option<std::path::PathBuf>| {
            p.map(|p| (abbreviate(&p), Some(p.to_string_lossy().to_string())))
                .unwrap_or_else(|| ("<unavailable>".to_string(), None))
        };

        let registry_path = codemark_core::storage::registry::registry_path().ok();
        let registry_tuple = path_tuple(registry_path);

        let logs_path = std::env::temp_dir()
            .join(format!("codemark-tui.log.{}", chrono::Utc::now().format("%Y-%m-%d")));
        let logs = abbreviate(&logs_path);

        let theme = config.tui.theme.clone().unwrap_or_else(|| "default".to_string());

        let global_config = path_tuple(config::global_config_dir().map(|d| d.join("config.toml")));
        let data_dir = path_tuple(config::global_data_dir());
        let templates_dir = path_tuple(templates::templates_dir());
        let grammars_dir = path_tuple(config::global_grammars_dir());

        let (executable, executable_dir) = executable_row();

        let mut rows = vec![
            ("Version", crate::VERSION.to_string(), None),
            ("Executable", executable, executable_dir.map(ConfigTarget::Directory)),
            (
                "Database",
                abbreviate(db_path),
                Some(ConfigTarget::File(db_path.to_string_lossy().to_string())),
            ),
            ("Registry", registry_tuple.0, registry_tuple.1.map(ConfigTarget::File)),
            ("Global config", global_config.0, global_config.1.map(ConfigTarget::File)),
            ("Data dir", data_dir.0, data_dir.1.map(ConfigTarget::Directory)),
            ("Templates", templates_dir.0, templates_dir.1.map(ConfigTarget::Directory)),
            ("Grammars dir", grammars_dir.0, grammars_dir.1.map(ConfigTarget::Directory)),
            ("Logs", logs, Some(ConfigTarget::File(logs_path.to_string_lossy().to_string()))),
        ];

        // Semantic-search config only applies when the feature is compiled in.
        #[cfg(feature = "semantic")]
        {
            let model = config
                .semantic
                .model
                .clone()
                .unwrap_or_else(|| "all-MiniLM-L6-v2 (default)".to_string());
            let models_dir = path_tuple(config.semantic.get_models_dir());
            rows.push(("Models dir", models_dir.0, models_dir.1.map(ConfigTarget::Directory)));
            rows.push(("Embeddings model", model, None));
        }

        rows.push(("TUI theme", theme, None));

        // Report the order the panel actually renders, not the raw config list,
        // so backfilled names and the forced-last Tours tab are reflected here
        // rather than showing a layout that disagrees with the screen.
        let tab_order = crate::browser::ContentTabOrder::from_config(&config.tui)
            .tabs()
            .iter()
            .map(|tab| tab.label())
            .collect::<Vec<_>>()
            .join(", ");
        rows.push(("Content tab order", tab_order, None));
        (rows, config.open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventHandler, EventHandlerConfig};
    use codemark_core::storage::db::Database;

    #[test]
    fn config_info_with_open_loads_repo_local_open_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let codemark_dir = dir.path().join(".codemark");
        std::fs::create_dir_all(&codemark_dir).expect("create .codemark");
        std::fs::write(
            codemark_dir.join("config.toml"),
            "[open.extensions]\ntoml = \"hx {FILE}\"\n",
        )
        .expect("write local config");

        let db = Database::open(&codemark_dir.join("codemark.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        let layout = BrowserLayout::new(db, handler);

        let (rows, open_config) = layout.config_info_with_open();
        assert!(rows.iter().any(|(label, _, path)| *label == "Global config" && path.is_some()));
        assert_eq!(open_config.extensions.get("toml").map(String::as_str), Some("hx {FILE}"));
        assert_eq!(
            layout.open_config().extensions.get("toml").map(String::as_str),
            Some("hx {FILE}")
        );
    }
}
