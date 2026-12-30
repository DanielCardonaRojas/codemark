//! Which checkout a collection's files are read from.
//!
//! Bookmark paths are repo-relative and resolve against the main checkout (the
//! directory holding `.codemark/codemark.db`), which every worktree shares. A
//! collection made on a feature branch, though, often points at files that only
//! exist on that branch. When some worktree has that branch checked out, the
//! collection is read from that worktree, exactly as if it were the current
//! checkout. When none does, it falls back to the main checkout, and a file
//! that isn't there fails with [`Error::NotCheckedOut`] instead of a bare
//! "cannot read", so the UI can say *why* the code can't be shown.
//!
//! Only the branch decides: a collection's `created_branch`, or for a single
//! bookmark its own `branch` and the branches of the collections holding it.
//! Commit hashes are not consulted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::engine::bookmark::{Bookmark, Collection};
use crate::error::{Error, Result};
use crate::storage::db::Database;
use crate::vfs::{FileProvider, LocalFileProvider, WorktreeFileProvider};

/// Every branch checked out somewhere in the repo, mapped to the working
/// directory it is checked out in. The main checkout is included.
#[derive(Debug, Clone, Default)]
pub struct Worktrees {
    main_root: PathBuf,
    by_branch: HashMap<String, PathBuf>,
}

impl Worktrees {
    /// List the worktrees of the repo whose main checkout is `main_root`.
    ///
    /// Never fails: a directory that isn't a git repo (or can't be read) just
    /// has no worktrees, so everything resolves against the main checkout as
    /// before. Detached-HEAD worktrees are skipped (no branch to match), as are
    /// worktrees whose directory is gone (`git worktree prune` material).
    ///
    /// `main_root` may be a subdirectory of the repo (a `.codemark/` nested
    /// below the top level). Bookmark paths are relative to it, so each
    /// worktree root is mapped to the same subdirectory inside that worktree.
    pub fn discover(main_root: &Path) -> Self {
        let mut by_branch = HashMap::new();
        match open_main_repo(main_root) {
            Ok((repo, subdir)) => {
                if let Some(branch) = head_branch(&repo) {
                    by_branch.insert(branch, main_root.to_path_buf());
                }
                let names = repo
                    .worktrees()
                    .map(|n| n.iter().flatten().map(str::to_string).collect::<Vec<_>>());
                for name in names.unwrap_or_default() {
                    let Ok(wt) = repo.find_worktree(&name) else { continue };
                    if wt.validate().is_err() {
                        tracing::debug!(target: "codemark::git", worktree = %name, "skipping invalid worktree");
                        continue;
                    }
                    let Ok(wt_repo) = git2::Repository::open_from_worktree(&wt) else { continue };
                    let Some(branch) = head_branch(&wt_repo) else { continue };
                    let root = std::fs::canonicalize(wt.path())
                        .unwrap_or_else(|_| wt.path().to_path_buf())
                        .join(&subdir);
                    // The main checkout wins a tie; git refuses to check one
                    // branch out twice, so this only guards odd states.
                    by_branch.entry(branch).or_insert(root);
                }
            }
            Err(e) => {
                tracing::debug!(target: "codemark::git", root = %main_root.display(), error = %e, "no git repo; worktree lookup disabled");
            }
        }
        tracing::debug!(target: "codemark::git", root = %main_root.display(), branches = by_branch.len(), "discovered worktrees");
        Self { main_root: main_root.to_path_buf(), by_branch }
    }

    /// [`discover`](Self::discover) for the repo a database belongs to.
    pub fn for_db(db_path: &Path) -> Self {
        match crate::git::context::repo_root_for_db(db_path) {
            Ok(root) => Self::discover(&root),
            Err(_) => Self::default(),
        }
    }

    /// The main checkout these worktrees belong to.
    pub fn main_root(&self) -> &Path {
        &self.main_root
    }

    /// The worktree `branch` is checked out in, if any.
    pub fn root_for(&self, branch: &str) -> Option<&Path> {
        self.by_branch.get(branch).map(PathBuf::as_path)
    }

    /// Where to read files recorded on `branch`.
    ///
    /// No branch (or an empty one) means the main checkout, as before.
    pub fn checkout_for_branch(&self, branch: Option<&str>) -> Checkout {
        let Some(branch) = branch.filter(|b| !b.is_empty()) else {
            return Checkout::Main;
        };
        match self.by_branch.get(branch) {
            Some(root) if same_dir(root, &self.main_root) => Checkout::Main,
            Some(root) => Checkout::Worktree {
                main_root: self.main_root.clone(),
                root: root.clone(),
                branch: branch.to_string(),
            },
            None => Checkout::NotCheckedOut { branch: branch.to_string() },
        }
    }

