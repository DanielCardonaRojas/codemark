//! Listing the files a repository tracks.
//!
//! Front ends that let the user pick a file to bookmark (the TUI's bookmark
//! creation mode) list what `git ls-files` would: the entries of the index.
//! Reading the index through `git2` avoids spawning a subprocess per repo.

use crate::error::{Error, Result};
use std::path::Path;

/// The file mode git records for a submodule (a "gitlink").
const GITLINK_MODE: u32 = 0o160000;

/// Repo-relative paths of the files in `repo_root`'s git index, sorted.
///
/// `repo_root` may be a project nested in a larger git repo (a
/// `pkg/.codemark/` with no `pkg/.git`): the enclosing repo is found, only
/// the entries under `pkg/` are kept, and they are returned relative to
/// `pkg/`, as that project's bookmarks are.
///
/// Submodules are skipped: their entry is a commit, not a file. A path can
/// appear once per merge stage while a conflict is unresolved; it is listed
/// once. Files deleted from the working tree but still staged are included
/// (the caller decides what to do when it can't read one).
pub fn tracked_files(repo_root: &Path) -> Result<Vec<String>> {
    let (repo, prefix) = open_with_prefix(repo_root)?;
    let index = repo.index().map_err(|e| Error::Git(format!("reading the index: {e}")))?;
    let mut files: Vec<String> = index
        .iter()
        .filter(|entry| entry.mode != GITLINK_MODE)
        .filter_map(|entry| String::from_utf8(entry.path).ok())
        .filter_map(|path| path.strip_prefix(prefix.as_str()).map(str::to_string))
        .collect();
    files.sort();
    files.dedup();
    tracing::debug!(
        target: "codemark::git",
        repo = %repo_root.display(),
        count = files.len(),
        "listed tracked files"
    );
    Ok(files)
}

/// The working tree to read `repo_root`'s files from, preferring the
/// checkout `cwd` is in.
///
/// `repo_root` is where the project's `.codemark/` lives: the parent of the
/// repository's common git dir (see
/// [`detect_context`](super::context::detect_context)). That is the main
/// checkout of an ordinary clone, but for a bare clone it is no checkout at
/// all: the directory holding `.bare/` (or the one holding `repo.git/`),
/// which has no index to list and no files to read. And from a linked
/// worktree, the main checkout's files aren't the ones being worked on.
///
/// So when `cwd` is in a checkout (main or linked) of the same repository,
/// that checkout is used, with a nested project's subdirectory (`pkg/`)
/// appended. Otherwise a bare clone falls back to its first worktree, and
/// anything else keeps `repo_root`. Paths under the result are still
/// repo-relative, as bookmarks store them (the same in every worktree).
pub fn checkout_root(repo_root: &Path, cwd: Option<&Path>) -> std::path::PathBuf {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let root = canonical(repo_root);
    let here = cwd.and_then(|cwd| git2::Repository::discover(cwd).ok());
    if let Some(here) = &here
        && let Some(workdir) = here.workdir()
    {
        let common = canonical(here.commondir());
        // `repo_root` is this repository's own root (detect_context's).
        if common.parent() == Some(root.as_path()) {
            tracing::debug!(target: "codemark::git", repo = %repo_root.display(), checkout = %workdir.display(), "reading files from the current checkout");
            return workdir.to_path_buf();
        }
        // A project nested in this repository's main checkout.
        if let Ok(main) = git2::Repository::discover(repo_root)
            && canonical(main.commondir()) == common
            && let Some(main_workdir) = main.workdir()
            && let Ok(sub) = root.strip_prefix(canonical(main_workdir))
        {
            let checkout = workdir.join(sub);
            tracing::debug!(target: "codemark::git", repo = %repo_root.display(), checkout = %checkout.display(), "reading a nested project's files from the current checkout");
            return checkout;
        }
    }
    // Not launched from one of its checkouts: a bare clone still has to be
    // read from one of its worktrees.
    if let Some(repo) = bare_repo_at(&root)
        && let Some(workdir) = first_worktree(&repo)
    {
        tracing::debug!(target: "codemark::git", repo = %repo_root.display(), checkout = %workdir.display(), "bare repository: reading files from its first worktree");
        return workdir;
    }
    repo_root.to_path_buf()
}

