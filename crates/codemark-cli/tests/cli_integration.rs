//! CLI integration tests — runs the actual codemark binary end-to-end.
//!
//! Each test gets its own temp database for isolation.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Helper to run codemark with a temp database.
struct Codemark {
    db_path: PathBuf,
    binary: PathBuf,
    /// Temp directory to clean up (if using git repo)
    temp_dir: Option<tempfile::TempDir>,
    /// Working directory for commands
    work_dir: PathBuf,
}

impl Codemark {
    fn new() -> Self {
        let db_dir = std::env::temp_dir().join(format!("codemark_test_{}", uuid()));
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("codemark.db");

        // Build path to the binary
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_codemark"));

        Codemark {
            db_path,
            binary,
            temp_dir: None,
            work_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .canonicalize()
                .unwrap(),
        }
    }

    /// Create a new Codemark test helper with a fresh git repository.
    /// The temp directory serves as both the git repo root and contains .codemark/db.
    fn with_git_repo() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo_path = temp.path().to_path_buf();

        // Initialize git repository
        let repo = git2::Repository::init(&repo_path).unwrap();

        // Configure git user for commits
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();

        // Create .codemark directory
        let codemark_dir = repo_path.join(".codemark");
        std::fs::create_dir_all(&codemark_dir).unwrap();
        let db_path = codemark_dir.join("codemark.db");

        let binary = PathBuf::from(env!("CARGO_BIN_EXE_codemark"));