    /// Where to read a collection's files: the worktree its `created_branch`
    /// is checked out in.
    pub fn checkout_for_collection(&self, collection: &Collection) -> Checkout {
        self.checkout_for_branch(collection.created_branch.as_deref())
    }

    /// Where to read a single bookmark's file, outside any collection.
    ///
    /// 1. The bookmark's own `branch` (set on forks), if it is checked out
    ///    anywhere, main checkout included: a fork belongs to its branch.
    /// 2. Otherwise the first branch of the collections holding it (newest
    ///    collection first) that has a linked worktree.
    /// 3. Otherwise the main checkout. It is only reported as
    ///    [`Checkout::NotCheckedOut`] when *every* candidate names a branch
    ///    without a worktree, so a bookmark that also lives in a collection on
    ///    the current branch is never dimmed.
    pub fn checkout_for_bookmark(&self, db: &Database, bookmark: &Bookmark) -> Checkout {
        let own = bookmark.branch.as_deref().map(|b| self.checkout_for_branch(Some(b)));
        if let Some(own @ (Checkout::Main | Checkout::Worktree { .. })) = &own {
            return own.clone();
        }
        let mut collections = db.list_collections_for_bookmark(&bookmark.id).unwrap_or_default();
        collections.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let candidates: Vec<Checkout> = bookmark
            .branch
            .as_deref()
            .into_iter()
            .chain(collections.iter().filter_map(|c| c.created_branch.as_deref()))
            .map(|b| self.checkout_for_branch(Some(b)))
            .collect();
        if let Some(wt) = candidates.iter().find(|c| matches!(c, Checkout::Worktree { .. })) {
            return wt.clone();
        }
        match candidates.first() {
            Some(first)
                if candidates.iter().all(|c| matches!(c, Checkout::NotCheckedOut { .. })) =>
            {
                first.clone()
            }
            _ => Checkout::Main,
        }
    }
}

/// Where a collection's (or bookmark's) files are read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checkout {
    /// The main checkout, the database's own repo root. The default, and what
    /// every path resolved against before worktrees were considered.
    Main,
    /// A linked worktree with the branch checked out.
    Worktree { main_root: PathBuf, root: PathBuf, branch: String },
    /// The branch has no worktree. Files are still looked up in the main
    /// checkout (the branch may have been merged), but a missing one fails
    /// with [`Error::NotCheckedOut`].
    NotCheckedOut { branch: String },
}

impl Checkout {
    /// Look up the checkout for `collection` in the repo of the database at
    /// `db_path`. Lists worktrees, so prefer [`Worktrees::checkout_for_collection`]
    /// when resolving many collections.
    pub fn for_collection(db_path: &Path, collection: &Collection) -> Self {
        Worktrees::for_db(db_path).checkout_for_collection(collection)
    }

    /// The branch this checkout was chosen for (`None` for the main checkout).
    pub fn branch(&self) -> Option<&str> {
        match self {
            Checkout::Main => None,
            Checkout::Worktree { branch, .. } | Checkout::NotCheckedOut { branch } => Some(branch),
        }
    }

    /// The linked worktree files are read from, if not the main checkout.
    pub fn worktree_root(&self) -> Option<&Path> {
        match self {
            Checkout::Worktree { root, .. } => Some(root),
            _ => None,
        }
    }

    /// The file provider that reads this checkout.
    ///
    /// Paths handed to it are the main-checkout paths
    /// [`resolve_bookmark_file_path`](crate::git::context::resolve_bookmark_file_path)
    /// produces; a worktree provider re-roots them.
    pub fn provider(&self) -> Box<dyn FileProvider> {
        match self {
            Checkout::Main => Box::new(LocalFileProvider),
            Checkout::Worktree { main_root, root, .. } => {
                Box::new(WorktreeFileProvider::new(main_root, root))
            }
            Checkout::NotCheckedOut { branch } => {
                Box::new(NotCheckedOutFileProvider { branch: branch.clone() })
            }
        }
    }