/// The bare repository whose common git dir sits directly in `root` (already
/// canonical), as [`detect_context`](super::context::detect_context) derives
/// `root` from it: `root/.bare` behind a `root/.git` file, or a `root/x.git`.
///
/// Only a lone bare repository with worktrees is taken from among `root`'s
/// subdirectories: several (`a.git` and `b.git` side by side) leave no way
/// to tell which this project is.
fn bare_repo_at(root: &Path) -> Option<git2::Repository> {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let is_ours =
        |repo: &git2::Repository| repo.is_bare() && canonical(repo.path()).parent() == Some(root);
    // `root/.git` (a `gitdir:` file pointing at `.bare`) is found by opening
    // `root` itself, without searching above it.
    let no_search = git2::RepositoryOpenFlags::NO_SEARCH;
    match git2::Repository::open_ext(root, no_search, std::iter::empty::<&Path>()) {
        Ok(repo) if is_ours(&repo) => return Some(repo),
        // `root` is a repository of its own (an ordinary checkout): a bare
        // repository nested in it is someone else's.
        Ok(_) => return None,
        Err(_) => {}
    }
    // Nor is one nested in a project inside an ordinary checkout (a
    // `/repo/pkg/.codemark/` holding `/repo/pkg/vendor.git`).
    if let Ok(enclosing) = git2::Repository::discover(root)
        && let Some(workdir) = enclosing.workdir()
        && root.starts_with(canonical(workdir))
    {
        return None;
    }
    let mut found: Vec<(std::path::PathBuf, git2::Repository)> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        // Cheap checks before opening: a bare repo has `HEAD` and `objects/`.
        .filter(|dir| dir.join("HEAD").is_file() && dir.join("objects").is_dir())
        .filter_map(|dir| {
            // Not `open_bare`, which would take an ordinary clone's `.git`
            // for a bare repository: its `core.bare` says otherwise.
            git2::Repository::open_ext(&dir, no_search, std::iter::empty::<&Path>()).ok()
        })
        .filter(|repo| is_ours(repo) && repo.worktrees().is_ok_and(|w| !w.is_empty()))
        .map(|repo| (canonical(repo.path()), repo))
        .collect();
    // A symlink to the same repository (`alias.git -> mono.git`) is not a
    // second one.
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    if found.len() > 1 {
        tracing::debug!(target: "codemark::git", root = %root.display(), "several bare repositories here; not picking one");
        return None;
    }
    found.pop().map(|(_, repo)| repo)
}

/// The working tree of `repo`'s first (by name) valid linked worktree.
fn first_worktree(repo: &git2::Repository) -> Option<std::path::PathBuf> {
    let names = repo.worktrees().ok()?;
    let mut names: Vec<&str> = names.iter().flatten().collect();
    names.sort_unstable();
    names.into_iter().find_map(|name| {
        let worktree = repo.find_worktree(name).ok()?;
        worktree.validate().ok()?;
        Some(worktree.path().to_path_buf())
    })
}

/// Where the project at `repo_root` sits in its git repository's tree, as
/// a prefix for its project-relative paths: `"pkg/"` for a project nested
/// at `pkg/`, `""` at the repository's root. Git trees and the index name
/// files by this full path, so a project-relative path needs it before
/// being looked up there (say, to compare a file with HEAD).
pub fn project_prefix(repo_root: &Path) -> Result<String> {
    open_with_prefix(repo_root).map(|(_, prefix)| prefix)
}