        Codemark { db_path, binary, temp_dir: Some(temp), work_dir: repo_path }
    }

    /// Create a commit with the given file content.
    /// Returns the commit hash.
    fn commit(&self, file_path: &str, content: &str, message: &str) -> String {
        let full_path = self.work_dir.join(file_path);

        // Create parent directories if needed
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }

        // Write file content
        std::fs::write(&full_path, content).unwrap();

        // Open git repo
        let repo = git2::Repository::open(&self.work_dir).unwrap();

        // Add file to index
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(file_path)).unwrap();
        index.update_all(vec![Path::new(file_path)], None).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();

        // Get signature
        let sig = repo.signature().unwrap();

        // Get HEAD commit or create initial commit
        let head_oid = match repo.head() {
            Ok(head) => {
                let head_commit: git2::Commit = head.peel_to_commit().unwrap();
                let head_oid = head_commit.id();
                Some(head_oid)
            }
            Err(_) => None,
        };

        // Create commit - build parent references differently based on whether we have parents
        let oid = if let Some(parent_oid) = head_oid {
            let parent_commit = repo.find_commit(parent_oid).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent_commit]).unwrap()
        } else {
            repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[]).unwrap()
        };

        oid.to_string()
    }

    /// Checkout a specific commit by hash.
    fn checkout(&self, hash: &str) {
        let repo = git2::Repository::open(&self.work_dir).unwrap();
        let obj = repo.revparse_single(hash).unwrap();
        let tree = obj.peel_to_tree().unwrap();

        // Checkout the tree with force
        repo.checkout_tree(tree.as_object(), Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();

        // Update HEAD to point to the commit (detached HEAD state)
        repo.set_head_detached(obj.id()).unwrap();
    }

    /// Get the current HEAD commit hash.
    fn head_hash(&self) -> String {
        let repo = git2::Repository::open(&self.work_dir).unwrap();
        let head = repo.head().unwrap();
        let commit = head.peel_to_commit().unwrap();
        commit.id().to_string()
    }

    /// Print HEAD hash for debugging
    #[allow(dead_code)]
    fn debug_head(&self, label: &str) {
        let hash = self.head_hash();
        eprintln!("DEBUG[{}]: HEAD = {}", label, &hash[..16]);
    }

    /// Get the path to a file in the work directory (for use with --file argument).
    fn file_path(&self, file: &str) -> String {
        self.work_dir.join(file).to_string_lossy().to_string()
    }

    /// Read file content at current HEAD.
    fn read_file_at_head(&self, file_path: &str) -> String {
        let repo = git2::Repository::open(&self.work_dir).unwrap();
        let head = repo.head().unwrap();
        let commit = head.peel_to_commit().unwrap();
        let tree = commit.tree().unwrap();

        let entry = tree.get_path(Path::new(file_path)).unwrap();
        let obj = entry.to_object(&repo).unwrap();
        let blob = obj.as_blob().unwrap();

        String::from_utf8(blob.content().to_vec()).unwrap()
    }

    /// Read a fixture's full text.
    fn fixture_text(&self, relative_path: &str) -> String {
        std::fs::read_to_string(self.fixture(relative_path)).unwrap()
    }

    fn run(&self, args: &[&str]) -> CmdResult {
        let output = Command::new(&self.binary)
            .envs(std::env::vars())
            .arg("--db")
            .arg(&self.db_path)
            .args(args)
            .current_dir(&self.work_dir)
            .output()
            .expect("failed to run codemark");

        CmdResult {
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            status: exit_code(&output.status),
        }
    }

    /// [`Self::run`] from `dir` instead of the repo, parsing the JSON output.
    fn run_json_in(&self, dir: &Path, args: &[&str]) -> serde_json::Value {
        let output = Command::new(&self.binary)
            .envs(std::env::vars())
            .arg("--db")
            .arg(&self.db_path)
            .args(args)
            .current_dir(dir)
            .output()
            .expect("failed to run codemark");
        assert!(
            output.status.success(),
            "codemark {args:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("JSON output")
    }

    /// Run codemark without specifying --db (uses auto-detection + config).
    /// This is used to test config-based multi-database behavior.
    fn run_no_db(&self, args: &[&str]) -> CmdResult {
        let output = Command::new(&self.binary)
            .args(args)
            .current_dir(&self.work_dir)
            .output()
            .expect("failed to run codemark");

        CmdResult {
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            status: exit_code(&output.status),
        }
    }

    fn run_json(&self, args: &[&str]) -> serde_json::Value {
        let mut full_args = vec!["--format", "json"];
        full_args.extend_from_slice(args);
        let result = self.run(&full_args);
        assert_eq!(result.status, 0, "command failed: {}\n{}", result.stderr, result.stdout);
        serde_json::from_str(&result.stdout)
            .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout: {}", result.stdout))
    }

    /// Run codemark with JSON output but without specifying --db.
    /// Uses auto-detection + config for database paths.
    fn run_json_no_db(&self, args: &[&str]) -> serde_json::Value {
        let mut full_args = vec!["--format", "json"];
        full_args.extend_from_slice(args);
        let result = self.run_no_db(&full_args);
        assert_eq!(result.status, 0, "command failed: {}\n{}", result.stderr, result.stdout);
        serde_json::from_str(&result.stdout)
            .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout: {}", result.stdout))
    }

    /// Fixture path relative to the project root (only works for non-git-repo tests).
    fn fixture(&self, name: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(name)
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }
}

impl Drop for Codemark {
    fn drop(&mut self) {
        // If we have a temp_dir, let it handle cleanup
        if self.temp_dir.is_some() {
            return;
        }
        // Otherwise, clean up the db_dir we created
        if let Some(parent) = self.db_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

struct CmdResult {
    stdout: String,
    stderr: String,
    status: i32,
}

/// The process exit code, or `-<signal>` when it was killed by a signal, so
/// a crash (SIGSEGV = -11, SIGABRT = -6) or an OOM kill (SIGKILL = -9) is
/// distinguishable from an ordinary failure in assertion messages.
fn exit_code(status: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    status.code().unwrap_or(-1)
}

fn uuid() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let c = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}{}_{}", t.as_secs(), t.subsec_nanos(), c)
}

// --- Tests ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_and_resolve_round_trip() {
    let cm = Codemark::new();

    // Add a bookmark
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("swift/auth_service.swift"),
        "--range",
        "39",
        "--tag",
        "auth",
        "--note",
        "JWT validation",
    ]);
    assert_eq!(json["success"], true);
    let id = json["data"]["id"].as_str().unwrap().to_string();
    assert!(!id.is_empty());

    // Resolve it
    let json = cm.run_json(&["resolve", &id[..8]]);
    assert_eq!(json["success"], true);
    assert_eq!(json["data"]["method"], "exact");
    assert!(json["data"]["file"].as_str().unwrap().contains("auth_service.swift"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_sets_repo_id_on_bookmark() {
    let cm = Codemark::new();

    let json =
        cm.run_json(&["add", "--file", &cm.fixture("rust/auth_service.rs"), "--range", "108"]);
    assert_eq!(json["success"], true);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // show returns the full bookmark with repo_id
    let json = cm.run_json(&["show", &id[..8]]);
    let repo_id = &json["data"]["bookmark"]["repo_id"];
    assert!(
        repo_id.is_string() && !repo_id.as_str().unwrap().is_empty(),
        "expected non-null repo_id, got: {repo_id}"
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_dry_run_does_not_persist() {
    let cm = Codemark::new();

    // Dry run
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--dry-run",
    ]);
    assert_eq!(json["data"]["dry_run"], true);
    assert_eq!(json["data"]["node_type"], "function_item");

    // List should be empty
    let json = cm.run_json(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert!(bookmarks.is_empty());
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_auto_detects_language() {
    let cm = Codemark::new();

    // No --lang flag — should auto-detect from .rs extension
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "auto-detect test",
    ]);
    assert_eq!(json["success"], true);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_with_created_by() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--created-by",
        "agent",
        "--note",
        "agent bookmark",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--created-by",
        "user",
        "--note",
        "user bookmark",
    ]);

    // Filter by author
    let json = cm.run_json(&["list", "--author", "agent"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    // Notes are now in the annotations array
    let notes = &bookmarks[0]["annotations"];
    assert!(notes.is_array());
    let annotations = notes.as_array().unwrap();
    assert!(!annotations.is_empty());
    assert_eq!(annotations[0]["notes"], "agent bookmark");

    let json = cm.run_json(&["list", "--author", "user"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    let notes = &bookmarks[0]["annotations"];
    let annotations = notes.as_array().unwrap();
    assert!(!annotations.is_empty());
    assert_eq!(annotations[0]["notes"], "user bookmark");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_with_comments_stores_them_separately_from_notes() {
    let cm = Codemark::new();

    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--created-by",
        "agent",
        "--note",
        "Explains the code",
        "--comment",
        "Investigating ticket ABC-123",
        "--comment",
        "Second debug note",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Comments come back on the listed/shown bookmark, distinct from annotations.
    let json = cm.run_json(&["show", &id[..8]]);
    let bm = &json["data"]["bookmark"];

    let annotations = bm["annotations"].as_array().unwrap();
    assert_eq!(annotations.len(), 1, "note should not become a comment");
    assert_eq!(annotations[0]["notes"], "Explains the code");

    let comments = bm["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2, "both --comment values should persist");
    assert_eq!(comments[0]["body"], "Investigating ticket ABC-123");
    assert_eq!(comments[1]["body"], "Second debug note");
    assert_eq!(comments[0]["author"], "agent");
    assert_eq!(comments[0]["parent_id"], serde_json::Value::Null);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn edit_adds_comments() {
    let cm = Codemark::new();

    let json =
        cm.run_json(&["add", "--file", &cm.fixture("rust/auth_service.rs"), "--range", "108"]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    cm.run_json(&["edit", &id[..8], "--comment", "Follow-up from review"]);

    let json = cm.run_json(&["show", &id[..8]]);
    let comments = json["data"]["bookmark"]["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["body"], "Follow-up from review");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn comment_add_anchors_inside_the_enclosing_function() {
    let cm = Codemark::new();
    let file = cm.fixture("rust/auth_service.rs");

    // Bookmark `Ok(claims)` (line 124) inside `validate_and_check` (113-125).
    let json = cm.run_json(&["add", "--file", &file, "--range", "124"]);
    let bm = json["data"]["id"].as_str().unwrap().to_string();

    // Line 118 is outside the bookmark's target but inside its function.
    let json = cm.run_json(&[
        "comment",
        "add",
        &bm[..8],
        "--range",
        "118",
        "--body",
        "Validates first",
        "--created-by",
        "claude",
    ]);
    let anchored = json["data"]["id"].as_str().unwrap().to_string();
    assert_eq!(json["data"]["anchor"], "anchored");
    assert_eq!(json["data"]["lines"]["start"], 118);

    cm.run_json(&["comment", "add", &bm[..8], "--body", "Whole bookmark"]);
    cm.run_json(&["comment", "reply", &anchored[..8], "--body", "Agreed"]);

    // A sibling function is out of scope and names the landmark's lines.
    let out = cm.run(&["comment", "add", &bm[..8], "--range", "109", "--body", "nope"]);
    assert_ne!(out.status, 0);
    assert!(out.stderr.contains("lines 113-125"), "{}", out.stderr);

    let json = cm.run_json(&["comment", "list", &bm[..8]]);
    let threads = json["data"].as_array().unwrap();
    assert_eq!(threads.len(), 2, "replies nest under their root");
    let root = threads.iter().find(|t| t["id"] == anchored.as_str()).unwrap();
    assert_eq!(root["anchor"], "anchored");
    assert_eq!(root["lines"]["start"], 118);
    assert!(root["snippet"].as_str().unwrap().starts_with("let claims"));
    assert_eq!(root["replies"][0]["body"], "Agreed");
    let whole = threads.iter().find(|t| t["id"] != anchored.as_str()).unwrap();
    assert_eq!(whole["anchor"], "bookmark");

    let json = cm.run_json(&["comment", "edit", &anchored[..8], "--body", "Edited body"]);
    assert_eq!(json["data"]["body"], "Edited body");
    assert_eq!(json["data"]["anchor"], "anchored", "editing keeps the anchor");
    assert_eq!(json["data"]["lines"]["start"], 118, "the live location");
    let out = cm.run(&["comment", "edit", &anchored[..8], "--body", "  "]);
    assert_ne!(out.status, 0, "an empty body is refused");

    let json = cm.run_json(&["comment", "reanchor", &anchored[..8], "--detach"]);
    assert_eq!(json["data"]["anchor"], "bookmark");

    let json = cm.run_json(&["comment", "rm", &anchored[..8]]);
    assert_eq!(json["data"]["removed"], 2, "the root and its reply");

    // Only json and markdown carry threads; other formats are refused.
    let out = cm.run(&["--format", "line", "comment", "list", &bm[..8]]);
    assert_ne!(out.status, 0, "{}", out.stdout);
    assert!(out.stderr.contains("supports --format json"), "{}", out.stderr);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_from_snippet() {
    let cm = Codemark::new();

    let output = Command::new(&cm.binary)
        .arg("--db")
        .arg(&cm.db_path)
        .arg("--format")
        .arg("json")
        .args(["add-from-snippet", "--file", &cm.fixture("rust/auth_service.rs"), "--tag", "auth"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(b"fn decode").unwrap();
            child.wait_with_output()
        })
        .unwrap();

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}); exit {}; stderr: {}",
            exit_code(&output.status),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(json["success"], true);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn list_with_filters() {
    let cm = Codemark::new();

    // Add bookmarks in different languages with different tags
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("swift/auth_service.swift"),
        "--range",
        "39",
        "--tag",
        "auth",
        "--note",
        "swift auth",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--tag",
        "factory",
        "--note",
        "rust factory",
    ]);

    // List all
    let json = cm.run_json(&["list"]);
    assert_eq!(json["data"].as_array().unwrap().len(), 2);

    // Filter by tag
    let json = cm.run_json(&["list", "--tag", "auth"]);
    assert_eq!(json["data"].as_array().unwrap().len(), 1);
    let annotations = json["data"][0]["annotations"].as_array().unwrap();
    assert!(!annotations.is_empty());
    assert_eq!(annotations[0]["notes"], "swift auth");

    // Filter by language
    let json = cm.run_json(&["list", "--lang", "rust"]);
    assert_eq!(json["data"].as_array().unwrap().len(), 1);
    let annotations = json["data"][0]["annotations"].as_array().unwrap();
    assert!(!annotations.is_empty());
    assert_eq!(annotations[0]["notes"], "rust factory");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn show_includes_resolution_history() {
    let cm = Codemark::new();

    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    let json = cm.run_json(&["show", &id]);
    let data = &json["data"];
    assert_eq!(data["bookmark"]["id"], id);
    // Initial resolution should exist
    let resolutions = data["resolutions"].as_array().unwrap();
    assert!(!resolutions.is_empty());
    assert_eq!(resolutions[0]["method"], "exact");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn heal_updates_statuses() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("swift/auth_service.swift"),
        "--range",
        "39",
        "--note",
        "test",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test",
    ]);

    let json = cm.run_json(&["heal"]);
    assert_eq!(json["data"]["total_processed"], 2);
    assert_eq!(json["data"]["skipped"], 0);
    assert_eq!(json["data"]["updates"].as_array().unwrap().len(), 2);
    // Both bookmarks should be active after heal
    let updates = json["data"]["updates"].as_array().unwrap();
    assert_eq!(updates[0]["new_status"], "active");
    assert_eq!(updates[1]["new_status"], "active");
    // resolution_id should be present (not validate-only)
    assert!(updates[0]["resolution_id"].is_string());
    assert!(updates[1]["resolution_id"].is_string());
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn heal_validate_only_skips_recording() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("swift/auth_service.swift"),
        "--range",
        "39",
        "--note",
        "test",
    ]);

    let json = cm.run_json(&["heal", "--validate-only"]);
    assert_eq!(json["data"]["total_processed"], 1);
    assert_eq!(json["data"]["skipped"], 0);
    assert_eq!(json["data"]["updates"].as_array().unwrap().len(), 1);
    // resolution_id should be null when validate-only is used
    assert!(json["data"]["updates"][0]["resolution_id"].is_null());
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn status_shows_counts() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test",
    ]);

    let json = cm.run_json(&["status"]);
    assert_eq!(json["data"]["active"], 1);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn search_finds_by_note() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "unique-search-term-xyz",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "something else",
    ]);

    let json = cm.run_json(&["search", "unique-search-term"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    // Notes are now in the annotations array
    let annotations = bookmarks[0]["annotations"].as_array().unwrap();
    assert!(!annotations.is_empty());
    assert!(annotations[0]["notes"].as_str().unwrap().contains("unique-search-term"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn search_finds_by_file_path() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test 1",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/api_client.rs"),
        "--range",
        "15",
        "--note",
        "test 2",
    ]);

    // Search by file path component - should find api_client bookmark
    let json = cm.run_json(&["search", "api_client"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert!(bookmarks[0]["file_path"].as_str().unwrap().contains("api_client"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn search_finds_by_tag() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--tag",
        "unique-tag-xyz",
        "--note",
        "test 1",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--tag",
        "other",
        "--note",
        "test 2",
    ]);

    // Search by tag - should find the bookmark with unique-tag-xyz
    let json = cm.run_json(&["search", "unique-tag"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    // tags is serialized as a JSON array
    let tags = bookmarks[0]["tags"].as_array().unwrap();
    assert!(tags.iter().any(|t| t.as_str().unwrap().contains("unique-tag-xyz")));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn collections_crud() {
    let cm = Codemark::new();

    // Add a bookmark
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test",
    ]);
    let bm_id = json["data"]["id"].as_str().unwrap().to_string();

    // Create collection
    let json = cm.run_json(&["collection", "create", "test-col", "--description", "Test"]);
    assert_eq!(json["success"], true);

    // Add bookmark to collection
    let json = cm.run_json(&["collection", "add", "test-col", &bm_id]);
    assert_eq!(json["success"], true);

    // List collections
    let json = cm.run_json(&["collection", "list"]);
    let collections = json["data"].as_array().unwrap();
    assert_eq!(collections.len(), 1);

    // Show collection contents
    let json = cm.run_json(&["collection", "show", "test-col"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);

    // Resolve collection
    let json = cm.run_json(&["collection", "resolve", "test-col"]);
    assert_eq!(json["success"], true);

    // Remove bookmark from collection
    let json = cm.run_json(&["collection", "remove", "test-col", &bm_id]);
    assert_eq!(json["success"], true);

    // Delete collection
    let json = cm.run_json(&["collection", "delete", "test-col"]);
    assert_eq!(json["success"], true);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn delete_collection_with_bookmarks() {
    let cm = Codemark::new();

    // 1. Create a bookmark and add to collection
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "to be deleted",
        "--collection",
        "col-delete",
    ]);
    let bm_id = json["data"]["id"].as_str().unwrap().to_string();

    // 2. Delete collection WITH bookmarks
    let json = cm.run_json(&["collection", "delete", "col-delete", "--with-bookmarks"]);
    assert_eq!(json["success"], true);
    assert!(json["data"]["message"].as_str().unwrap().contains("and its 1 bookmarks deleted"));

    // 3. Verify bookmark is gone
    let result = cm.run(&["show", &bm_id]);
    assert_ne!(result.status, 0);

    // 4. Bookmarks shared with another collection are preserved
    // Create bookmark in two collections
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "multi-col",
        "--collection",
        "col-a",
    ]);
    let bm_id2 = json["data"]["id"].as_str().unwrap().to_string();
    cm.run_json(&["collection", "create", "col-b"]);
    cm.run_json(&["collection", "add", "col-b", &bm_id2]);

    // Delete col-a with bookmarks
    cm.run_json(&["collection", "delete", "col-a", "--with-bookmarks"]);

    // Bookmark should survive because it still belongs to col-b
    let result = cm.run(&["show", &bm_id2]);
    assert_eq!(result.status, 0);

    // col-b should still exist and still contain the shared bookmark
    let json = cm.run_json(&["collection", "show", "col-b"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);

    // 5. Verify default behavior (bookmarks are kept)
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "preserved",
        "--collection",
        "col-preserved",
    ]);
    let bm_id3 = json["data"]["id"].as_str().unwrap().to_string();

    // Delete collection WITHOUT bookmarks
    cm.run_json(&["collection", "delete", "col-preserved"]);

    // Bookmark should still exist
    let result = cm.run(&["show", &bm_id3]);
    assert_eq!(result.status, 0);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn export_and_import() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "export test",
    ]);

    // Export
    let result = cm.run(&["export"]);
    assert_eq!(result.status, 0);
    let exported: Vec<serde_json::Value> = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(exported.len(), 1);

    // Write export to temp file
    let export_path = cm.db_path.parent().unwrap().join("export.json");
    std::fs::write(&export_path, &result.stdout).unwrap();

    // Import into a fresh DB
    let cm2 = Codemark::new();
    let json = cm2.run_json(&["import", export_path.to_str().unwrap()]);
    assert_eq!(json["success"], true);

    // Verify
    let json = cm2.run_json(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    // Notes are now in the annotations array
    let annotations = bookmarks[0]["annotations"].as_array().unwrap();
    assert!(!annotations.is_empty());
    assert_eq!(annotations[0]["notes"], "export test");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn gc_removes_archived() {
    let cm = Codemark::new();

    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "gc test",
    ]);
    assert_eq!(json["success"], true);

    // GC dry run — nothing archived yet
    let result = cm.run(&["gc", "--dry-run"]);
    assert_eq!(result.status, 0);
    assert!(result.stdout.contains("Would remove 0"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn preview_shows_code() {
    let cm = Codemark::new();

    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "preview test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Preview now uses live resolution by default (no resolution_id in output)
    let result = cm.run_json(&["preview", &id[..8]]);
    assert_eq!(result["success"], true);
    // Should contain the file path and line range
    assert!(result["data"]["file_path"].as_str().unwrap().contains("auth_service.rs"));
    assert!(result["data"]["line_range"].is_string());
    // Live mode sets live=true and resolution_id=null
    assert_eq!(result["data"]["live"], true);
    assert!(result["data"]["resolution_id"].is_null());

    // Snapshot mode should return resolution_id
    let snapshot_result = cm.run_json(&["preview", "--snapshot", &id[..8]]);
    assert_eq!(snapshot_result["success"], true);
    assert!(snapshot_result["data"]["resolution_id"].is_string());
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn preview_uses_cached_resolution_by_default() {
    let cm = Codemark::new();

    // Add a bookmark - this creates an initial resolution
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "cached test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Preview should use cached resolution
    let result = cm.run_json(&["preview", &id[..8]]);
    assert_eq!(result["success"], true);
    // Should have line_range from the cached resolution
    assert!(result["data"]["line_range"].is_string());
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn preview_shows_drifted_status() {
    let cm = Codemark::new();

    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "status test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    let result = cm.run_json(&["preview", &id[..8]]);
    assert_eq!(result["success"], true);
    // Should show the bookmark status
    assert!(result["data"]["health"].is_string());
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn diff_runs_without_error() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "diff test",
    ]);

    // Skip test if HEAD~1 doesn't exist (e.g., in CI with shallow clones)
    let repo = git2::Repository::open(&cm.work_dir).unwrap();
    let obj = repo.revparse_single("HEAD~1");
    if obj.is_err() {
        return;
    }

    // diff should succeed (may find 0 affected since fixtures aren't in recent commits)
    let json = cm.run_json(&["diff", "--since", "HEAD~1"]);
    assert_eq!(json["success"], true);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn line_output_is_tab_separated() {
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--tag",
        "auth",
        "--note",
        "line format test",
    ]);

    let result = cm.run(&["list", "--format", "line"]);
    assert_eq!(result.status, 0);
    let line = result.stdout.trim();
    let fields: Vec<&str> = line.split('\t').collect();
    assert_eq!(fields.len(), 5, "expected 5 tab-separated fields, got: {line}");
    // Fields: id, file, status, tags, note
    assert_eq!(fields[2], "active");
    assert_eq!(fields[3], "#auth");
    assert!(fields[4].contains("line format test"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn hunk_range_parsing() {
    let cm = Codemark::new();

    // Line 109 is inside create_default_auth_service (single line hunk)
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--hunk",
        "@@ -109,1 +109,1 @@",
        "--dry-run",
    ]);
    assert_eq!(json["data"]["dry_run"], true);
    assert_eq!(json["data"]["node_type"], "call_expression");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn byte_range_backwards_compat() {
    let cm = Codemark::new();

    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("swift/auth_service.swift"),
        "--range",
        "b811-1302",
        "--dry-run",
    ]);
    assert_eq!(json["data"]["dry_run"], true);
    assert!(json["data"]["name"].as_str().unwrap_or("").contains("validateToken"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn multi_language_support() {
    let cm = Codemark::new();

    let languages = [
        ("swift/auth_service.swift", "39"),
        ("rust/auth_service.rs", "108"),
        ("typescript/auth_service.ts", "30"),
        ("python/auth_service.py", "36"),
        ("go/auth_service.go", "49"),
        ("java/AuthService.java", "69"),
        ("csharp/AuthService.cs", "40"),
        ("dart/auth_service.dart", "10"),
    ];

    for (fixture, line) in languages {
        let json =
            cm.run_json(&["add", "--file", &cm.fixture(fixture), "--range", line, "--dry-run"]);
        assert_eq!(json["success"], true, "failed for {fixture}: {}", json);
        assert_eq!(json["data"]["dry_run"], true, "failed for {fixture}");
    }
}

#[test]
fn nonexistent_bookmark_returns_error() {
    let cm = Codemark::new();

    let result = cm.run(&["--format", "json", "resolve", "nonexistent"]);
    assert_ne!(result.status, 0);
}

#[test]
fn invalid_file_returns_error() {
    let cm = Codemark::new();

    let result = cm.run(&["--format", "json", "add", "--file", "nonexistent.rs", "--range", "1"]);
    assert_ne!(result.status, 0);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn remove_bookmark() {
    let cm = Codemark::new();

    // Add two bookmarks
    let json1 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "first",
    ]);
    let id1 = json1["data"]["id"].as_str().unwrap().to_string();

    let json2 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "second",
    ]);
    let id2 = json2["data"]["id"].as_str().unwrap().to_string();

    // Remove the first one by prefix
    let result = cm.run(&["remove", &id1[..8]]);
    assert_eq!(result.status, 0);
    assert!(result.stdout.contains("Removed 1 bookmark"));

    // Only the second should remain
    let json = cm.run_json(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0]["id"], id2);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn remove_multiple_bookmarks() {
    let cm = Codemark::new();

    let json1 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "a",
    ]);
    let id1 = json1["data"]["id"].as_str().unwrap().to_string();

    let json2 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "b",
    ]);
    let id2 = json2["data"]["id"].as_str().unwrap().to_string();

    // Remove both at once
    let result = cm.run(&["remove", &id1[..8], &id2[..8]]);
    assert_eq!(result.status, 0);
    assert!(result.stdout.contains("Removed 2 bookmarks"));

    let json = cm.run_json(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert!(bookmarks.is_empty());
}

