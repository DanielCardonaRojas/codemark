//! Dynamic language registry — discovers WASM grammars from the cache directory.
//!
//! Each `<lang>/` under [`global_grammars_dir`] holds a `grammar.wasm` and a
//! `manifest.json`. At startup, [`LanguageRegistry::discover`] scans the
//! directory, parses manifests, and builds the extension/name → `Language`
//! lookup tables used by [`Language::from_extension`] and
//! [`Language::from_str`].
//!
//! Everything here reports through `tracing` on the `codemark::registry`
//! target, never `println!`/`eprintln!`. Discovery is not a startup-only
//! concern: the TUI calls [`LanguageRegistry::refresh`] on every
//! `FocusGained`, so writing to the terminal would scribble over the
//! alternate screen each time the user tabs back. Run with
//! `RUST_LOG=codemark::registry=debug` to see these messages.
//!
//! Surfacing the user-facing ones in the TUI itself (a toast or status-bar
//! notice) is tracked in
//! <https://github.com/DanielCardonaRojas/codemark/issues/272>.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::RwLock;

use serde::Deserialize;

use crate::config::global_grammars_dir;
use crate::grammar::protocol;
use crate::parser::languages::{DynamicLanguage, Language};
use crate::parser::profile::Profile;

/// The process-global registry, discovered on first access and re-buildable via
/// [`LanguageRegistry::refresh`]. Guarded by an `RwLock` so long-running
/// consumers (e.g. the TUI) can pick up grammars added/removed after startup
/// instead of retaining the original snapshot until the process restarts.
static GLOBAL_REGISTRY: LazyLock<RwLock<LanguageRegistry>> =
    LazyLock::new(|| RwLock::new(LanguageRegistry::discover()));

/// Bumped each time [`LanguageRegistry::refresh`] finds the grammars changed,
/// so caches derived from a parse (e.g. the TUI's sticky-header scopes) can
/// key on it and miss once a grammar is installed, removed or reinstalled.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Size and modification time of a file, or `None` if it couldn't be read.
type FileStamp = Option<(u64, Option<std::time::SystemTime>)>;

fn file_stamp(path: &std::path::Path) -> FileStamp {
    std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
}

/// Registry of dynamically loaded languages, indexed by extension and name.
#[derive(Default)]
pub struct LanguageRegistry {
    by_extension: HashMap<String, Language>,
    by_name: HashMap<String, Language>,
    /// `(grammar.wasm, manifest.json)` stamps per registered name, as they were
    /// when the grammar was loaded. Lets [`refresh`](Self::refresh) tell an
    /// in-place reinstall apart from an unchanged grammar.
    stamps: HashMap<String, (FileStamp, FileStamp)>,
}

impl LanguageRegistry {
    /// Scan the grammar cache directory and build the registry.
    ///
    /// Invalid manifests or missing `.wasm` files are skipped with a warning —
    /// they never prevent codemark from starting.
    fn discover() -> Self {
        let Some(grammar_dir) = global_grammars_dir() else {
            return Self::default();
        };

        // Auto-create the directory so users have a discoverable place to drop WASM files
        if !grammar_dir.exists() {
            let _ = std::fs::create_dir_all(&grammar_dir);
        }

        // A read failure yields an empty registry at startup — there's nothing to
        // preserve yet. (`refresh` treats the same `None` differently: it keeps
        // the working registry rather than blanking it.)
        Self::discover_in(&grammar_dir).unwrap_or_default()
    }

    /// Scan a specific grammar directory and build the registry.
    ///
    /// Returns `None` when the directory itself can't be read (so callers can
    /// distinguish "no grammars" from "couldn't scan"); an unreadable entry or
    /// invalid manifest inside a readable directory is skipped, not fatal.
    ///
    /// Split out from [`discover`](Self::discover) so the scan/skip logic can be
    /// tested against a fixture directory without touching the global cache.
    fn discover_in(grammar_dir: &std::path::Path) -> Option<Self> {
        let mut registry = Self::default();

        // Recover any install whose swap was interrupted mid-replace by
        // `codemark languages add`, which leaves a `.bak-<name>` when the process
        // died after moving the old install aside but before the new one landed.
        recover_interrupted_installs(grammar_dir, protocol::INSTALL_LOCK_TIMEOUT);

        let entries = std::fs::read_dir(grammar_dir).ok()?;

        // Sort entries by path so discovery is deterministic across processes:
        // filesystem iteration order is unspecified, so without this an
        // extension claimed by two grammars could resolve differently on
        // different runs. On conflict the first grammar (by sorted path) wins.
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.path());