    /// Fail with [`Error::NotCheckedOut`] when `bookmark`'s file is only on a
    /// branch no worktree has checked out.
    ///
    /// Resolution reports this too, but only once it reads the file, after the
    /// grammar is loaded. Callers that classify failures check this first so
    /// a step that isn't in any checkout says so rather than "No grammar":
    /// installing the grammar wouldn't make it readable.
    pub fn ensure_present(&self, bookmark: &Bookmark, db_path: &Path) -> Result<()> {
        let Checkout::NotCheckedOut { branch } = self else { return Ok(()) };
        let path = crate::git::context::resolve_bookmark_file_path(&bookmark.file_path, db_path)?;
        if path.exists() {
            return Ok(());
        }
        Err(Error::NotCheckedOut { branch: branch.clone(), file: bookmark.file_path.clone() })
    }

    /// Where a bookmark's file (`file_path`, repo-relative) lives in this
    /// checkout: what is shown and opened in an editor.
    ///
    /// In a linked worktree the relative path is joined onto the worktree
    /// root directly, so only that worktree's symlinks apply. Otherwise it is
    /// [`resolve_bookmark_file_path`](crate::git::context::resolve_bookmark_file_path),
    /// as before.
    pub fn path_of(&self, file_path: &str, db_path: &Path) -> Result<PathBuf> {
        match self {
            Checkout::Worktree { root, .. } => Ok(root.join(file_path)),
            _ => crate::git::context::resolve_bookmark_file_path(file_path, db_path),
        }
    }
}

/// Reads the main checkout, but reports a missing file as
/// [`Error::NotCheckedOut`] naming the branch that has it.
struct NotCheckedOutFileProvider {
    branch: String,
}

#[async_trait]
impl FileProvider for NotCheckedOutFileProvider {
    async fn read_file(&self, path: &Path, commit: Option<&str>) -> Result<String> {
        if !LocalFileProvider.exists(path, commit).await {
            tracing::debug!(target: "codemark::git", branch = %self.branch, file = %path.display(), "file only on a branch without a worktree");
            return Err(Error::NotCheckedOut {
                branch: self.branch.clone(),
                file: path.display().to_string(),
            });
        }
        LocalFileProvider.read_file(path, commit).await
    }

    async fn exists(&self, path: &Path, commit: Option<&str>) -> bool {
        LocalFileProvider.exists(path, commit).await
    }

    async fn canonicalize(&self, path: &Path) -> PathBuf {
        LocalFileProvider.canonicalize(path).await
    }

    async fn mtime(&self, path: &Path) -> Option<std::time::SystemTime> {
        LocalFileProvider.mtime(path).await
    }
}

/// Open the main repository whose working tree contains `dir`, searching
/// parent directories (a nested `.codemark/`), and return it with `dir`'s
/// path relative to the main working tree.
fn open_main_repo(dir: &Path) -> std::result::Result<(git2::Repository, PathBuf), git2::Error> {
    let found = git2::Repository::discover(dir)?;
    // The subdirectory is measured within the checkout `dir` is in. For a
    // linked worktree that is the worktree, not the main checkout: measured
    // from the main checkout, a worktree inside it (`.worktrees/x`) read as a
    // project nested at `.worktrees/x/` and every path gained that prefix
    // (#395).
    let workdir = found
        .workdir()
        .ok_or_else(|| git2::Error::from_str("bare repository has no worktrees to read"))?;
    let workdir = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let canonical_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let subdir = canonical_dir.strip_prefix(&workdir).map(Path::to_path_buf).unwrap_or_default();
    let repo = if found.is_worktree() {
        // The database lives in the main checkout, but be safe: hop to it
        // for the list of worktrees.
        git2::Repository::open(found.commondir())?
    } else {
        found
    };
    Ok((repo, subdir))
}

