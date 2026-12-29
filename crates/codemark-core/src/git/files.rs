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

    #[test]
    fn errors_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(tracked_files(dir.path()).is_err());
    }
}