/// The repository enclosing `repo_root`, and [`project_prefix`].
fn open_with_prefix(repo_root: &Path) -> Result<(git2::Repository, String)> {
    let repo = git2::Repository::discover(repo_root)
        .map_err(|e| Error::Git(format!("opening {}: {e}", repo_root.display())))?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| Error::Git(format!("{} is a bare repository", repo_root.display())))?;
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    // Git paths use `/` on every platform.
    let prefix = canonical(repo_root)
        .strip_prefix(canonical(workdir))
        .map(|sub| {
            let sub: Vec<String> =
                sub.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            if sub.is_empty() { String::new() } else { format!("{}/", sub.join("/")) }
        })
        .unwrap_or_default();
    Ok((repo, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn commit_all(repo: &git2::Repository) {
        let mut index = repo.index().unwrap();
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("t", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[]).unwrap();
    }

    #[test]
    fn lists_tracked_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("README.md"), "hi").unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        commit_all(&repo);

        // Untracked and ignored files are not listed.
        fs::write(dir.path().join("notes.txt"), "untracked").unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("target/out.rs"), "ignored").unwrap();

        let files = tracked_files(dir.path()).unwrap();
        assert_eq!(files, vec![".gitignore", "README.md", "src/main.rs"]);
    }

    #[test]
    fn keeps_a_staged_file_deleted_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join("gone.rs"), "fn f() {}").unwrap();
        commit_all(&repo);
        fs::remove_file(dir.path().join("gone.rs")).unwrap();

        assert_eq!(tracked_files(dir.path()).unwrap(), vec!["gone.rs"]);
    }

    #[test]
    fn skips_submodule_entries() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join("lib.rs"), "").unwrap();
        commit_all(&repo);
        // A gitlink entry, as `git submodule add` stages.
        let mut index = repo.index().unwrap();
        let head = repo.head().unwrap().target().unwrap();
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: GITLINK_MODE,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: head,
                flags: 0,
                flags_extended: 0,
                path: b"vendor/dep".to_vec(),
            })
            .unwrap();
        index.write().unwrap();

        assert_eq!(tracked_files(dir.path()).unwrap(), vec!["lib.rs"]);
    }

    #[test]
    fn a_nested_project_lists_its_own_files_relative_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("pkg/src")).unwrap();
        fs::write(dir.path().join("pkg/src/lib.rs"), "").unwrap();
        fs::write(dir.path().join("pkg/Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("top.rs"), "").unwrap();
        // A sibling whose name starts like the project's.
        fs::create_dir_all(dir.path().join("pkgs")).unwrap();
        fs::write(dir.path().join("pkgs/other.rs"), "").unwrap();
        commit_all(&repo);

        let files = tracked_files(&dir.path().join("pkg")).unwrap();
        assert_eq!(files, vec!["Cargo.toml", "src/lib.rs"]);
        assert_eq!(project_prefix(&dir.path().join("pkg")).unwrap(), "pkg/");
        assert_eq!(project_prefix(dir.path()).unwrap(), "");
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A repo at `<tmp>/src` on `main` with `lib.rs` and `pkg/mod.rs`.
    fn source_repo(tmp: &Path) -> std::path::PathBuf {
        let src = tmp.join("src");
        fs::create_dir_all(src.join("pkg")).unwrap();
        fs::write(src.join("lib.rs"), "").unwrap();
        fs::write(src.join("pkg/mod.rs"), "").unwrap();
        git(&src, &["init", "-q"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "init"]);
        src
    }

    fn canon(p: &Path) -> std::path::PathBuf {
        fs::canonicalize(p).unwrap()
    }

    /// What the TUI's finder does: find the root as the CLI does, then list
    /// the files of the checkout it reads from.
    fn finder_files(cwd: &Path) -> Vec<String> {
        let root = crate::git::context::detect_context(cwd).unwrap().repo_root;
        tracked_files(&checkout_root(&root, Some(cwd))).unwrap()
    }

    #[test]
    fn a_bare_clone_with_a_dot_bare_dir_reads_the_current_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source_repo(tmp.path());
        let mono = tmp.path().join("mono");
        fs::create_dir_all(&mono).unwrap();
        git(&mono, &["clone", "-q", "--bare", src.to_str().unwrap(), ".bare"]);
        fs::write(mono.join(".git"), "gitdir: ./.bare\n").unwrap();
        git(&mono, &["worktree", "add", "-q", "main"]);
        git(&mono, &["worktree", "add", "-q", "-b", "feature", "feature"]);
        fs::write(mono.join("feature/new.rs"), "").unwrap();
        git(&mono.join("feature"), &["add", "new.rs"]);

        // The root has no index of its own: this is the original bug.
        let root = crate::git::context::detect_context(&mono.join("main")).unwrap().repo_root;
        assert_eq!(canon(&root), canon(&mono));
        assert!(tracked_files(&root).is_err());

        assert_eq!(finder_files(&mono.join("main")), vec!["lib.rs", "pkg/mod.rs"]);
        assert_eq!(finder_files(&mono.join("feature")), vec!["lib.rs", "new.rs", "pkg/mod.rs"]);
        // From a subdirectory of a worktree, still that worktree.
        assert_eq!(
            canon(&checkout_root(&root, Some(&mono.join("main/pkg")))),
            canon(&mono.join("main"))
        );
        // Launched elsewhere: the first worktree by name.
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(
            canon(&checkout_root(&root, Some(elsewhere.path()))),
            canon(&mono.join("feature"))
        );
        assert_eq!(canon(&checkout_root(&root, None)), canon(&mono.join("feature")));
    }

    #[test]
    fn a_bare_clone_with_worktrees_inside_it_reads_the_current_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source_repo(tmp.path());
        let bare = tmp.path().join("mono.git");
        git(tmp.path(), &["clone", "-q", "--bare", src.to_str().unwrap(), "mono.git"]);
        git(&bare, &["worktree", "add", "-q", "main"]);

        assert_eq!(finder_files(&bare.join("main")), vec!["lib.rs", "pkg/mod.rs"]);
        // Launched elsewhere: its worktree, found inside the root.
        let root = crate::git::context::detect_context(&bare.join("main")).unwrap().repo_root;
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(canon(&checkout_root(&root, Some(elsewhere.path()))), canon(&bare.join("main")));
        assert_eq!(canon(&checkout_root(&root, None)), canon(&bare.join("main")));

        // A symlink to it is the same repository, not a second one.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&bare, tmp.path().join("alias.git")).unwrap();
            assert_eq!(canon(&checkout_root(&root, None)), canon(&bare.join("main")));
        }

        // A second bare clone with a worktree beside it: no telling which.
        git(tmp.path(), &["clone", "-q", "--bare", src.to_str().unwrap(), "other.git"]);
        git(&tmp.path().join("other.git"), &["worktree", "add", "-q", "main"]);
        assert_eq!(checkout_root(&root, None), root);
    }

    #[test]
    fn a_linked_worktree_of_an_ordinary_clone_reads_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source_repo(tmp.path());
        git(&src, &["worktree", "add", "-q", "-b", "feature", ".worktrees/feature"]);
        let wt = src.join(".worktrees/feature");
        fs::write(wt.join("new.rs"), "").unwrap();
        git(&wt, &["add", "new.rs"]);

        assert_eq!(finder_files(&wt), vec!["lib.rs", "new.rs", "pkg/mod.rs"]);
        assert_eq!(finder_files(&src), vec!["lib.rs", "pkg/mod.rs"]);
        // A project nested at `pkg/` maps onto the worktree's `pkg/`.
        assert_eq!(canon(&checkout_root(&src.join("pkg"), Some(&wt))), canon(&wt.join("pkg")));
        // Launched outside the repository: the root as given.
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(checkout_root(&src, Some(elsewhere.path())), src);
        // Nor does a bare repository (with a worktree) nested in it.
        git(&src, &["clone", "-q", "--bare", ".", "vendor.git"]);
        git(&src.join("vendor.git"), &["worktree", "add", "-q", "../vendor-wt"]);
        assert_eq!(checkout_root(&src, Some(elsewhere.path())), src);
        assert_eq!(checkout_root(&src, None), src);
        // Or nested in a project inside it (`pkg/.codemark/`).
        git(&src, &["clone", "-q", "--bare", ".", "pkg/vendor.git"]);
        git(&src.join("pkg/vendor.git"), &["worktree", "add", "-q", "../../pkg-vendor-wt"]);
        let pkg = canon(&src.join("pkg"));
        assert_eq!(checkout_root(&pkg, Some(elsewhere.path())), pkg);
    }

    #[test]
    fn errors_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(tracked_files(dir.path()).is_err());
    }
}