        for entry in entries {
            // Skip dot-prefixed entries (e.g. `.staging-*` written mid-install by
            // `codemark languages add`): they're transient and not grammars.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }

            let manifest_path = entry.path().join("manifest.json");
            let wasm_path = entry.path().join("grammar.wasm");
            // Stamp before reading: a file replaced after this point gives the
            // next scan a different stamp, rather than matching stale contents.
            let observed_stamp = (file_stamp(&wasm_path), file_stamp(&manifest_path));

            let Ok(manifest_text) = std::fs::read_to_string(&manifest_path) else {
                // A dir holding a grammar.wasm but no readable manifest.json is a
                // half-installed grammar (e.g. the user dropped in a .wasm but
                // never wrote the manifest). Warn — symmetric with the
                // "grammar.wasm not found" case below — instead of silently
                // dropping it, which leaves the user with no clue why their
                // grammar isn't recognized. Dirs without a .wasm aren't grammars,
                // so they're skipped quietly as before.
                if wasm_path.exists() {
                    tracing::warn!(
                        target: "codemark::registry",
                        path = %entry.path().display(),
                        "ignoring grammar: grammar.wasm is present but manifest.json is missing or unreadable"
                    );
                }
                continue;
            };

            match serde_json::from_str::<Manifest>(&manifest_text) {
                Ok(manifest) => {
                    if !wasm_path.exists() {
                        tracing::warn!(
                            target: "codemark::registry",
                            name = %manifest.name,
                            "skipping dynamic grammar: grammar.wasm not found"
                        );
                        continue;
                    }

                    let dl = Arc::new(DynamicLanguage {
                        name: manifest.name.clone(),
                        extensions: manifest.extensions.clone(),
                        wasm_path: wasm_path.clone(),
                        profile: manifest.profile.unwrap_or_default(),
                    });

                    let lang = Language::Dynamic(dl);

                    // First grammar to claim a name wins, matching the extension
                    // rule below. Otherwise a duplicate name could win name-based
                    // lookup while the first still wins extension lookup, so
                    // creation (by extension) and resolution (by stored name)
                    // could select different grammars. Names are keyed
                    // case-insensitively (like extensions) so `Lua` and `lua`
                    // are treated as the same language rather than bypassing
                    // dedup or missing a `--lang lua` lookup.
                    let name_key = manifest.name.to_lowercase();
                    if let Some(existing) = registry.by_name.get(&name_key) {
                        tracing::warn!(
                            target: "codemark::registry",
                            name = %manifest.name,
                            existing = %existing.name(),
                            "language name already registered; ignoring duplicate"
                        );
                        continue;
                    }
                    registry.stamps.insert(name_key.clone(), observed_stamp);
                    registry.by_name.insert(name_key, lang.clone());

                    // Announce the override only now that the grammar is
                    // actually registered — reporting it before the checks
                    // above would claim an override for a grammar discovery
                    // then skips. Worth saying once, since silently changing
                    // how a built-in language parses is a poor thing to
                    // discover later.
                    if is_static_language_name(&manifest.name) {
                        tracing::info!(
                            target: "codemark::registry",
                            name = %manifest.name,
                            "dynamic grammar overrides the built-in language of the same name"
                        );
                    }

                    for ext in &manifest.extensions {
                        let key = ext.to_lowercase();
                        // Keep the first grammar to claim an extension (entries
                        // are sorted, so this is deterministic) and warn rather
                        // than silently overwriting with a nondeterministic winner.
                        if let Some(existing) = registry.by_extension.get(&key) {
                            tracing::warn!(
                                target: "codemark::registry",
                                extension = %key,
                                existing = %existing.name(),
                                ignored = %manifest.name,
                                "extension already claimed by another grammar"
                            );
                            continue;
                        }
                        // A built-in claims this extension too. Registering it
                        // is no longer a dead mapping: `from_extension` prefers
                        // the dynamic grammar, which is what lets a registry
                        // grammar take over for an unbundled built-in. Reported
                        // after the conflict checks, so a mapping that is
                        // ignored isn't announced as taking effect.
                        if is_static_extension(&key) {
                            tracing::info!(
                                target: "codemark::registry",
                                name = %manifest.name,
                                extension = %key,
                                "grammar now handles this extension instead of the built-in"
                            );
                        }
                        registry.by_extension.insert(key, lang.clone());
                    }

                    tracing::debug!(
                        target: "codemark::registry",
                        name = %manifest.name,
                        extensions = ?manifest.extensions,
                        "registered dynamic grammar"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        target: "codemark::registry",
                        path = %manifest_path.display(),
                        error = %e,
                        "skipping invalid manifest"
                    );
                }
            }
        }