/// The branch `repo`'s HEAD points at, if it is on one (unborn included;
/// a detached HEAD is on none).
pub(crate) fn head_branch(repo: &git2::Repository) -> Option<String> {
    // `head()` fails on an unborn branch; read the symbolic ref instead so a
    // fresh worktree still maps.
    let head = repo.find_reference("HEAD").ok()?;
    let target = head.symbolic_target()?;
    target.strip_prefix("refs/heads/").map(str::to_string)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::bookmark::{BookmarkHealth, Visibility};
    use git2::{IndexAddOption, Repository, Signature};
    use std::fs;

    /// A repo on `main` with `shared.rs`, plus a `feature` branch adding
    /// `only_on_feature.rs`. The main checkout stays on `main`.
    struct Repo {
        root: PathBuf,
        repo: Repository,
    }

    impl Repo {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("codemark_checkout_{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(root.join(".codemark")).unwrap();
            let root = fs::canonicalize(&root).unwrap();
            fs::write(root.join(".gitignore"), ".codemark/\n").unwrap();
            let repo = Repository::init(&root).unwrap();
            repo.set_head("refs/heads/main").unwrap();
            fs::write(root.join("shared.rs"), "fn shared() {}\n").unwrap();
            let main = commit(&repo, "refs/heads/main", None);
            fs::write(root.join("only_on_feature.rs"), "fn feature() {}\n").unwrap();
            commit(&repo, "refs/heads/feature", Some(main));
            // Back to main: drop the feature-only file from the main checkout.
            fs::remove_file(root.join("only_on_feature.rs")).unwrap();
            Repo { root, repo }
        }

        fn add_worktree(&self, branch: &str) -> PathBuf {
            let path = self.root.with_file_name(format!(
                "{}-{branch}",
                self.root.file_name().unwrap().to_string_lossy()
            ));
            let reference = self.repo.find_reference(&format!("refs/heads/{branch}")).unwrap();
            let mut opts = git2::WorktreeAddOptions::new();
            opts.reference(Some(&reference));
            let wt = self.repo.worktree(branch, &path, Some(&opts)).unwrap();
            fs::canonicalize(wt.path()).unwrap()
        }
    }

    fn commit(repo: &Repository, refname: &str, parent: Option<git2::Oid>) -> git2::Oid {
        let mut index = repo.index().unwrap();
        index.add_all(["*"], IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = Signature::now("t", "t@example.com").unwrap();
        let parents: Vec<git2::Commit> =
            parent.map(|p| repo.find_commit(p).unwrap()).into_iter().collect();
        let parents: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(Some(refname), &sig, &sig, "c", &tree, &parents).unwrap()
    }

    fn bookmark(file: &str) -> Bookmark {
        Bookmark {
            id: uuid::Uuid::new_v4().to_string(),
            query: "(identifier) @target".to_string(),
            language: "rust".to_string(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: file.to_string(),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-12-04T00:00:00Z".to_string(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn collection(db: &Database, name: &str, branch: &str, created_at: &str, ids: &[String]) {
        let col = Collection {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            description: None,
            visibility: Visibility::Private,
            created_at: created_at.to_string(),
            created_by: None,
            created_branch: Some(branch.to_string()),
            published_at: None,
            published_commit_sha: None,
            repo_url: None,
            repo_id: None,
            status: None,
            health: None,
            health_computed_at: None,
            updated_at: None,
            imported_from_url: None,
            prompt: None,
        };
        db.insert_collection(&col).unwrap();
        db.add_to_collection(&col.id, ids).unwrap();
    }

    async fn read(checkout: &Checkout, main_root: &Path, rel: &str) -> Result<String> {
        checkout.provider().read_file(&main_root.join(rel), None).await
    }

    #[test]
    fn the_main_checkouts_branch_and_no_branch_both_mean_main() {
        let r = Repo::new();
        let wts = Worktrees::discover(&r.root);
        assert_eq!(wts.checkout_for_branch(Some("main")), Checkout::Main);
        assert_eq!(wts.checkout_for_branch(None), Checkout::Main);
        assert_eq!(wts.checkout_for_branch(Some("")), Checkout::Main);
    }

    #[tokio::test]
    async fn a_branch_checked_out_in_a_worktree_reads_that_worktree() {
        let r = Repo::new();
        let wt_root = r.add_worktree("feature");
        let checkout = Worktrees::discover(&r.root).checkout_for_branch(Some("feature"));
        assert_eq!(checkout.worktree_root(), Some(wt_root.as_path()));

        // The feature-only file reads from the worktree, through the same
        // main-checkout path every bookmark resolves to.
        assert_eq!(
            read(&checkout, &r.root, "only_on_feature.rs").await.unwrap(),
            "fn feature() {}\n"
        );
        let db_path = r.root.join(".codemark").join("codemark.db");
        assert_eq!(
            checkout.path_of("only_on_feature.rs", &db_path).unwrap(),
            wt_root.join("only_on_feature.rs")
        );
    }

    #[tokio::test]
    async fn a_branch_without_a_worktree_falls_back_to_main_then_reports_not_checked_out() {
        let r = Repo::new();
        let checkout = Worktrees::discover(&r.root).checkout_for_branch(Some("feature"));
        assert_eq!(checkout, Checkout::NotCheckedOut { branch: "feature".into() });

        // A file main also has still reads (the branch may have been merged).
        assert_eq!(read(&checkout, &r.root, "shared.rs").await.unwrap(), "fn shared() {}\n");
        // One only the branch has says so.
        let db_path = r.root.join(".codemark").join("codemark.db");
        assert!(checkout.ensure_present(&bookmark("shared.rs"), &db_path).is_ok());
        assert!(matches!(
            checkout.ensure_present(&bookmark("only_on_feature.rs"), &db_path),
            Err(Error::NotCheckedOut { .. })
        ));
        let err = read(&checkout, &r.root, "only_on_feature.rs").await.unwrap_err();
        assert!(
            matches!(err, Error::NotCheckedOut { ref branch, .. } if branch == "feature"),
            "{err:?}"
        );
    }

    /// A symlink in the main checkout must not redirect a worktree read: the
    /// relative path is mapped into the worktree before any link is followed.
    #[cfg(unix)]
    #[tokio::test]
    async fn main_checkout_symlinks_do_not_redirect_worktree_reads() {
        let r = Repo::new();
        let wt_root = r.add_worktree("feature");
        // Main: src -> legacy. Worktree: a real src/ with the file.
        fs::create_dir_all(r.root.join("legacy")).unwrap();
        fs::write(r.root.join("legacy/a.rs"), "fn main_legacy() {}\n").unwrap();
        std::os::unix::fs::symlink(r.root.join("legacy"), r.root.join("src")).unwrap();
        fs::create_dir_all(wt_root.join("src")).unwrap();
        fs::write(wt_root.join("src/a.rs"), "fn feature() {}\n").unwrap();

        let db_path = r.root.join(".codemark").join("codemark.db");
        let checkout = Worktrees::discover(&r.root).checkout_for_branch(Some("feature"));
        let main_path = crate::git::context::main_checkout_path("src/a.rs", &db_path).unwrap();
        assert_eq!(
            checkout.provider().read_file(&main_path, None).await.unwrap(),
            "fn feature() {}\n"
        );
        assert_eq!(checkout.path_of("src/a.rs", &db_path).unwrap(), wt_root.join("src/a.rs"));
    }

    /// A fork's own branch wins when it is checked out, even in the main
    /// checkout and even if a collection holding it has a linked worktree.
    #[test]
    fn a_forks_own_checked_out_branch_wins_over_its_collections_worktrees() {
        let r = Repo::new();
        let db = Database::create(&r.root.join(".codemark").join("codemark.db")).unwrap();
        let mut bm = bookmark("shared.rs");
        bm.branch = Some("main".to_string());
        db.insert_bookmark(&bm).unwrap();
        collection(
            &db,
            "on-feature",
            "feature",
            "2026-12-02T00:00:00Z",
            std::slice::from_ref(&bm.id),
        );
        r.add_worktree("feature");
        assert_eq!(Worktrees::discover(&r.root).checkout_for_bookmark(&db, &bm), Checkout::Main);
    }

    /// Commenting from a worktree reuses a branch-less bookmark that opens
    /// there through its collection (what `add --collection` creates), and
    /// refuses one that opens in the main checkout.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_worktree_reuses_a_bookmark_its_collection_opens_there() {
        use crate::engine::new_bookmark::{NewBookmark, create_from_source};
        let r = Repo::new();
        r.add_worktree("feature");
        let db = Database::create(&r.root.join(".codemark").join("codemark.db")).unwrap();
        let rust = crate::testing::grammar("rust");
        let source = "fn shared() {}\n";
        let new = |branch: Option<&str>| NewBookmark {
            source,
            language: &rust,
            file_path: "shared.rs",
            byte_range: (0, source.len() - 1),
            created_by: "tester",
            repo_id: None,
            commit_hash: None,
            is_dirty: false,
            branch: branch.map(str::to_string),
            collection: None,
        };
        let existing = create_from_source(&db, &new(None)).unwrap();
        // Opens in the main checkout: not this worktree's bookmark.
        assert!(create_from_source(&db, &new(Some("feature"))).is_err());

        collection(
            &db,
            "on-feature",
            "feature",
            "2026-12-02T00:00:00Z",
            std::slice::from_ref(&existing.id),
        );
        let reused = create_from_source(&db, &new(Some("feature"))).unwrap();
        assert_eq!(reused.id, existing.id);
    }

    /// Discovering from inside a linked worktree that lives in the main
    /// checkout (`.worktrees/x`): the worktree isn't a project nested at
    /// `.worktrees/x/`, so no checkout's root gains that prefix (#395).
    #[test]
    fn discovering_from_a_worktree_inside_the_checkout_adds_no_prefix() {
        let r = Repo::new();
        let inside = r.root.join(".worktrees/feature");
        fs::create_dir_all(inside.parent().unwrap()).unwrap();
        let mut opts = git2::WorktreeAddOptions::new();
        let feature = r.repo.find_reference("refs/heads/feature").unwrap();
        opts.reference(Some(&feature));
        r.repo.worktree("feature", &inside, Some(&opts)).unwrap();
        let inside = fs::canonicalize(&inside).unwrap();

        let (_, subdir) = open_main_repo(&inside).unwrap();
        assert_eq!(subdir, PathBuf::new(), "the worktree's own top level");
        let wts = Worktrees::discover(&inside);
        let checkout = wts.checkout_for_branch(Some("feature"));
        let root = checkout.worktree_root().map(Path::to_path_buf).unwrap_or(inside.clone());
        assert_eq!(root, inside, "no .worktrees/feature/ appended");

        // A subdirectory of the worktree is still a nested project there.
        fs::create_dir_all(inside.join("pkg")).unwrap();
        let (_, subdir) = open_main_repo(&inside.join("pkg")).unwrap();
        assert_eq!(subdir, PathBuf::from("pkg"));
    }

    /// A `.codemark/` nested below the repo's top level: paths are relative to
    /// that subdirectory, so the worktree root maps to the same subdirectory.
    #[tokio::test]
    async fn a_nested_database_finds_worktrees_and_reads_the_same_subdirectory() {
        let r = Repo::new();
        let wt_root = r.add_worktree("feature");
        let sub = r.root.join("pkg");
        fs::create_dir_all(sub.join(".codemark")).unwrap();
        fs::create_dir_all(wt_root.join("pkg")).unwrap();
        fs::write(wt_root.join("pkg/nested.rs"), "fn nested() {}\n").unwrap();

        let wts = Worktrees::for_db(&sub.join(".codemark").join("codemark.db"));
        let checkout = wts.checkout_for_branch(Some("feature"));
        assert_eq!(checkout.worktree_root(), Some(wt_root.join("pkg").as_path()));
        assert_eq!(read(&checkout, &sub, "nested.rs").await.unwrap(), "fn nested() {}\n");
        // The main checkout's own branch still means main.
        assert_eq!(wts.checkout_for_branch(Some("main")), Checkout::Main);
    }

    #[test]
    fn a_directory_without_git_resolves_everything_against_main() {
        let dir = std::env::temp_dir().join(format!("codemark_nogit_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let wts = Worktrees::discover(&dir);
        assert_eq!(
            wts.checkout_for_branch(Some("feature")),
            Checkout::NotCheckedOut { branch: "feature".into() }
        );
        assert_eq!(wts.checkout_for_branch(None), Checkout::Main);
    }

    #[test]
    fn a_bookmark_reads_from_any_of_its_collections_worktrees_but_is_dimmed_only_when_all_lack_one()
    {
        let r = Repo::new();
        let db = Database::create(&r.root.join(".codemark").join("codemark.db")).unwrap();
        let bm = bookmark("shared.rs");
        db.insert_bookmark(&bm).unwrap();
        let wts = Worktrees::discover(&r.root);

        // Outside any collection: main.
        assert_eq!(wts.checkout_for_bookmark(&db, &bm), Checkout::Main);

        // Only in a collection on a branch with no worktree: not checked out.
        collection(
            &db,
            "on-feature",
            "feature",
            "2026-12-02T00:00:00Z",
            std::slice::from_ref(&bm.id),
        );
        assert_eq!(
            wts.checkout_for_bookmark(&db, &bm),
            Checkout::NotCheckedOut { branch: "feature".into() }
        );

        // Also in a collection on main: main wins over "not checked out".
        collection(&db, "on-main", "main", "2026-12-01T00:00:00Z", std::slice::from_ref(&bm.id));
        assert_eq!(wts.checkout_for_bookmark(&db, &bm), Checkout::Main);

        // Once feature has a worktree, it wins.
        let wt_root = r.add_worktree("feature");
        let wts = Worktrees::discover(&r.root);
        assert_eq!(wts.checkout_for_bookmark(&db, &bm).worktree_root(), Some(wt_root.as_path()));
    }
}