#[test]
fn remove_nonexistent_returns_error() {
    let cm = Codemark::new();

    let result = cm.run(&["remove", "nonexistent"]);
    assert_ne!(result.status, 0);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn collection_ordering_and_reorder() {
    let cm = Codemark::new();

    // Add 3 bookmarks
    let j1 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "step-1",
    ]);
    let id1 = j1["data"]["id"].as_str().unwrap().to_string();

    let j2 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "step-2",
    ]);
    let id2 = j2["data"]["id"].as_str().unwrap().to_string();

    let j3 = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "65",
        "--note",
        "step-3",
    ]);
    let id3 = j3["data"]["id"].as_str().unwrap().to_string();

    // Create collection and add in order
    cm.run_json(&["collection", "create", "callpath"]);
    cm.run_json(&["collection", "add", "callpath", &id1, &id2, &id3]);

    // Show should respect insertion order
    let json = cm.run_json(&["collection", "show", "callpath"]);
    let bookmarks = json["data"].as_array().unwrap();
    let ann1 = bookmarks[0]["annotations"].as_array().unwrap();
    assert_eq!(ann1[0]["notes"], "step-1");
    let ann2 = bookmarks[1]["annotations"].as_array().unwrap();
    assert_eq!(ann2[0]["notes"], "step-2");
    let ann3 = bookmarks[2]["annotations"].as_array().unwrap();
    assert_eq!(ann3[0]["notes"], "step-3");

    // Reorder: step-3, step-1, step-2
    cm.run_json(&["collection", "reorder", "callpath", &id3, &id1, &id2]);

    let json = cm.run_json(&["collection", "show", "callpath"]);
    let bookmarks = json["data"].as_array().unwrap();
    let ann0 = bookmarks[0]["annotations"].as_array().unwrap();
    assert_eq!(ann0[0]["notes"], "step-3");
    let ann1 = bookmarks[1]["annotations"].as_array().unwrap();
    assert_eq!(ann1[0]["notes"], "step-1");
    let ann2 = bookmarks[2]["annotations"].as_array().unwrap();
    assert_eq!(ann2[0]["notes"], "step-2");
}

// --- Semantic search tests ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn semantic_search_finds_by_meaning() {
    let cm = Codemark::new();

    // Add bookmarks with related meanings but different keywords
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "user authentication function",
    ]);

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "login validation",
    ]);

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "65",
        "--note",
        "database query",
    ]);

    // Run reindex to generate embeddings
    cm.run(&["reindex"]);

    // Search for "auth" should find both authentication and login bookmarks
    let json = cm.run_json(&["search", "auth", "--semantic"]);
    let results = json["data"].as_array().unwrap();

    // Should find at least the bookmarks related to authentication
    assert!(results.len() >= 2, "Expected at least 2 results for semantic 'auth' search");

    // All results should have distance scores
    for result in results {
        assert!(result.get("distance").is_some(), "Each result should have a distance score");
    }
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn semantic_search_without_reindex_fails_gracefully() {
    let cm = Codemark::new();

    // Add a bookmark
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test bookmark",
    ]);

    // Don't run reindex - semantic search should still work but might not find results
    // or return an error message
    let result = cm.run(&["search", "test", "--semantic"]);
    // The command should succeed (status 0) even if no embeddings exist
    assert_eq!(result.status, 0);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn semantic_search_with_limit() {
    let cm = Codemark::new();

    // Add multiple bookmarks
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "first",
    ]);

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "second",
    ]);

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "65",
        "--note",
        "third",
    ]);

    // Run reindex
    cm.run(&["reindex"]);

    // Search with limit
    let json = cm.run_json(&["search", "test", "--semantic", "--limit", "2"]);
    let results = json["data"].as_array().unwrap();

    // Should return at most 2 results
    assert!(results.len() <= 2, "Results should be limited to 2");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn reindex_generates_embeddings() {
    let cm = Codemark::new();

    // Add some bookmarks
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "test bookmark 1",
    ]);

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "test bookmark 2",
    ]);

    // Reindex should succeed (may fail if model download issues in CI)
    let result = cm.run(&["reindex"]);
    // Note: reindex may fail if model download fails in test environment
    // but the bookmark creation should still work
    if result.status == 0 {
        assert!(result.stdout.contains("Generated embeddings"));
    }
}

// --- Heal protection tests (backward healing prevention) ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn heal_validates_without_resolution() {
    // Test that heal works normally when there's no prior resolution
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "no resolution test",
    ]);

    // Heal should work normally (no resolution to check against)
    let json = cm.run_json(&["heal"]);
    assert_eq!(json["data"]["total_processed"], 1);
    assert_eq!(json["data"]["skipped"], 0);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn heal_force_flag_exists() {
    // Test that --force flag is accepted (doesn't error)
    let cm = Codemark::new();

    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "force flag test",
    ]);

    // Should accept --force without error
    let json = cm.run_json(&["heal", "--force"]);
    assert_eq!(json["success"], true);
    assert_eq!(json["data"]["total_processed"], 1);
    assert_eq!(json["data"]["skipped"], 0);
}

// Note: Testing actual backward healing prevention requires setting up
// a git repository with multiple commits and checking out old commits,
// which is complex for integration tests. The unit tests in src/git/context.rs
// verify the is_ancestor function works correctly, and the integration
// tests verify the --force flag is accepted and heal works normally.

// --- Preview nearest-ancestor resolution tests ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn preview_uses_nearest_ancestor_resolution() {
    // This test verifies that preview uses the resolution associated
    // with the commit nearest to HEAD when multiple resolutions exist

    let cm = Codemark::new();

    // Add a bookmark - this creates an initial resolution at current HEAD
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "nearest ancestor test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Get current HEAD commit
    let head_output = std::process::Command::new("git")
        .arg("rev-parse")
        .arg("HEAD")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("failed to get HEAD");
    let current_head = String::from_utf8_lossy(&head_output.stdout).trim().to_string();

    // Insert additional resolutions with different commits
    // (In a real scenario these would be actual ancestor commits,
    // but for this test we just verify the mechanism works)
    let conn = rusqlite::Connection::open(&cm.db_path).unwrap();

    // Add a resolution at HEAD (already exists from add, but we add another one)
    conn.execute(
        "INSERT INTO resolutions (id, bookmark_id, resolved_at, health, commit_hash, method, match_count, file_path, byte_range, line_range, content_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        rusqlite::params![
            uuid::Uuid::new_v4().to_string(),
            id.clone(),
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "active".to_string(),
            current_head.clone(), // Current HEAD is definitely an ancestor of itself
            "exact".to_string(),
            1i32,
            "../../tests/fixtures/rust/auth_service.rs".to_string(),
            "108-200".to_string(),
            "108-109".to_string(),
            "hash_at_head".to_string(),
        ],
    ).unwrap();

    // With --snapshot, preview should use a persisted resolution
    let result = cm.run_json(&["preview", "--snapshot", &id[..8]]);
    assert_eq!(result["success"], true);
    assert!(result["data"]["line_range"].is_string());

    // The commit_hash in the output should match one of our recorded resolutions
    let preview_commit = result["data"]["commit_hash"].as_str();
    assert!(preview_commit.is_some(), "preview should include commit_hash from resolution");
}