        Some(registry)
    }

    /// Re-scan the grammar cache directory, replacing the process-global
    /// registry. Long-running consumers should call this when they want to pick
    /// up grammars added or removed since startup (or since the last refresh).
    ///
    /// If the grammar directory can't be read (e.g. a transient FS error), the
    /// existing registry is kept rather than blanked, so already-resolved
    /// dynamic-language bookmarks don't suddenly become unsupported.
    ///
    /// Returns whether the set of grammars changed: one was added, removed,
    /// reinstalled or re-claimed an extension. Callers holding parsers or parse
    /// trees built from the old grammars only need to drop them when it did.
    /// Rebuilding those (recompiling WASM) on every refresh is what made the
    /// TUI stall each time its terminal regained focus.
    pub fn refresh() -> bool {
        let Some(dir) = global_grammars_dir() else {
            return false;
        };
        let Some(mut fresh) = Self::discover_in(&dir) else {
            tracing::warn!(
                target: "codemark::registry",
                path = %dir.display(),
                "could not re-scan grammar cache; keeping current registry"
            );
            return false;
        };

        // A grammar can be dropped by an otherwise-successful scan if its manifest
        // is transiently absent, unreadable, malformed, or mid-rewrite. Don't let
        // such a transient state evict a working grammar: carry forward any
        // currently-registered grammar the fresh scan lost whose directory still
        // exists on disk. A grammar intentionally removed (its directory gone) is
        // not carried forward, so real removals still take effect.
        //
        // Hold a single write guard across both the carry-forward (which reads the
        // current registry) and the swap, so a concurrent `refresh` can't complete
        // in a read→write gap and be silently clobbered, and the carry-forward
        // decision is made against the registry we're actually replacing.
        let mut current = GLOBAL_REGISTRY.write().expect("grammar registry lock poisoned");
        fresh.carry_forward_transiently_missing(&current);
        let changed = !fresh.same_grammars(&current);
        tracing::debug!(target: "codemark::registry", changed, "re-scanned grammar cache");
        *current = fresh;
        if changed {
            GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        changed
    }

    /// How many times [`refresh`](Self::refresh) has changed the set of
    /// grammars in this process. Results computed with an older value may
    /// come from a grammar that is no longer the one answering.
    pub fn generation() -> u64 {
        GENERATION.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether `self` and `other` register the same grammars, loaded from the
    /// same files, for the same names and extensions.
    fn same_grammars(&self, other: &Self) -> bool {
        fn sources(map: &HashMap<String, Language>) -> HashMap<&str, Option<&std::path::Path>> {
            map.iter()
                .map(|(key, lang)| {
                    let wasm = match lang {
                        Language::Dynamic(dl) => Some(dl.wasm_path.as_path()),
                        _ => None,
                    };
                    (key.as_str(), wasm)
                })
                .collect()
        }
        self.stamps == other.stamps
            && sources(&self.by_name) == sources(&other.by_name)
            && sources(&self.by_extension) == sources(&other.by_extension)
    }

    /// Re-add grammars from `previous` that this (freshly scanned) registry is
    /// missing but whose on-disk grammar directory still exists — i.e. the fresh
    /// scan lost them to a transient FS state rather than an intentional removal.
    fn carry_forward_transiently_missing(&mut self, previous: &Self) {
        for (name_key, lang) in &previous.by_name {
            if self.by_name.contains_key(name_key) {
                continue;
            }
            let Language::Dynamic(dl) = lang else { continue };
            // `wasm_path` is `<cache>/<grammar-dir>/grammar.wasm`; the grammar is
            // only "transiently" missing if that directory is still present.
            let dir_present = dl.wasm_path.parent().is_some_and(|d| d.exists());
            if !dir_present {
                continue;
            }
            tracing::warn!(
                target: "codemark::registry",
                name = %dl.name,
                "keeping grammar across refresh: its manifest was momentarily unreadable"
            );
            self.by_name.insert(name_key.clone(), lang.clone());
            if let Some(stamp) = previous.stamps.get(name_key) {
                self.stamps.insert(name_key.clone(), *stamp);
            }
            for ext in &dl.extensions {
                let key = ext.to_lowercase();
                // Preserve resolution rules: don't displace a grammar that
                // already won this extension in the fresh scan. A built-in is
                // no longer a blocker — carrying the override forward is the
                // point, otherwise a transient manifest read would hand the
                // extension back to the built-in mid-session.
                if self.by_extension.contains_key(&key) {
                    continue;
                }
                self.by_extension.insert(key, lang.clone());
            }
        }
    }

    /// Look up a dynamic language by file extension (case-insensitive).
    pub fn from_extension(ext: &str) -> Option<Language> {
        GLOBAL_REGISTRY.read().expect("grammar registry lock poisoned").lookup_extension(ext)
    }

    /// Look up a dynamic language by name (case-insensitive).
    pub fn from_name(name: &str) -> Option<Language> {
        GLOBAL_REGISTRY.read().expect("grammar registry lock poisoned").lookup_name(name)
    }

    /// Instance-level extension lookup, behind the process-global
    /// [`from_extension`](Self::from_extension).
    ///
    /// Split out so resolution rules can be tested against a fixture registry
    /// built by [`discover_in`](Self::discover_in), rather than only against
    /// whatever grammars the developer running the tests has installed.
    fn lookup_extension(&self, ext: &str) -> Option<Language> {
        self.by_extension.get(&ext.to_lowercase()).cloned()
    }

    /// Instance-level name lookup — see [`lookup_extension`](Self::lookup_extension).
    fn lookup_name(&self, name: &str) -> Option<Language> {
        self.by_name.get(&name.to_lowercase()).cloned()
    }

    /// List all registered dynamic language names.
    pub fn dynamic_language_names() -> Vec<String> {
        GLOBAL_REGISTRY
            .read()
            .expect("grammar registry lock poisoned")
            .by_name
            .keys()
            .cloned()
            .collect()
    }

    /// List all registered dynamic languages.
    pub fn dynamic_languages() -> Vec<Language> {
        GLOBAL_REGISTRY
            .read()
            .expect("grammar registry lock poisoned")
            .by_name
            .values()
            .cloned()
            .collect()
    }
}

/// Restore installs left half-swapped by an interrupted `codemark languages add`.
///
/// The installer replaces `<cache>/<name>` by renaming it to `<cache>/.bak-<name>`
/// and then renaming the new dir into place. If the process dies between those
/// two renames, `<name>` is momentarily absent while `.bak-<name>` holds the
/// previous (complete) install. Here we move the backup back so the grammar is
/// discoverable again; a `.bak-<name>` whose `<name>` already exists is a
/// leftover from a *completed* swap and is just removed.
///
/// A grammar with a live `.lock-<name>` (an install currently mid-swap) is left
/// untouched: that same `<name>` absent + `.bak-<name>` present state is the
/// *normal* transient of an active swap, not a crash, and recovering it would
/// fight the installer and make a valid `languages add` fail.
fn recover_interrupted_installs(grammar_dir: &std::path::Path, lock_timeout: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(grammar_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = protocol::backup_name(&file_name.to_string_lossy()).map(str::to_string)
        else {
            continue;
        };

        // An install is mid-swap for this name — its transient state isn't ours
        // to recover. But a lock outliving a killed installer would wedge this
        // grammar forever, so treat a lock older than the install timeout as
        // orphaned: reap it and proceed with recovery.
        let lock_path = protocol::lock_path(grammar_dir, &name);
        if lock_path.exists() {
            if !protocol::lock_is_stale_after(&lock_path, lock_timeout) {
                continue;
            }
            let _ = std::fs::remove_file(&lock_path);
        }

        let target = grammar_dir.join(&name);
        if target.exists() {
            // The swap completed; this backup is just an uncleaned leftover.
            let _ = std::fs::remove_dir_all(entry.path());
        } else {
            // Swap was interrupted — restore the previous install.
            if std::fs::rename(entry.path(), &target).is_ok() {
                tracing::info!(
                    target: "codemark::registry",
                    name = %name,
                    "recovered grammar from an interrupted install"
                );
            }
        }
    }
}

/// Whether `name` matches a built-in static language (including aliases).
fn is_static_language_name(name: &str) -> bool {
    // Delegate to the built-in resolver so this can't drift from the actual
    // set of names/aliases (e.g. `rs`, `ts`) the static languages claim.
    Language::static_from_name(name).is_some()
}

/// Whether `ext` (without the dot) is claimed by a built-in language, so a
/// dynamic grammar registering it would be shadowed by the built-in in
/// [`Language::from_extension`] and never resolve.
fn is_static_extension(ext: &str) -> bool {
    Language::static_from_extension(ext).is_some()
}

/// The on-disk manifest format for a WASM grammar.
#[derive(Debug, Deserialize)]
struct Manifest {
    name: String,
    extensions: Vec<String>,
    profile: Option<Profile>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::languages::GrammarIdentity;

    /// Write a `<dir>/<name>/{manifest.json,grammar.wasm}` fixture. When
    /// `with_wasm` is false the `.wasm` is omitted so we can exercise the
    /// missing-grammar skip path.
    fn write_grammar(dir: &std::path::Path, name: &str, manifest: &str, with_wasm: bool) {
        let lang_dir = dir.join(name);
        std::fs::create_dir_all(&lang_dir).unwrap();
        std::fs::write(lang_dir.join("manifest.json"), manifest).unwrap();
        if with_wasm {
            std::fs::write(lang_dir.join("grammar.wasm"), b"\0asm").unwrap();
        }
    }

    /// A rescan of an untouched grammar cache must report "no change", or every
    /// caller would throw away (and recompile) its parsers on each refresh.
    #[test]
    fn same_grammars_detects_only_real_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let lua = r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#;
        write_grammar(tmp.path(), "lua", lua, true);
        let scan = || LanguageRegistry::discover_in(tmp.path()).unwrap();

        let before = scan();
        assert!(scan().same_grammars(&before), "an untouched cache is unchanged");

        // A reinstall rewrites grammar.wasm in place: same name, same path.
        std::fs::write(tmp.path().join("lua/grammar.wasm"), b"\0asm-rebuilt").unwrap();
        let reinstalled = scan();
        assert!(!reinstalled.same_grammars(&before), "a rewritten grammar.wasm is a change");

        write_grammar(
            tmp.path(),
            "ruby",
            r#"{ "name": "ruby", "extensions": ["rb"], "profile": {} }"#,
            true,
        );
        let added = scan();
        assert!(!added.same_grammars(&reinstalled), "an added grammar is a change");

        std::fs::remove_dir_all(tmp.path().join("ruby")).unwrap();
        assert!(!scan().same_grammars(&added), "a removed grammar is a change");
    }

    #[test]
    fn discover_registers_valid_grammar_by_name_and_extension() {
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "lua",
            r#"{ "name": "lua", "extensions": ["lua", "LUA"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();

        // Name lookup is exact; extension lookup is case-insensitive.
        assert_eq!(reg.by_name.get("lua").map(|l| l.name()), Some("lua"));
        assert!(reg.by_extension.contains_key("lua"));
        // Extensions are lowercased on insert, so "LUA" collapses onto "lua".
        assert_eq!(reg.by_extension.get("lua").map(|l| l.name()), Some("lua"));
        assert!(!reg.by_extension.contains_key("LUA"));
    }

    /// A partial override makes creation and resolution disagree about which
    /// grammar a bookmark's language name refers to — issue #244.
    ///
    /// A dynamic `dart` claiming only `.dartx` leaves a `.dart` file resolving
    /// to the *built-in* at creation time, which stores `"dart"`. That name
    /// later resolves to the *dynamic* grammar, so the stored query runs
    /// against a grammar other than the one that generated it. The two lookups
    /// are each internally consistent; they diverge only for an extension the
    /// override does not claim.
    #[test]
    fn a_partial_override_makes_name_and_extension_lookup_disagree() {
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "dart",
            r#"{ "name": "dart", "extensions": ["dartx"], "profile": {} }"#,
            true,
        );
        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();

        // `.dart` is unclaimed by the override, so extension lookup falls
        // through to the built-in — which is the correct grammar for the file.
        assert!(reg.lookup_extension("dart").is_none(), "override must not claim .dart");
        let at_creation = Language::static_from_extension("dart").expect("built-in claims .dart");
        assert!(matches!(at_creation, Language::Dart));

        // But the name it stores resolves to the dynamic grammar. Both are
        // called "dart", so comparing names cannot tell them apart —
        // which is precisely why a name is not an identity.
        let at_resolution = reg.lookup_name("dart").expect("override claims the name");
        assert!(matches!(at_resolution, Language::Dynamic(_)));
        assert_eq!(at_creation.name(), at_resolution.name());

        // The identity does distinguish them, and is what the bookmark records.
        assert_eq!(at_creation.identity(), GrammarIdentity::Builtin);
        assert_eq!(at_resolution.identity(), GrammarIdentity::Dynamic);
        assert_ne!(at_creation.identity(), at_resolution.identity());

        // And `from_identity` is what turns that record back into the right
        // grammar: a bookmark recording `Builtin` resolves to the built-in even
        // with an override owning the name. (Exercised against the real
        // function, hence the process-global registry — so it must tolerate a
        // machine that genuinely has a `dart` override installed, where the
        // dynamic answer is the correct one.)
        let pinned = Language::from_identity("dart", GrammarIdentity::Builtin).unwrap();
        assert_eq!(pinned.identity(), GrammarIdentity::Builtin, "Builtin must stay built-in");
        assert!(matches!(pinned, Language::Dart));
    }

    #[test]
    fn discover_skips_dot_prefixed_staging_dirs() {
        // A `.staging-*` dir written mid-install must not be scanned as a grammar.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            ".staging-lua-123",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(reg.by_name.is_empty());
        assert!(reg.by_extension.is_empty());
    }

    #[test]
    fn discover_recovers_backup_when_target_missing() {
        // Simulate an install interrupted mid-swap: `.bak-lua` holds the previous
        // install and `lua` is absent. Discovery must restore it and register it.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            ".bak-lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        assert!(!tmp.path().join("lua").exists());

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(tmp.path().join("lua").join("manifest.json").exists());
        assert!(!tmp.path().join(".bak-lua").exists());
        assert_eq!(reg.by_name.get("lua").map(|l| l.name()), Some("lua"));
    }

    #[test]
    fn discover_leaves_backup_untouched_while_install_lock_is_held() {
        // `<name>` absent + `.bak-<name>` present is the normal transient of an
        // active swap; a live `.lock-<name>` means recovery must not interfere.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            ".bak-lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        std::fs::write(tmp.path().join(".lock-lua"), b"").unwrap();

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        // Backup left in place (installer will finish the swap); not restored.
        assert!(tmp.path().join(".bak-lua").exists());
        assert!(!tmp.path().join("lua").exists());
        assert!(reg.by_name.is_empty());
    }

    #[test]
    fn recovery_reaps_orphaned_lock_and_restores() {
        // An installer killed after move-aside leaves both `.bak-lua` and a stale
        // `.lock-lua`. With a zero timeout every lock reads as orphaned, so
        // recovery reaps it and restores the grammar rather than skipping forever.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            ".bak-lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        std::fs::write(tmp.path().join(".lock-lua"), b"").unwrap();

        recover_interrupted_installs(tmp.path(), std::time::Duration::ZERO);
        assert!(!tmp.path().join(".lock-lua").exists(), "stale lock reaped");
        assert!(tmp.path().join("lua").join("manifest.json").exists(), "grammar recovered");
    }

    #[test]
    fn discover_removes_stale_backup_when_target_present() {
        // A `.bak-lua` left over from a *completed* swap (its `lua` exists) is
        // just cleaned up, not restored over the current install.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        write_grammar(
            tmp.path(),
            ".bak-lua",
            r#"{ "name": "lua", "extensions": ["old"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(!tmp.path().join(".bak-lua").exists());
        assert!(reg.by_extension.contains_key("lua"));
        assert!(!reg.by_extension.contains_key("old"));
    }

    // A grammar may now deliberately replace a built-in — that is how a
    // bundled language gets unbundled — so it registers rather than being
    // skipped. Installing one requires `--override-builtin`; by the time a
    // manifest is on disk the decision has been made.
    #[test]
    fn discover_registers_a_grammar_overriding_a_builtin() {
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "dart",
            r#"{ "name": "Dart", "extensions": ["dart"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert_eq!(reg.by_name.get("dart").map(|l| l.name()), Some("Dart"));
        assert!(reg.by_extension.contains_key("dart"));
    }

    #[test]
    fn discover_skips_grammar_missing_wasm() {
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            false, // no grammar.wasm
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(reg.by_name.is_empty());
    }

    #[test]
    fn discover_skips_invalid_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(tmp.path(), "broken", "{ not valid json", true);

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(reg.by_name.is_empty());
    }

    #[test]
    fn discover_skips_grammar_dir_missing_manifest() {
        // A dir with grammar.wasm but no manifest.json is a half-installed
        // grammar: it's skipped (not registered) but the warning branch is
        // exercised so the user isn't left with no feedback.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("orphan");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("grammar.wasm"), b"\0asm").unwrap();
        // no manifest.json

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(reg.by_name.is_empty());
        assert!(reg.by_extension.is_empty());
    }

    #[test]
    fn discover_parses_manifest_profile_landmarks() {
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "lua",
            r#"{
                "name": "lua",
                "extensions": ["lua"],
                "profile": { "landmark_kinds": ["local_function_declaration"] }
            }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        let lang = reg.by_name.get("lua").expect("lua registered");
        assert!(lang.profile().landmark_kinds.iter().any(|k| k == "local_function_declaration"));
    }

    #[test]
    fn duplicate_extension_resolves_deterministically_to_first_by_sorted_path() {
        // Two grammars claim ".foo". Entries are scanned in sorted path order,
        // so "aaa" wins over "zzz" regardless of filesystem iteration order,
        // and the same extension always selects the same grammar.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "zzz",
            r#"{ "name": "zzz", "extensions": ["foo"], "profile": {} }"#,
            true,
        );
        write_grammar(
            tmp.path(),
            "aaa",
            r#"{ "name": "aaa", "extensions": ["foo"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        // Both names still register; only the extension conflict is resolved.
        assert!(reg.by_name.contains_key("aaa"));
        assert!(reg.by_name.contains_key("zzz"));
        assert_eq!(reg.by_extension.get("foo").map(|l| l.name()), Some("aaa"));
    }

    #[test]
    fn duplicate_name_keeps_first_by_sorted_path() {
        // Two grammars declare the same name under different directories. The
        // first by sorted path ("a_dir") wins name lookup, matching extension
        // resolution so creation and resolution can't diverge.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "b_dir",
            r#"{ "name": "dup", "extensions": ["bbb"], "profile": {} }"#,
            true,
        );
        write_grammar(
            tmp.path(),
            "a_dir",
            r#"{ "name": "dup", "extensions": ["aaa"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        // "dup" registers exactly once. The first grammar (a_dir, extension
        // "aaa") wins; the duplicate's "bbb" extension is never registered
        // because the whole duplicate entry is skipped.
        assert!(reg.by_name.contains_key("dup"));
        assert!(reg.by_extension.contains_key("aaa"));
        assert!(!reg.by_extension.contains_key("bbb"));
    }

    #[test]
    fn duplicate_name_is_case_insensitive() {
        // `Lua` and `lua` name the same language. The first by sorted path
        // ("a_dir" → "Lua") wins and the case-variant duplicate is skipped, so
        // its extension never registers and name lookup stays consistent.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "a_dir",
            r#"{ "name": "Lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        write_grammar(
            tmp.path(),
            "b_dir",
            r#"{ "name": "lua", "extensions": ["luau"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        // Keyed case-insensitively, so both names collapse to one entry, keeping
        // the original-case display name "Lua". The duplicate's extension is
        // dropped along with the skipped entry.
        assert_eq!(reg.by_name.len(), 1);
        assert_eq!(reg.by_name.get("lua").map(|l| l.name()), Some("Lua"));
        assert!(reg.by_extension.contains_key("lua"));
        assert!(!reg.by_extension.contains_key("luau"));
    }

    #[test]
    fn discover_in_returns_none_for_unreadable_directory() {
        // A path that isn't a readable directory (here, one that doesn't exist)
        // yields None so `refresh` can distinguish "couldn't scan" from "empty"
        // and avoid blanking a working registry.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        assert!(LanguageRegistry::discover_in(&missing).is_none());
    }

    #[test]
    fn carry_forward_keeps_grammar_whose_manifest_went_transiently_bad() {
        // A grammar registered previously, then a refresh where its manifest is
        // momentarily unreadable/malformed but the directory (and wasm) remain.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        let previous = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(previous.by_name.contains_key("lua"));

        // Corrupt the manifest in place (dir + grammar.wasm still present).
        std::fs::write(tmp.path().join("lua").join("manifest.json"), "{ not json").unwrap();
        let mut fresh = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(fresh.by_name.is_empty(), "fresh scan drops the corrupt grammar");

        fresh.carry_forward_transiently_missing(&previous);
        assert_eq!(fresh.by_name.get("lua").map(|l| l.name()), Some("lua"));
        assert!(fresh.by_extension.contains_key("lua"));
    }

    #[test]
    fn carry_forward_drops_grammar_whose_directory_was_removed() {
        // An intentional removal (directory gone) must NOT be carried forward.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "lua",
            r#"{ "name": "lua", "extensions": ["lua"], "profile": {} }"#,
            true,
        );
        let previous = LanguageRegistry::discover_in(tmp.path()).unwrap();

        std::fs::remove_dir_all(tmp.path().join("lua")).unwrap();
        let mut fresh = LanguageRegistry::discover_in(tmp.path()).unwrap();
        fresh.carry_forward_transiently_missing(&previous);
        assert!(fresh.by_name.is_empty(), "removed grammar stays removed");
    }

    #[test]
    fn is_static_language_name_is_case_insensitive() {
        assert!(is_static_language_name("Dart"));
        assert!(is_static_language_name("DART"));
        assert!(!is_static_language_name("lua"));
        assert!(!is_static_language_name("ruby"));
    }

    /// Since 0.8.0 only Dart is compiled in. The languages that were unbundled
    /// — and their old aliases — are ordinary registry names now, so a dynamic
    /// grammar is free to claim them.
    #[test]
    fn unbundled_languages_are_no_longer_static() {
        for name in ["rust", "rs", "python", "py", "typescript", "ts", "tsx", "csharp", "cs"] {
            assert!(!is_static_language_name(name), "{name} should not be built in");
        }
        for ext in ["rs", "py", "ts", "tsx", "swift", "go", "java", "cs"] {
            assert!(!is_static_extension(ext), ".{ext} should not be built in");
        }
    }

    #[test]
    fn discover_registers_a_grammar_named_after_a_builtin_alias() {
        // `rs` aliases built-in Rust. It used to be dropped as unresolvable;
        // now `Language::from_str` prefers the dynamic grammar, so it resolves.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "rs_grammar",
            r#"{ "name": "rs", "extensions": ["myrs"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert_eq!(reg.by_name.get("rs").map(|l| l.name()), Some("rs"));
        assert!(reg.by_extension.contains_key("myrs"));
    }

    #[test]
    fn discover_registers_an_extension_owned_by_a_builtin() {
        // Claiming `.rs` is no longer a dead mapping: `from_extension` prefers
        // the dynamic grammar, which is what lets a registry grammar take over
        // for a built-in that has been unbundled.
        let tmp = tempfile::tempdir().unwrap();
        write_grammar(
            tmp.path(),
            "rusty",
            r#"{ "name": "rusty", "extensions": ["rs", "rusty"], "profile": {} }"#,
            true,
        );

        let reg = LanguageRegistry::discover_in(tmp.path()).unwrap();
        assert!(reg.by_name.contains_key("rusty"));
        assert_eq!(reg.by_extension.get("rs").map(|l| l.name()), Some("rusty"));
        assert!(reg.by_extension.contains_key("rusty"));
    }
}

#[cfg(test)]
mod notice_tests {
    /// Grammar discovery, loading and the registry client must report through
    /// `tracing`, never the terminal: the TUI runs all of them (`refresh()` on
    /// every `FocusGained`, installs from the Languages tab), and stray output
    /// lands on the alternate screen mid-render.
    ///
    /// Scans the non-test part of each module's source, so a future `eprintln!`
    /// fails here rather than in someone's terminal. The macro names are
    /// assembled at runtime so this test does not match itself.
    #[test]
    fn grammar_code_writes_nothing_to_the_terminal() {
        let banned = ["eprint", "print"].map(|stem| format!("{stem}ln!"));
        let sources = [
            ("parser/registry.rs", include_str!("registry.rs")),
            ("parser/languages.rs", include_str!("languages.rs")),
            ("grammar/mod.rs", include_str!("../grammar/mod.rs")),
            ("grammar/registry_source.rs", include_str!("../grammar/registry_source.rs")),
        ];
        let mut offenders = Vec::new();
        for (file, source) in sources {
            // Test modules may print (fixture-skip notes); production code may not.
            let production = source.split("\n#[cfg(test)]").next().unwrap_or(source);
            for (i, line) in production.lines().enumerate() {
                let code = line.split("//").next().unwrap_or("").trim();
                if banned.iter().any(|m| code.contains(m.as_str())) {
                    offenders.push(format!("  {file}:{}: {}", i + 1, line.trim()));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "grammar code must report through `tracing`, because the TUI runs it:\n{}",
            offenders.join("\n")
        );
    }
}