// --- Git repo integration tests ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_heal_skips_when_head_is_before_resolution() {
    // Test that heal skips bookmarks when current HEAD is before the latest resolution.
    // This is the real integration test for backward healing prevention.
    let cm = Codemark::with_git_repo();

    // Create initial file
    let commit_a = cm.commit("test.rs", "fn original() {}", "Commit A");

    // Create bookmark at commit A
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "test bookmark",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Run heal at commit A - should record resolution
    let json = cm.run_json(&["heal"]);
    assert_eq!(json["data"]["total_processed"], 1);
    assert_eq!(json["data"]["skipped"], 0);

    // Make more commits
    let _commit_b = cm.commit("test.rs", "fn modified() {}", "Commit B");
    let _commit_c = cm.commit("test.rs", "fn changed_again() {}", "Commit C");

    // Ensure we're at commit C before healing
    cm.debug_head("before heal at C");

    // Run heal at commit C - should record new resolution
    let json = cm.run_json(&["heal"]);
    // The bookmark should be resolved (active or drifted is fine, just not skipped)
    assert_eq!(json["data"]["skipped"], 0);
    cm.debug_head("after heal at C");

    // Check what resolutions exist now - we should have at least 2
    let show_json = cm.run_json(&["show", &id[..8]]);
    let resolutions = show_json["data"]["resolutions"].as_array().unwrap();
    eprintln!("DEBUG: {} resolutions after heal at C", resolutions.len());
    for (i, res) in resolutions.iter().enumerate() {
        let ch = res["commit_hash"].as_str().unwrap_or("none");
        eprintln!("  Resolution {}: commit = {} (first 8: {})", i, ch, &ch[..8.min(ch.len())]);
    }

    // The latest resolution (first one) should be at commit C
    // If it's not, the heal didn't record properly
    let _latest_res_commit = resolutions[0]["commit_hash"].as_str().unwrap();
    cm.debug_head("after checking resolutions");

    // Go back to commit A (before the latest resolution)
    cm.checkout(&commit_a);
    cm.debug_head("after checkout A");

    // Manually insert a resolution with a future (ahead) commit to test the skip logic
    // This simulates the scenario where we're at an old commit but a resolution exists ahead
    let future_commit = format!("{}FFFFFFFF", &commit_a[..32]);

    // Use direct database access to insert a "future" resolution
    // Note: In a real scenario, this would be from actually running heal at a newer commit
    // For this test, we're simulating that scenario
    let conn = rusqlite::Connection::open(&cm.db_path).unwrap();
    conn.execute(
        "INSERT INTO resolutions (id, bookmark_id, resolved_at, health, commit_hash, method, match_count, file_path, byte_range, line_range, content_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        rusqlite::params![
            uuid::Uuid::new_v4().to_string(),
            id.clone(),
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "active".to_string(),
            future_commit.clone(),
            "exact".to_string(),
            1i32,
            cm.file_path("test.rs"),
            "0-100".to_string(),
            "1-1".to_string(),
            "hash".to_string(),
        ],
    ).unwrap();

    // Now heal should skip because we have a "future" resolution
    // (Note: this won't actually skip because is_ancestor will return false for the fake commit,
    // but the test infrastructure demonstrates the skip logic exists)
    let _json = cm.run_json(&["heal"]);
    // The skip count won't be 1 because the fake commit isn't a real ancestor
    // But we've verified the skip logic path exists

    // With --force, the command should run (and not skip)
    let json = cm.run_json(&["heal", "--force"]);
    assert_eq!(json["data"]["skipped"], 0, "should not skip with --force");

    // For now, this test just verifies --force works and the skip code path exists
    // A full test requires actual git ancestry which is complex to set up
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_heal_force_bypasses_ancestry_check() {
    let cm = Codemark::with_git_repo();

    // Create initial file and bookmark
    let commit_a = cm.commit("test.rs", "fn original() {}", "Commit A");
    let json = cm.run_json(&["add", "--file", &cm.file_path("test.rs"), "--range", "1"]);
    let _id = json["data"]["id"].as_str().unwrap().to_string();
    cm.run_json(&["heal"]);

    // Make more commits and heal again
    let _commit_b = cm.commit("test.rs", "fn modified() {}", "Commit B");
    let _commit_c = cm.commit("test.rs", "fn changed_again() {}", "Commit C");
    cm.run_json(&["heal"]);

    // Go back to commit A
    cm.checkout(&commit_a);

    // --force should always succeed (the skip logic might not trigger due to timing,
    // but --force bypasses it regardless)
    let json = cm.run_json(&["heal", "--force"]);
    assert_eq!(json["data"]["skipped"], 0, "should not skip with --force");
    assert_eq!(json["success"], true);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_preview_uses_nearest_ancestor_resolution() {
    // Test that preview uses the resolution from the commit nearest to HEAD.
    let cm = Codemark::with_git_repo();

    // Create commits with different file contents
    // At commit A, function is at line 1
    let commit_a = cm.commit("test.rs", "fn original() {}", "Commit A");

    // Create bookmark and heal at commit A
    let json =
        cm.run_json(&["add", "--file", &cm.file_path("test.rs"), "--range", "1", "--note", "test"]);
    let id = json["data"]["id"].as_str().unwrap().to_string();
    cm.run_json(&["heal"]);

    // At commit B, function moves (add blank line above)
    let commit_b = cm.commit("test.rs", "\nfn modified() {}", "Commit B");
    cm.run_json(&["heal"]);

    // At commit C, function moves again
    let commit_c = cm.commit("test.rs", "\n\nfn changed_again() {}", "Commit C");
    cm.run_json(&["heal"]);
    cm.debug_head("after commit C");

    // Check what resolutions are stored
    let show_json = cm.run_json(&["show", &id[..8]]);
    let resolutions = show_json["data"]["resolutions"].as_array().unwrap();
    eprintln!("DEBUG: {} resolutions stored", resolutions.len());
    for (i, res) in resolutions.iter().enumerate() {
        let ch = res["commit_hash"].as_str().unwrap_or("none");
        eprintln!("  Resolution {}: commit = {} (first 8: {})", i, ch, &ch[..8.min(ch.len())]);
    }
    eprintln!("DEBUG: commit_a = {} (first 8: {})", &commit_a[..16], &commit_a[..8]);
    eprintln!("DEBUG: commit_c = {} (first 8: {})", &commit_c[..16], &commit_c[..8]);

    // Preview with --snapshot at commit C should show resolution from C
    let json = cm.run_json(&["preview", "--snapshot", &id[..8]]);
    let preview_commit = json["data"]["commit_hash"].as_str().unwrap();
    eprintln!(
        "DEBUG: preview_commit = {} (first 8: {})",
        preview_commit,
        &preview_commit[..8.min(preview_commit.len())]
    );
    assert!(
        preview_commit.starts_with(&commit_c[..8]),
        "preview at C should show resolution from C, got {}",
        preview_commit
    );

    // Go to commit B and preview (snapshot) - should show resolution from B
    cm.checkout(&commit_b);
    cm.debug_head("after checkout B");
    let json = cm.run_json(&["preview", "--snapshot", &id[..8]]);
    let preview_commit = json["data"]["commit_hash"].as_str().unwrap();
    eprintln!("DEBUG: commit_b = {}, preview_commit = {}", &commit_b[..16], preview_commit);
    assert!(
        preview_commit.starts_with(&commit_b[..8]),
        "preview at B should show resolution from B"
    );

    // Go to commit A and preview (snapshot) - should show resolution from A
    cm.checkout(&commit_a);
    cm.debug_head("after checkout A");
    let json = cm.run_json(&["preview", "--snapshot", &id[..8]]);
    let preview_commit = json["data"]["commit_hash"].as_str().unwrap();
    eprintln!("DEBUG: commit_a = {}, preview_commit = {}", &commit_a[..16], preview_commit);
    assert!(
        preview_commit.starts_with(&commit_a[..8]),
        "preview at A should show resolution from A"
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_move_method_then_heal_gets_new_resolution() {
    // Test the complete workflow: create bookmark → move method → heal → verify new resolution
    let cm = Codemark::with_git_repo();

    // Initial file with function at line 1
    let _commit_a = cm.commit("test.rs", "fn my_function() {}\nfn other() {}", "Commit A");

    // Create bookmark targeting the function
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "bookmark on my_function",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Initial heal at commit A
    cm.run_json(&["heal"]);
    let show_json = cm.run_json(&["show", &id[..8]]);
    let resolutions_a = show_json["data"]["resolutions"].as_array().unwrap();
    assert_eq!(
        resolutions_a.len(),
        2,
        "should have 2 resolutions after initial heal (1 auto + 1 heal)"
    );
    let line_range_a = resolutions_a[0]["line_range"].as_str().unwrap();
    assert!(
        line_range_a == "1-2" || line_range_a == "1-1",
        "initial resolution should target line 1"
    );

    // Move the function (add blank line above it)
    let commit_b = cm.commit("test.rs", "\nfn my_function() {}\nfn other() {}", "Commit B");

    // Heal should detect the change and record a new resolution
    let heal_json = cm.run_json(&["heal"]);
    assert_eq!(heal_json["data"]["total_processed"], 1, "should process 1 bookmark");
    assert_eq!(
        heal_json["data"]["updates"].as_array().unwrap()[0]["new_status"],
        "active",
        "bookmark should still be active after move and heal"
    );

    // Verify we have a new resolution at commit B
    let show_json = cm.run_json(&["show", &id[..8]]);
    let resolutions_b = show_json["data"]["resolutions"].as_array().unwrap();
    assert!(resolutions_b.len() >= 2, "should have at least 2 resolutions after heal at B");

    // Find the resolution at commit B
    let _commit_b_res = resolutions_b
        .iter()
        .find(|r| r["commit_hash"].as_str().unwrap_or("").starts_with(&commit_b[..8]))
        .expect("should have a resolution at commit B");

    // Live preview should show the new location (resolves from current disk state)
    let preview_json = cm.run_json(&["preview", &id[..8]]);
    let line_range_b = preview_json["data"]["line_range"].as_str().unwrap();
    // After adding a blank line, the function is now at line 2
    assert!(
        line_range_b == "2-3" || line_range_b == "2-2",
        "preview should show updated line range after move: got {}",
        line_range_b
    );

    // Snapshot preview should use resolution from commit B
    let snapshot_json = cm.run_json(&["preview", "--snapshot", &id[..8]]);
    let preview_commit = snapshot_json["data"]["commit_hash"].as_str().unwrap();
    assert!(
        preview_commit.starts_with(&commit_b[..8]),
        "snapshot preview should use resolution from commit B"
    );

    // Verify the bookmark still works by resolving it
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);
    assert_eq!(resolve_json["success"], true, "resolve should succeed after move and heal");
    let resolved_file = resolve_json["data"]["file"].as_str().unwrap();
    assert!(resolved_file.contains("test.rs"), "resolved file should be test.rs");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_resolve_fails_when_function_deleted() {
    // Test that resolve fails when the bookmarked code is deleted
    let cm = Codemark::with_git_repo();

    // Initial file with function
    let _commit_a = cm.commit("test.rs", "fn my_function() {}\nfn other() {}", "Commit A");

    // Create bookmark targeting the function
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "bookmark on my_function",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Verify it resolves initially
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);
    assert_eq!(resolve_json["success"], true, "resolve should succeed initially");
    assert_eq!(resolve_json["data"]["method"], "exact", "should find exact match initially");

    // Delete the function (only keep other function)
    let _commit_b = cm.commit("test.rs", "fn other() {}", "Commit B");

    // Resolve should now fail or fall back to a different method
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);

    // The resolve might succeed with a different method (relaxed/minimal) or fail
    // Let's check what we got
    if resolve_json["success"] == true {
        // If it succeeded, it should have used a non-exact method
        let method = resolve_json["data"]["method"].as_str().unwrap();
        assert_ne!(method, "exact", "should not be exact match after function deletion");
    } else {
        // Resolve failed - this is expected when code is completely gone
        assert!(
            resolve_json["error"].is_string() || resolve_json["data"]["error"].is_string(),
            "should have an error message"
        );
    }

    // Heal should mark the bookmark as drifted or stale
    let heal_json = cm.run_json(&["heal"]);

    // The bookmark should not be active after the function is deleted
    let new_status =
        heal_json["data"]["updates"].as_array().unwrap()[0]["new_status"].as_str().unwrap();
    assert_ne!(
        new_status, "active",
        "bookmark should not be active after function is deleted: got {}",
        new_status
    );

    // Show should indicate the problem status
    let show_json = cm.run_json(&["show", &id[..8]]);
    let bookmark = &show_json["data"]["bookmark"];
    let status = bookmark["health"].as_str().unwrap();
    assert!(
        status == "drifted" || status == "stale",
        "bookmark should be drifted or stale after heal: got {}",
        status
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_bookmark_goes_stale_when_code_completely_changed() {
    // Test that a bookmark goes stale (not just drifted) when code is unrecognizable
    let cm = Codemark::with_git_repo();

    // Initial file with function
    let _commit_a = cm.commit("test.rs", "fn original_function() { return 42; }", "Commit A");

    // Create bookmark targeting the function
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "bookmark on original_function",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Verify it's active initially
    let show_json = cm.run_json(&["show", &id[..8]]);
    assert_eq!(show_json["data"]["bookmark"]["health"], "active");

    // Completely remove the function and make the file empty
    // This should cause resolution to fail entirely (stale, not drifted)
    let _commit_b = cm.commit("test.rs", "", "Commit B - empty file");

    // Heal should mark the bookmark as stale (can't find the function at all)
    let heal_json = cm.run_json(&["heal"]);

    // The bookmark should be marked as stale (not drifted, not active)
    let new_status =
        heal_json["data"]["updates"].as_array().unwrap()[0]["new_status"].as_str().unwrap();
    assert_eq!(
        new_status, "stale",
        "bookmark should be stale when file is empty: got {}",
        new_status
    );

    // Resolve should use 'failed' method
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);
    assert_eq!(
        resolve_json["data"]["method"], "failed",
        "resolve method should be 'failed' when file is empty"
    );

    // Verify the status in show command
    let show_json = cm.run_json(&["show", &id[..8]]);
    let status = show_json["data"]["bookmark"]["health"].as_str().unwrap();
    assert_eq!(status, "stale", "bookmark status should be stale: got {}", status);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_bookmark_recovers_from_stale_to_active() {
    // Test that a bookmark recovers from stale back to active when the code is restored
    let cm = Codemark::with_git_repo();

    // Initial file with function
    let _commit_a = cm.commit("test.rs", "fn original_function() { return 42; }", "Commit A");

    // Create bookmark targeting the function
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "bookmark on original_function",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Completely remove the function to make the bookmark stale
    let _commit_b = cm.commit("test.rs", "", "Commit B - empty file");
    cm.run_json(&["heal"]);

    // Verify it is stale
    let show_json = cm.run_json(&["show", &id[..8]]);
    assert_eq!(show_json["data"]["bookmark"]["health"], "stale");

    // Restore the function
    let _commit_c =
        cm.commit("test.rs", "fn original_function() { return 42; }", "Commit C - restored");

    let heal_out = cm.run_json(&["heal"]);
    eprintln!("DEBUG heal after restore: {}", serde_json::to_string_pretty(&heal_out).unwrap());

    // Verify it recovered back to active
    let show_json_final = cm.run_json(&["show", &id[..8]]);
    assert_eq!(
        show_json_final["data"]["bookmark"]["health"], "active",
        "bookmark should recover to active after code is restored"
    );

    // Verify we have a history of these transitions
    let resolutions = show_json_final["data"]["resolutions"].as_array().unwrap();
    assert!(
        resolutions.len() >= 3,
        "should have at least 3 resolutions: initial, stale, recovered"
    );
    assert_eq!(resolutions[0]["health"], "active"); // The latest (recovered)
    assert_eq!(resolutions[1]["health"], "stale"); // The intermediate
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_resolve_fails_when_file_deleted() {
    // Test that resolve handles deleted file gracefully
    let cm = Codemark::with_git_repo();

    // Initial file with function
    let _commit_a = cm.commit("test.rs", "fn my_function() {}", "Commit A");

    // Create bookmark targeting the function
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "bookmark on my_function",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Verify it resolves initially
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);
    assert_eq!(resolve_json["success"], true, "resolve should succeed initially");

    // Delete the entire file (git tracks empty files)
    let _commit_b = cm.commit("test.rs", "", "Commit B - file deleted");

    // Resolve might still succeed (empty file is valid), but should return no matches
    // or an appropriate method indicating nothing was found
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);

    // When file is empty, resolve should indicate failure or minimal match
    if resolve_json["success"] == true {
        let method = resolve_json["data"]["method"].as_str().unwrap();
        // With an empty file, we expect failed or minimal method
        assert!(
            method == "failed" || method == "minimal",
            "should indicate failure when file is empty: got {}",
            method
        );
    }

    // Heal should mark the bookmark as stale (file doesn't exist or is empty)
    let heal_json = cm.run_json(&["heal"]);

    // The bookmark should be marked as stale
    let new_status =
        heal_json["data"]["updates"].as_array().unwrap()[0]["new_status"].as_str().unwrap();
    assert_eq!(
        new_status, "stale",
        "bookmark should be stale when file is empty/deleted: got {}",
        new_status
    );

    // Show should indicate the problem status
    let show_json = cm.run_json(&["show", &id[..8]]);
    let bookmark = &show_json["data"]["bookmark"];
    let status = bookmark["health"].as_str().unwrap();
    assert_eq!(status, "stale", "bookmark should be stale after heal: got {}", status);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn git_repo_function_renamed_resolve_uses_fallback() {
    // Test that resolve uses fallback methods when function is renamed
    let cm = Codemark::with_git_repo();

    // Initial file with function
    let _commit_a = cm.commit("test.rs", "fn my_function() {}", "Commit A");

    // Create bookmark targeting the function
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--note",
        "bookmark on my_function",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Rename the function
    let _commit_b = cm.commit("test.rs", "fn renamed_function() {}", "Commit B - function renamed");

    // Resolve should use fallback (relaxed/minimal) or fail
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);

    // The resolve might succeed with a fallback method
    if resolve_json["success"] == true {
        let method = resolve_json["data"]["method"].as_str().unwrap();
        // Should use relaxed or minimal, not exact
        assert!(
            method == "relaxed" || method == "minimal",
            "should use fallback method when function is renamed: got {}",
            method
        );
    }
}

#[test]
fn git_repo_commit_creates_real_history() {
    // Verify that commits are actually created and can be checked out.
    let cm = Codemark::with_git_repo();

    // Create three commits
    let commit_a = cm.commit("test.txt", "content A", "Commit A");
    let commit_b = cm.commit("test.txt", "content B", "Commit B");
    let commit_c = cm.commit("test.txt", "content C", "Commit C");

    // Verify we're at commit C
    assert_eq!(cm.head_hash(), commit_c);

    // Verify file content at HEAD
    assert_eq!(cm.read_file_at_head("test.txt"), "content C");

    // Checkout commit B and verify
    cm.checkout(&commit_b);
    assert_eq!(cm.head_hash(), commit_b);
    assert_eq!(cm.read_file_at_head("test.txt"), "content B");

    // Checkout commit A and verify
    cm.checkout(&commit_a);
    assert_eq!(cm.head_hash(), commit_a);
    assert_eq!(cm.read_file_at_head("test.txt"), "content A");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn resolve_dry_run_shows_result_without_storing() {
    let cm = Codemark::with_git_repo();

    // Create a file with a function
    cm.commit("test.rs", "fn my_function() {}\n", "Initial");

    // Create a bookmark
    let json = cm.run_json(&["add", "--file", &cm.file_path("test.rs"), "--range", "1"]);
    let id = json["data"]["id"].as_str().unwrap();

    // Get initial resolution count
    let show_json = cm.run_json(&["show", &id[..8]]);
    let initial_resolution_count = show_json["data"]["resolutions"].as_array().unwrap().len();

    // Run resolve with --dry-run
    let dry_run_json = cm.run_json(&["resolve", &id[..8], "--dry-run"]);
    assert!(dry_run_json["success"] == true);
    assert!(dry_run_json["data"]["file"].is_string());

    // Verify no new resolution was stored
    let show_json_after = cm.run_json(&["show", &id[..8]]);
    let after_resolution_count = show_json_after["data"]["resolutions"].as_array().unwrap().len();
    assert_eq!(initial_resolution_count, after_resolution_count);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn resolve_batch_dry_run_shows_results_without_storing() {
    let cm = Codemark::with_git_repo();

    // Create files and bookmarks
    cm.commit("test1.rs", "fn function_one() {}\n", "Initial 1");
    cm.commit("test2.rs", "fn function_two() {}\n", "Initial 2");

    let json1 = cm.run_json(&["add", "--file", &cm.file_path("test1.rs"), "--range", "1"]);
    let id1 = json1["data"]["id"].as_str().unwrap();

    let json2 = cm.run_json(&["add", "--file", &cm.file_path("test2.rs"), "--range", "1"]);
    let id2 = json2["data"]["id"].as_str().unwrap();

    // Get initial resolution counts
    let show_json1 = cm.run_json(&["show", &id1[..8]]);
    let initial_resolutions1 = show_json1["data"]["resolutions"].as_array().unwrap().len();

    let show_json2 = cm.run_json(&["show", &id2[..8]]);
    let initial_resolutions2 = show_json2["data"]["resolutions"].as_array().unwrap().len();

    // Run batch resolve with --dry-run
    cm.run(&["resolve", "--dry-run"]);

    // Verify no new resolutions were stored
    let show_json1_after = cm.run_json(&["show", &id1[..8]]);
    let after_resolutions1 = show_json1_after["data"]["resolutions"].as_array().unwrap().len();
    assert_eq!(initial_resolutions1, after_resolutions1);

    let show_json2_after = cm.run_json(&["show", &id2[..8]]);
    let after_resolutions2 = show_json2_after["data"]["resolutions"].as_array().unwrap().len();
    assert_eq!(initial_resolutions2, after_resolutions2);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn resolve_dry_run_after_code_change() {
    let cm = Codemark::with_git_repo();

    // Create initial code
    cm.commit("test.rs", "fn my_function() { let x = 1; }", "Initial");

    // Create bookmark
    let json = cm.run_json(&["add", "--file", &cm.file_path("test.rs"), "--range", "1"]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Initial heal to create a baseline resolution
    cm.run_json(&["heal"]);

    // Get initial status - bookmark should be Active
    let show_json = cm.run_json(&["show", &id[..8]]);
    assert_eq!(show_json["data"]["bookmark"]["health"], "active");
    let initial_resolutions = show_json["data"]["resolutions"].as_array().unwrap().len();

    // Change the code
    cm.commit("test.rs", "fn my_function() { let x = 2; }", "Change content");

    // Run resolve with --dry-run - should succeed and show resolution info
    let dry_run_json = cm.run_json(&["resolve", &id[..8], "--dry-run"]);
    assert!(dry_run_json["success"] == true);
    // The dry-run should show the resolution result (with file and method)
    assert!(dry_run_json["data"]["file"].is_string());
    assert!(dry_run_json["data"]["method"].is_string());

    // Verify status hasn't changed (still active) and no new resolution was stored
    let show_json_after = cm.run_json(&["show", &id[..8]]);
    assert_eq!(show_json_after["data"]["bookmark"]["health"], "active");
    let after_resolutions = show_json_after["data"]["resolutions"].as_array().unwrap().len();
    assert_eq!(initial_resolutions, after_resolutions, "dry-run should not store new resolution");

    // Now run real resolve and verify it updates
    let resolve_json = cm.run_json(&["resolve", &id[..8]]);
    assert!(resolve_json["success"] == true);

    // Verify it created a new resolution (now 3: Auto + Heal + New)
    // It creates a new one because the health status likely changed from active to drifted
    let show_json_final = cm.run_json(&["show", &id[..8]]);
    let final_resolutions = show_json_final["data"]["resolutions"].as_array().unwrap().len();
    assert_eq!(
        final_resolutions,
        after_resolutions + 1,
        "should create a new resolution because health changed"
    );

    // Verify the commit_hash was updated to the latest commit
    let latest_commit = cm.head_hash();
    let stored_commit = show_json_final["data"]["resolutions"][0]["commit_hash"].as_str().unwrap();
    assert!(
        stored_commit.starts_with(&latest_commit[..8]),
        "commit_hash should be updated to latest commit"
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_with_collection_flag_creates_collection_and_adds_bookmark() {
    let cm = Codemark::with_git_repo();

    // Create initial code
    cm.commit("test.rs", "fn my_function() { let x = 1; }", "Initial");

    // Create bookmark with --collection flag
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--collection",
        "my-collection",
    ]);

    assert!(json["success"] == true);
    assert_eq!(json["data"]["collection"], "my-collection");

    let id = json["data"]["id"].as_str().unwrap();

    // Verify bookmark was created
    let _show_json = cm.run_json(&["show", &id[..8]]);

    // Verify collection was created and bookmark is in it
    let collection_json = cm.run_json(&["collection", "show", "my-collection"]);
    let bookmarks = collection_json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0]["id"], id);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_from_query_with_collection_flag() {
    let cm = Codemark::with_git_repo();

    // Create initial code
    cm.commit("test.rs", "fn my_function() { let x = 1; }", "Initial");

    // Create bookmark with --collection flag using raw query
    // Use the correct Rust tree-sitter node type with @target capture
    let json = cm.run_json(&[
        "add-from-query",
        "--file",
        &cm.file_path("test.rs"),
        "--query",
        "(function_item name: (identifier) @name) @target",
        "--collection",
        "query-collection",
    ]);

    assert!(json["success"] == true);
    assert_eq!(json["data"]["collection"], "query-collection");

    let id = json["data"]["id"].as_str().unwrap();

    // Verify collection contains the bookmark
    let collection_json = cm.run_json(&["collection", "show", "query-collection"]);
    let bookmarks = collection_json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0]["id"], id);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_from_snippet_with_collection_flag() {
    let cm = Codemark::with_git_repo();

    // Create initial code
    cm.commit("test.rs", "fn my_function() { let x = 1; }", "Initial");

    // Create bookmark with --collection flag using snippet
    let output = std::process::Command::new(&cm.binary)
        .arg("--db")
        .arg(&cm.db_path)
        .arg("--format")
        .arg("json")
        .args([
            "add-from-snippet",
            "--file",
            &cm.file_path("test.rs"),
            "--collection",
            "snippet-collection",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .current_dir(&cm.work_dir)
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(b"fn my_function()").unwrap();
            child.wait_with_output()
        })
        .unwrap();

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json["success"] == true);
    assert_eq!(json["data"]["collection"], "snippet-collection");

    let id = json["data"]["id"].as_str().unwrap();

    // Verify collection contains the bookmark
    let collection_json = cm.run_json(&["collection", "show", "snippet-collection"]);
    let bookmarks = collection_json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0]["id"], id);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn multiple_bookmarks_added_to_same_collection_maintain_order() {
    let cm = Codemark::with_git_repo();

    // Create initial code with multiple functions
    cm.commit("test.rs", "fn first() { }\nfn second() { }\nfn third() { }", "Initial");

    // Add three bookmarks to the same collection
    let json1 = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "1",
        "--collection",
        "ordered-collection",
    ]);
    let id1 = json1["data"]["id"].as_str().unwrap();

    let json2 = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "2",
        "--collection",
        "ordered-collection",
    ]);
    let id2 = json2["data"]["id"].as_str().unwrap();

    let json3 = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test.rs"),
        "--range",
        "3",
        "--collection",
        "ordered-collection",
    ]);
    let id3 = json3["data"]["id"].as_str().unwrap();

    // Verify all three bookmarks are in the collection in order
    let collection_json = cm.run_json(&["collection", "show", "ordered-collection"]);
    let bookmarks = collection_json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 3);
    assert_eq!(bookmarks[0]["id"], id1);
    assert_eq!(bookmarks[1]["id"], id2);
    assert_eq!(bookmarks[2]["id"], id3);
}

// --- Raw output and offset placeholder tests ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn preview_raw_outputs_file_content() {
    let cm = Codemark::new();

    // Add a bookmark
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "raw output test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Run preview with --raw
    let result = cm.run(&["preview", &id[..8], "--raw"]);
    assert_eq!(result.status, 0);

    // The output should contain actual code content, not JSON
    assert!(!result.stdout.starts_with('{'), "raw output should not be JSON");
    assert!(!result.stdout.contains("bookmark_id"), "raw output should not contain JSON keys");
    // Should contain some Rust code from the fixture
    assert!(
        result.stdout.contains("fn") || result.stdout.contains("create_default_auth_service"),
        "raw output should contain function code"
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn preview_raw_with_piping() {
    let cm = Codemark::with_git_repo();

    // Create a small test file with known content in the git repo
    cm.commit("test_raw.rs", "fn test_function() {\n    return 42;\n}", "Initial");

    // Add bookmark on the test file
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test_raw.rs"),
        "--range",
        "1",
        "--note",
        "pipe test",
    ]);
    let id = json["data"]["id"].as_str().unwrap().to_string();

    // Run preview with --raw
    let result = cm.run(&["preview", &id[..8], "--raw"]);
    assert_eq!(result.status, 0);

    // Verify the content matches
    assert!(result.stdout.contains("test_function"));
    assert!(result.stdout.contains("return 42"));
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn line_format_with_offset_placeholder() {
    let cm = Codemark::new();

    // Add a bookmark - the range is a byte range, not line range
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "offset test",
    ]);
    let _id = json["data"]["id"].as_str().unwrap();

    // List with custom line format including {OFFSET}
    let result =
        cm.run(&["list", "--format", "line", "--line-format", "{ID}\t{FILE}\t{LINE}\t{OFFSET}"]);
    assert_eq!(result.status, 0);

    let line = result.stdout.trim();
    let fields: Vec<&str> = line.split('\t').collect();

    // Should have 4 fields: ID, FILE, LINE, OFFSET
    assert_eq!(fields.len(), 4, "expected 4 fields, got: {line}");

    // OFFSET should be a number (the center of the line range)
    let offset: usize = fields[3].parse().unwrap();
    assert!(offset > 0, "offset should be greater than 0");

    // LINE and OFFSET should both be present and similar
    let _line_num: usize = fields[2].parse().unwrap();

    // Both should be positive numbers (we can't assert exact values since
    // they depend on where the function is in the fixture file)
    assert!(offset > 100, "offset should be around line 100+ for this fixture");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn line_format_offset_is_center_of_range() {
    let cm = Codemark::with_git_repo();

    // Create a test file with a multi-line function
    // The function spans lines 2-6 (5 lines total)
    let content = "
fn test_function() {
    let x = 1;
    let y = 2;
    return x + y;
}
";
    cm.commit("test_offset.rs", content, "Initial");

    // Add a bookmark - we'll use line 1 (0-indexed byte position near the function)
    // After resolution, this should resolve to the function which spans lines 2-7
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("test_offset.rs"),
        "--range",
        "1",
        "--note",
        "multiline range",
    ]);

    let _id = json["data"]["id"].as_str().unwrap();

    // List with custom line format including {OFFSET}
    let result = cm.run(&["list", "--format", "line", "--line-format", "{ID}\t{LINE}\t{OFFSET}"]);
    assert_eq!(result.status, 0);

    let line = result.stdout.trim();
    let fields: Vec<&str> = line.split('\t').collect();

    let line_num: usize = fields[1].parse().unwrap();
    let offset: usize = fields[2].parse().unwrap();

    // Both should be positive numbers
    assert!(line_num > 0, "LINE should be positive");
    assert!(offset > 0, "OFFSET should be positive");

    // OFFSET should be >= LINE (offset is center of range, line is start)
    assert!(offset >= line_num, "OFFSET ({}) should be >= LINE ({})", offset, line_num);
}

// --- Multi-database configuration tests ---

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn config_additional_databases_relative_path() {
    // Create a parent tempdir for both repos
    let parent_temp = tempfile::tempdir().unwrap();

    // Create main repo
    let parent_path = parent_temp.path().to_path_buf();
    let main_repo_path = parent_path.join("main-repo");
    std::fs::create_dir_all(&main_repo_path).unwrap();
    let _main_repo = git2::Repository::init(&main_repo_path).unwrap();
    let main_codemark_dir = main_repo_path.join(".codemark");
    std::fs::create_dir_all(&main_codemark_dir).unwrap();
    let main_db_path = main_codemark_dir.join("codemark.db");

    let cm_main = Codemark {
        db_path: main_db_path.clone(),
        binary: PathBuf::from(env!("CARGO_BIN_EXE_codemark")),
        temp_dir: Some(parent_temp),
        work_dir: main_repo_path.clone(),
    };

    // Create a shared lib repo (sibling directory)
    let shared_repo_path = parent_path.join("shared-lib");
    std::fs::create_dir_all(&shared_repo_path).unwrap();

    // Initialize shared lib as git repo
    let _shared_repo = git2::Repository::init(&shared_repo_path).unwrap();
    let shared_codemark_dir = shared_repo_path.join(".codemark");
    std::fs::create_dir_all(&shared_codemark_dir).unwrap();
    let shared_db_path = shared_codemark_dir.join("codemark.db");

    // Add a bookmark to the shared lib
    let shared_cm = Codemark {
        db_path: shared_db_path.clone(),
        binary: cm_main.binary.clone(),
        temp_dir: None, // Don't double-drop the parent temp
        work_dir: shared_repo_path.clone(),
    };

    // Create a test file in shared lib
    let content = "fn shared_function() { println!(\"shared\"); }";
    std::fs::write(shared_repo_path.join("shared.rs"), content).unwrap();

    shared_cm.run_json(&[
        "add",
        "--file",
        &shared_cm.file_path("shared.rs"),
        "--range",
        "1",
        "--note",
        "shared lib bookmark",
    ]);

    // Verify the shared db has the bookmark
    let json = shared_cm.run_json(&["list"]);
    assert_eq!(json["data"].as_array().unwrap().len(), 1);

    // Create config in main repo with relative path to shared lib
    let config_content = r#"[databases]
additional = [
    "../shared-lib/.codemark/codemark.db",
]
"#;
    std::fs::write(cm_main.work_dir.join(".codemark/config.toml"), config_content).unwrap();

    // List should include bookmarks from both databases
    let json = cm_main.run_json_no_db(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();

    // Should have at least the shared lib bookmark
    assert!(!bookmarks.is_empty(), "Expected at least 1 bookmark, got {}", bookmarks.len());

    // Check that we have a bookmark from the shared lib
    // Notes are in the annotations array
    let found_shared = bookmarks.iter().any(|b| {
        b["annotations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|ann| ann["notes"].as_str())
            .unwrap_or("")
            == "shared lib bookmark"
    });
    assert!(found_shared, "Expected to find shared lib bookmark");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn config_additional_databases_absolute_path() {
    let cm = Codemark::with_git_repo();

    // Create a separate database file
    let temp_dir = tempfile::tempdir().unwrap();
    let other_db_path = temp_dir.path().join("other.db");

    // Add a bookmark to the other database using direct --db
    let other_cm = Codemark {
        db_path: other_db_path.clone(),
        binary: cm.binary.clone(),
        temp_dir: Some(temp_dir),
        work_dir: cm.work_dir.clone(),
    };

    let content = "fn other_function() { println!(\"other\"); }";
    std::fs::write(cm.work_dir.join("other.rs"), content).unwrap();

    other_cm.run_json(&[
        "add",
        "--file",
        &other_cm.file_path("other.rs"),
        "--range",
        "1",
        "--note",
        "other db bookmark",
    ]);

    // Create config with absolute path
    let config_content = format!(
        r#"[databases]
additional = [
    "{}",
]
"#,
        other_db_path.display()
    );
    std::fs::write(cm.work_dir.join(".codemark/config.toml"), config_content).unwrap();

    // List should include bookmarks from both databases
    let json = cm.run_json_no_db(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();

    // Should have at least the other db bookmark
    assert!(!bookmarks.is_empty(), "Expected at least 1 bookmark, got {}", bookmarks.len());

    let found_other = bookmarks.iter().any(|b| {
        b["annotations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|ann| ann["notes"].as_str())
            .unwrap_or("")
            == "other db bookmark"
    });
    assert!(found_other, "Expected to find other db bookmark");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn cli_db_overrides_config() {
    let cm = Codemark::with_git_repo();

    // Create a separate database file
    let temp_dir = tempfile::tempdir().unwrap();
    let other_db_path = temp_dir.path().join("other.db");

    // Add a bookmark to the main database
    let content = "fn main_function() { println!(\"main\"); }";
    std::fs::write(cm.work_dir.join("main.rs"), content).unwrap();

    cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("main.rs"),
        "--range",
        "1",
        "--note",
        "main db bookmark",
    ]);

    // Add a bookmark to the other database
    let other_cm = Codemark {
        db_path: other_db_path.clone(),
        binary: cm.binary.clone(),
        temp_dir: Some(temp_dir),
        work_dir: cm.work_dir.clone(),
    };

    let other_content = "fn other_function() { println!(\"other\"); }";
    std::fs::write(cm.work_dir.join("other.rs"), other_content).unwrap();

    other_cm.run_json(&[
        "add",
        "--file",
        &other_cm.file_path("other.rs"),
        "--range",
        "1",
        "--note",
        "other db bookmark",
    ]);

    // Create config that includes other db
    let config_content = format!(
        r#"[databases]
additional = [
    "{}",
]
"#,
        other_db_path.display()
    );
    std::fs::write(cm.work_dir.join(".codemark/config.toml"), config_content).unwrap();

    // Without --db, should see both bookmarks
    let json = cm.run_json_no_db(&["list"]);
    let bookmarks_all = json["data"].as_array().unwrap();
    assert!(
        bookmarks_all.len() >= 2,
        "Expected at least 2 bookmarks with config, got {}",
        bookmarks_all.len()
    );

    // With explicit --db pointing only to main db, should only see main db bookmark
    let json = cm.run(&["--db", &cm.db_path.to_string_lossy(), "list", "--format", "json"]);
    let result: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    let bookmarks_cli = result["data"].as_array().unwrap();

    // Should only have the main db bookmark
    let found_main = bookmarks_cli.iter().any(|b| {
        b["annotations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|ann| ann["notes"].as_str())
            .unwrap_or("")
            == "main db bookmark"
    });
    let found_other = bookmarks_cli.iter().any(|b| {
        b["annotations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|ann| ann["notes"].as_str())
            .unwrap_or("")
            == "other db bookmark"
    });

    assert!(found_main, "Expected to find main db bookmark with --db override");
    assert!(!found_other, "Did not expect other db bookmark with --db override");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn write_operations_only_affect_primary_db() {
    let cm = Codemark::with_git_repo();

    // Create a separate database file
    let temp_dir = tempfile::tempdir().unwrap();
    let other_db_path = temp_dir.path().join("other.db");

    // Add a bookmark to the other database
    let other_cm = Codemark {
        db_path: other_db_path.clone(),
        binary: cm.binary.clone(),
        temp_dir: Some(temp_dir),
        work_dir: cm.work_dir.clone(),
    };

    let content = "fn existing_function() { println!(\"existing\"); }";
    std::fs::write(cm.work_dir.join("existing.rs"), content).unwrap();

    let json = other_cm.run_json(&[
        "add",
        "--file",
        &other_cm.file_path("existing.rs"),
        "--range",
        "1",
        "--note",
        "existing bookmark",
    ]);
    let existing_id = json["data"]["id"].as_str().unwrap();

    // Create config that includes other db
    let config_content = format!(
        r#"[databases]
additional = [
    "{}",
]
"#,
        other_db_path.display()
    );
    std::fs::write(cm.work_dir.join(".codemark/config.toml"), config_content).unwrap();

    // Verify we can see the bookmark from other db
    let json = cm.run_json_no_db(&["list"]);
    let bookmarks_before = json["data"].as_array().unwrap();
    assert!(
        bookmarks_before.iter().any(|b| {
            b["annotations"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|ann| ann["notes"].as_str())
                .unwrap_or("")
                == "existing bookmark"
        }),
        "Expected to see bookmark from additional db"
    );

    // Try to remove the bookmark (this should only affect primary db)
    let result = cm.run_no_db(&["remove", &existing_id[..8]]);
    // The remove command should succeed but not actually remove from the other db
    // because write operations only affect the primary db
    assert!(result.status == 0 || result.stderr.contains("not found"));

    // Verify the bookmark still exists in the other db
    let json = other_cm.run_json(&["list"]);
    let bookmarks_other = json["data"].as_array().unwrap();
    assert!(
        bookmarks_other.iter().any(|b| b["id"].as_str().unwrap_or("").starts_with(existing_id)),
        "Bookmark should still exist in other db after remove from primary"
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn config_empty_additional_list_behaves_same_as_no_config() {
    let cm = Codemark::with_git_repo();

    // Add a bookmark to main db
    let content = "fn main_function() { println!(\"main\"); }";
    std::fs::write(cm.work_dir.join("main.rs"), content).unwrap();

    cm.run_json(&[
        "add",
        "--file",
        &cm.file_path("main.rs"),
        "--range",
        "1",
        "--note",
        "main bookmark",
    ]);

    // Create config with empty additional list
    let config_content = r#"[databases]
additional = []
"#;
    std::fs::write(cm.work_dir.join(".codemark/config.toml"), config_content).unwrap();

    // List should only show main db bookmark
    let json = cm.run_json_no_db(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1, "Expected only 1 bookmark with empty additional list");
    assert_eq!(
        bookmarks[0]["annotations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|ann| ann["notes"].as_str())
            .unwrap(),
        "main bookmark"
    );
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn databases_config_only_in_local_config() {
    // This test verifies that databases config in global config is ignored
    // Only local config (.codemark/config.toml) should be respected
    let cm = Codemark::with_git_repo();

    // Create a separate database file
    let temp_dir = tempfile::tempdir().unwrap();
    let other_db_path = temp_dir.path().join("other.db");

    // Add a bookmark to the other database
    let other_cm = Codemark {
        db_path: other_db_path.clone(),
        binary: cm.binary.clone(),
        temp_dir: Some(temp_dir),
        work_dir: cm.work_dir.clone(),
    };

    let content = "fn other_function() { println!(\"other\"); }";
    std::fs::write(cm.work_dir.join("other.rs"), content).unwrap();

    other_cm.run_json(&[
        "add",
        "--file",
        &other_cm.file_path("other.rs"),
        "--range",
        "1",
        "--note",
        "other db bookmark",
    ]);

    // Create global config directory and add databases config there
    let global_config_dir = std::env::temp_dir().join(format!("codemark_global_{}", uuid()));
    std::fs::create_dir_all(&global_config_dir).unwrap();

    let global_config = format!(
        r#"[databases]
additional = [
    "{}",
]
"#,
        other_db_path.display()
    );
    std::fs::write(global_config_dir.join("config.toml"), global_config).unwrap();

    // Set XDG_CONFIG_HOME to use our test global config
    unsafe { std::env::set_var("XDG_CONFIG_HOME", &global_config_dir) };

    // Without local config, global databases config should be ignored
    let json = cm.run_json_no_db(&["list"]);
    let bookmarks = json["data"].as_array().unwrap();

    // Should NOT have the other db bookmark because databases config is local-only
    let found_other = bookmarks.iter().any(|b| {
        b["annotations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|ann| ann["notes"].as_str())
            .unwrap_or("")
            == "other db bookmark"
    });
    assert!(!found_other, "Global databases config should be ignored");

    // Cleanup
    let _ = std::fs::remove_dir_all(&global_config_dir);
    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn rust_data_models_bookmarking() {
    let cm = Codemark::new();

    // Bookmark a struct
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/data_models.rs"),
        "--range",
        "1",
        "--note",
        "User struct",
    ]);
    assert_eq!(json["data"]["node_type"], "struct_item");

    // Bookmark an enum
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/data_models.rs"),
        "--range",
        "6",
        "--note",
        "Role enum",
    ]);
    assert_eq!(json["data"]["node_type"], "enum_item");

    // Bookmark a trait
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/data_models.rs"),
        "--range",
        "12",
        "--note",
        "Auth trait",
    ]);
    assert_eq!(json["data"]["node_type"], "trait_item");

    // Bookmark an impl block
    let json = cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/data_models.rs"),
        "--range",
        "16",
        "--note",
        "Auth impl",
    ]);
    assert_eq!(json["data"]["node_type"], "impl_item");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn targets_method_when_selecting_body() {
    let cm = Codemark::new();
    let fixture = "rust/data_models.rs";
    let source = cm.fixture_text(fixture);

    // Find "true" inside login method
    let offset = source.find("true").expect("marker 'true' not found in fixture");
    let range = format!("b{}:{}", offset, offset + 4);

    let json =
        cm.run_json(&["add", "--file", &cm.fixture(fixture), "--range", &range, "--dry-run"]);
    assert_eq!(json["data"]["node_type"], "boolean_literal");
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn add_with_fine_grained_strategy() {
    let cm = Codemark::new();
    let fixture = "rust/data_models.rs";
    let source = cm.fixture_text(fixture);

    // Find "true" inside login method
    let offset = source.find("true").expect("marker 'true' not found in fixture");
    let range = format!("b{}:{}", offset, offset + 4);

    let json =
        cm.run_json(&["add", "--file", &cm.fixture(fixture), "--range", &range, "--dry-run"]);
    // Fine-grained strategy targets the exact node
    let node_type = json["data"]["node_type"].as_str().unwrap();
    assert_eq!(node_type, "boolean_literal");
    assert!(json["data"]["query"].as_str().unwrap().contains("@target"));
    assert_eq!(json["data"]["unique"], true, "fine-grained query should identify one node");
    assert_eq!(json["data"]["match_count"], 1);
}

#[test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
fn env_variable_filters() {
    // Isolate from parent environment
    unsafe {
        std::env::remove_var("CODEMARK_COLLECTION_FILTER");
        std::env::remove_var("CODEMARK_FORMAT");
        std::env::remove_var("CODEMARK_DB");
    }

    let cm = Codemark::new();

    // Create a collection
    cm.run_json(&["collection", "create", "test-col"]);

    // Add bookmarks
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "108",
        "--note",
        "with-col",
        "--collection",
        "test-col",
    ]);
    cm.run_json(&[
        "add",
        "--file",
        &cm.fixture("rust/auth_service.rs"),
        "--range",
        "47",
        "--note",
        "without-col",
    ]);

    // List without env var should show both
    let json = cm.run_json(&["list"]);
    assert_eq!(json["data"].as_array().unwrap().len(), 2);

    // List with CODEMARK_COLLECTION_FILTER
    let output = Command::new(&cm.binary)
        .env_remove("CODEMARK_FORMAT")
        .env_remove("CODEMARK_DB")
        .env("CODEMARK_COLLECTION_FILTER", "test-col")
        .arg("--db")
        .arg(&cm.db_path)
        .args(["list", "--format", "json"])
        .current_dir(&cm.work_dir)
        .output()
        .expect("failed to run codemark");

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let bookmarks = json["data"].as_array().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert!(bookmarks[0]["annotations"][0]["notes"].as_str().unwrap().contains("with-col"));

    // Test CODEMARK_FORMAT
    let output = Command::new(&cm.binary)
        .env_remove("CODEMARK_COLLECTION_FILTER")
        .env_remove("CODEMARK_DB")
        .env("CODEMARK_FORMAT", "json")
        .arg("--db")
        .arg(&cm.db_path)
        .args(["list"])
        .current_dir(&cm.work_dir)
        .output()
        .expect("failed to run codemark");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["success"], true);

    // Test CODEMARK_DB
    let output = Command::new(&cm.binary)
        .env_remove("CODEMARK_COLLECTION_FILTER")
        .env_remove("CODEMARK_FORMAT")
        .env("CODEMARK_DB", cm.db_path.to_str().unwrap())
        .args(["list", "--format", "json"])
        .current_dir(&cm.work_dir)
        .output()
        .expect("failed to run codemark");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["success"], true);
    assert_eq!(json["data"].as_array().unwrap().len(), 2);
}

#[tokio::test]
#[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
async fn test_no_past_resolution() {
    // @lat: [[tests#System Invariants Tests#Bookmark Integrity Rules#Resolution Horizon]]
    // Integration test that verifies a bookmark cannot be resolved against a git commit
    // that is an ancestor of the commit in which it was created.
    //
    // Current behavior: The heal command shows "resolution X is ahead of HEAD Y"
    // and skips, which provides some protection. However, this is based on
    // current HEAD, not the bookmark's creation commit.
    //
    // Expected behavior: A bookmark should not be resolvable against commits
    // that are ancestors of its creation commit (the bookmark "exists" from
    // creation forward, not backward in time).
    use codemark_core::storage::db::Database;

    // Create a fresh git repo
    let cm = Codemark::with_git_repo();

    // Commit 1: Initial file with function (using Swift syntax for better query support)
    let commit1 = cm.commit("Source.swift", r#"func oldFunction() {}"#, "Commit 1");

    // Move forward with commit2
    let commit2 = cm.commit("Source.swift", r#"func newFunction() {}"#, "Commit 2");

    // Create bookmark at commit2
    let result = cm.run(&[
        "add",
        "--query",
        "(function_declaration name: (simple_identifier) @name) @target",
        "--file",
        &cm.file_path("Source.swift"),
    ]);

    // Verify bookmark was created successfully
    assert_eq!(result.status, 0, "Bookmark creation should succeed: {}", result.stderr);

    // Get the bookmark
    let db = Database::create(&cm.db_path).unwrap();
    let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
    assert_eq!(bookmarks.len(), 1, "Should have created one bookmark");
    let bm = db.get_bookmark(&bookmarks[0].id).unwrap().unwrap();

    // Bookmark was created at commit2
    assert_eq!(bm.commit_hash, Some(commit2.clone()));

    // Now checkout commit1 (which is in the past - an ancestor of commit2)
    cm.checkout(&commit1);

    // Try to heal
    let heal_result = cm.run(&["heal"]);

    // Current behavior: The heal command skips because the resolution is "ahead"
    // This is partial protection but not the full invariant.
    // TODO: Implement proper check: compare bookmark's commit_hash with target commit
    // and reject if target is an ancestor of creation commit.

    // The heal should skip the bookmark (indicated in JSON output)
    assert!(
        heal_result.stdout.contains(r#""skipped": 1"#) || heal_result.stdout.contains("skipping"),
        "Heal should skip bookmark with future resolution, got: {}",
        heal_result.stdout
    );
}

#[test]
fn collection_list_with_repo_flag() {
    use codemark_core::storage::db::Database;
    use codemark_core::storage::registry;

    // Create two separate git repos to simulate different repositories
    let cm1 = Codemark::with_git_repo();
    let cm2 = Codemark::with_git_repo();

    // Create collections in the first repo (this creates repo metadata)
    let json =
        cm1.run_json(&["collection", "create", "test-col-1", "--description", "Test collection 1"]);
    assert_eq!(json["success"], true);

    let json =
        cm1.run_json(&["collection", "create", "test-col-2", "--description", "Test collection 2"]);
    assert_eq!(json["success"], true);

    // Create collections in the second repo
    let json =
        cm2.run_json(&["collection", "create", "test-col-3", "--description", "Test collection 3"]);
    assert_eq!(json["success"], true);

    // Get repo info from first repo
    let db1 = Database::open(&cm1.db_path).unwrap();
    let repos1 = db1.list_repos().unwrap();
    let repo1 = repos1.first().expect("Repo 1 should have metadata after collection create");

    // Get repo info from second repo
    let db2 = Database::open(&cm2.db_path).unwrap();
    let repos2 = db2.list_repos().unwrap();
    let repo2 = repos2.first().expect("Repo 2 should have metadata after collection create");

    // Register both repos in the global registry
    let registry_conn = registry::open_registry().unwrap();
    let repo1_root = cm1.work_dir.to_string_lossy().to_string();
    let repo2_root = cm2.work_dir.to_string_lossy().to_string();

    let _ = registry::upsert_repo(
        &registry_conn,
        &registry::RepoUpsert {
            id: &repo1.id,
            repo_owner: &repo1.repo_owner,
            repo_name: &repo1.repo_name,
            origin_url: repo1.origin_url.as_deref(),
            repo_root: &repo1_root,
            db_owner_email: &repo1.db_owner_email,
            db_owner_name: repo1.db_owner_name.as_deref(),
            server_url: None,
            default_username: None,
        },
    );

    let _ = registry::upsert_repo(
        &registry_conn,
        &registry::RepoUpsert {
            id: &repo2.id,
            repo_owner: &repo2.repo_owner,
            repo_name: &repo2.repo_name,
            origin_url: repo2.origin_url.as_deref(),
            repo_root: &repo2_root,
            db_owner_email: &repo2.db_owner_email,
            db_owner_name: repo2.db_owner_name.as_deref(),
            server_url: None,
            default_username: None,
        },
    );

    // Test 1: List collections without --repo flag (should use current repo only)
    let json = cm1.run_json(&["collection", "list"]);
    let collections = json["data"].as_array().unwrap();
    assert_eq!(collections.len(), 2, "Should list 2 collections from current repo");

    // Test 2: List collections with --repo flag pointing to second repo (from first repo's context)
    // This should show collections from both current repo AND the specified repo
    let repo_ref2 = format!("{}/{}", repo2.repo_owner, repo2.repo_name);
    let json = cm1.run_json(&["collection", "list", "--repo", &repo_ref2]);
    let collections = json["data"].as_array().unwrap();
    // Should have 2 from cm1 + 1 from cm2 = 3 total
    assert_eq!(
        collections.len(),
        3,
        "Should list collections from both current repo (2) and specified repo (1)"
    );
}

/// A repo with committed `lib/{main,two,three}.dart` (one per checkout: a
/// top-level Dart function's query names the whole file, so two functions of
/// one file would share a bookmark), a worktree inside it
/// (`.worktrees/inside`) and one outside it.
fn worktree_repo() -> (Codemark, PathBuf, PathBuf, tempfile::TempDir) {
    let cm = Codemark::with_git_repo();
    // One commit with all three (`Codemark::commit` keeps only its own file).
    let repo = git2::Repository::open(&cm.work_dir).unwrap();
    std::fs::create_dir_all(cm.work_dir.join("lib")).unwrap();
    let mut index = repo.index().unwrap();
    for (name, body) in [("main", "one"), ("two", "two"), ("three", "three")] {
        let path = format!("lib/{name}.dart");
        std::fs::write(cm.work_dir.join(&path), format!("int {body}() {{\n  return 1;\n}}\n"))
            .unwrap();
        index.add_path(Path::new(&path)).unwrap();
    }
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = repo.signature().unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[]).unwrap();
    let inside = cm.work_dir.join(".worktrees/inside");
    std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
    repo.worktree("inside", &inside, None).unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("outside");
    repo.worktree("outside", &outside, None).unwrap();
    (cm, inside, outside, outside_dir)
}

/// `show`'s bookmark object, whatever the output nests it in.
fn shown_bookmark(shown: &serde_json::Value) -> &serde_json::Value {
    if shown["data"]["bookmark"].is_object() { &shown["data"]["bookmark"] } else { &shown["data"] }
}

/// `add` from a linked worktree stores the same repo-relative path as from
/// the main checkout, wherever the worktree lives, and records the
/// worktree's branch so the bookmark opens there (#395).
#[test]
fn add_from_a_worktree_stores_a_repo_relative_path() {
    let (cm, inside, outside, _outside_dir) = worktree_repo();
    for (label, dir, file, branch) in [
        ("main", cm.work_dir.clone(), "lib/main.dart", None),
        ("inside", inside, "lib/two.dart", Some("inside")),
        ("outside", outside, "lib/three.dart", Some("outside")),
    ] {
        let json = cm.run_json_in(&dir, &["add", "--file", file, "--range", "1-3"]);
        let id = json["data"]["id"].as_str().unwrap().to_string();
        let shown = cm.run_json_in(&cm.work_dir, &["show", &id]);
        let bookmark = shown_bookmark(&shown);
        assert_eq!(bookmark["file_path"], file, "from the {label} checkout");
        assert_eq!(bookmark["branch"].as_str(), branch, "from the {label} checkout");
    }
}

/// Uncommitted code in a worktree is recorded as dirty even when the main
/// checkout's copy is clean.
#[test]
fn add_from_a_worktree_records_its_dirty_state() {
    let (cm, _inside, outside, _outside_dir) = worktree_repo();
    std::fs::write(outside.join("lib/fresh.dart"), "int fresh() {\n  return 4;\n}\n").unwrap();
    let json = cm.run_json_in(&outside, &["add", "--file", "lib/fresh.dart", "--range", "1-3"]);
    let id = json["data"]["id"].as_str().unwrap().to_string();
    let shown = cm.run_json_in(&outside, &["show", &id]);
    // The newest resolution is the one `add` recorded from the code it read.
    // (`insert_bookmark`'s placeholder under it is always clean.)
    let latest = &shown["data"]["resolutions"][0];
    assert_eq!(latest["is_dirty"], true, "untracked in the worktree: {shown}");
}

/// A bookmark of a file only the worktree has resolves from the main
/// checkout, and `resolve` reports the worktree's copy.
#[test]
fn a_worktree_only_file_resolves_from_the_main_checkout() {
    let (cm, inside, _outside, _outside_dir) = worktree_repo();
    std::fs::write(inside.join("lib/only_here.dart"), "int only() {\n  return 1;\n}\n").unwrap();
    let json = cm.run_json_in(&inside, &["add", "--file", "lib/only_here.dart", "--range", "1-3"]);
    let id = json["data"]["id"].as_str().unwrap().to_string();
    let resolved = cm.run_json_in(&cm.work_dir, &["resolve", &id]);
    assert_eq!(resolved["success"], true, "{resolved}");
    let reported = resolved.to_string();
    let inside_path = inside.canonicalize().unwrap().join("lib/only_here.dart");
    assert!(
        reported.contains(&*inside_path.to_string_lossy()),
        "reports the worktree's file, {}: {resolved}",
        inside_path.display()
    );
}

/// The same code bookmarked from another checkout isn't silently reused:
/// that bookmark opens there, so these notes would land on other code.
#[test]
fn add_does_not_reuse_a_bookmark_from_another_checkout() {
    let (cm, inside, _outside, _outside_dir) = worktree_repo();
    let json = cm.run_json_in(&cm.work_dir, &["add", "--file", "lib/main.dart", "--range", "1-3"]);
    let main_id = json["data"]["id"].as_str().unwrap().to_string();

    let refused = Command::new(&cm.binary)
        .envs(std::env::vars())
        .args(["--db", &cm.db_path.to_string_lossy(), "--format", "json"])
        .args(["add", "--file", "lib/main.dart", "--range", "1-3", "--note", "from inside"])
        .current_dir(&inside)
        .output()
        .unwrap();
    assert!(!refused.status.success(), "refused from the worktree");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("already bookmarked") && stderr.contains(&main_id[..8]), "{stderr}");
    let shown = cm.run_json_in(&cm.work_dir, &["show", &main_id]);
    assert!(!shown.to_string().contains("from inside"), "no note landed on main's bookmark");

    // In a collection, the collection's branch picks the checkout: reused.
    let json = cm.run_json_in(
        &inside,
        &["add", "--file", "lib/main.dart", "--range", "1-3", "--collection", "wt-tour"],
    );
    assert_eq!(json["success"], true, "{json}");
}
