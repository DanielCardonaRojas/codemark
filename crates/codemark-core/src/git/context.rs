//! Git context detection and utilities.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use git2::Repository;

/// Git repository context captured at a point in time.
pub struct GitContext {
    pub repo_root: PathBuf,
    pub head_commit: Option<String>,
    pub branch_name: Option<String>,
}

/// User identity detected from git configuration.
pub struct GitIdentity {
    pub user_name: Option<String>,
    pub user_email: Option<String>,
}

/// Repository metadata detected from git configuration.
pub struct GitRepoMetadata {
    pub origin_url: Option<String>,
    pub repo_owner: Option<String>,
    pub repo_name: Option<String>,
    pub repo_root: PathBuf,
}

/// Check if the repository at `repo_path` is clean (no uncommitted changes).
pub fn is_clean(repo_path: &Path) -> Result<bool> {
    tracing::debug!(target: "codemark::git", repo = %repo_path.display(), "checking repo cleanliness");

    let output = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo_path)
        .output()
        .map_err(|e| Error::Git(format!("failed to run git status: {e}")))?;

    if !output.status.success() {
        return Err(Error::Git("git status failed".into()));
    }

    let clean = output.stdout.is_empty();
    tracing::debug!(target: "codemark::git", clean, "repo cleanliness result");
    Ok(clean)
}

/// Check if a specific file in the repository at `repo_path` is clean.
pub fn is_file_clean(repo_path: &Path, file_path: &str) -> Result<bool> {
    tracing::debug!(target: "codemark::git", repo = %repo_path.display(), file = %file_path, "checking file cleanliness");

    let output = std::process::Command::new("git")
        .args(["status", "--porcelain", "--", file_path])
        .current_dir(repo_path)
        .output()
        .map_err(|e| Error::Git(format!("failed to run git status: {e}")))?;

    if !output.status.success() {
        return Err(Error::Git("git status failed".into()));
    }

    let clean = output.stdout.is_empty();
    tracing::debug!(target: "codemark::git", file = %file_path, clean, "file cleanliness result");
    Ok(clean)
}

/// Detect git repo root and HEAD commit. Returns None if not in a git repo.
///
/// Uses `git rev-parse --git-common-dir` to find the repo root, which correctly
/// handles git worktrees (all worktrees share a common .git directory).
pub fn detect_context(from_path: &Path) -> Option<GitContext> {
    tracing::debug!(target: "codemark::git", path = %from_path.display(), "detecting git context");

    // Use git rev-parse to get the common git dir
    let output = std::process::Command::new("git")
        .arg("rev-parse")
        .arg("--git-common-dir")
        .current_dir(from_path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let git_common_dir = String::from_utf8(output.stdout).ok()?;
    let git_common_dir = git_common_dir.trim();
    if git_common_dir.is_empty() {
        return None;
    }

    // Resolve the git common dir relative to the working directory.
    // --git-common-dir may return a relative path like ".git" or an absolute path.
    // For relative paths, resolve from the provided from_path (not CWD) to ensure
    // correctness regardless of where the process is running.
    let git_path = if PathBuf::from(git_common_dir).is_absolute() {
        PathBuf::from(git_common_dir)
    } else {
        from_path.join(git_common_dir)
    };

    // The parent of the git common dir is the repo root
    // For a normal repo: .git -> parent is the repo root
    // For a worktree, this points to the main repo's .git, whose parent is the main repo root
    let repo_root = git_path.parent()?.to_path_buf();

    // Get HEAD commit and branch name using git2 (still reliable for this purpose)
    let repo = git2::Repository::discover(from_path).ok()?;
    let head = repo.head().ok();
    let head_commit =
        head.as_ref().and_then(|r| r.peel_to_commit().ok()).map(|c| c.id().to_string());
    let branch_name = head.as_ref().and_then(|r| r.shorthand()).map(|s| s.to_string());

    tracing::debug!(target: "codemark::git", root = %repo_root.display(), branch = ?branch_name, "detected git context");
    Some(GitContext { repo_root, head_commit, branch_name })
}

/// Detect git user.name and user.email from the repository at the given path.
/// Returns None if not in a git repo or config is not accessible.
pub fn detect_identity(from_path: &Path) -> Option<GitIdentity> {
    let repo = git2::Repository::discover(from_path).ok()?;
    let config = repo.config().ok()?;

    let user_name = config.get_string("user.name").ok();
    let user_email = config.get_string("user.email").ok();

    // If both are None, return None
    if user_name.is_none() && user_email.is_none() {
        return None;
    }

    Some(GitIdentity { user_name, user_email })
}

/// Detect repository metadata from git remote origin.
/// Returns None if not in a git repo or no origin is configured.
pub fn detect_repo_metadata(from_path: &Path) -> Option<GitRepoMetadata> {
    tracing::debug!(target: "codemark::git", path = %from_path.display(), "detecting repo metadata");
    let git_ctx = detect_context(from_path)?;

    // Use git remote get-url to get the origin URL
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(from_path)
        .output()
        .ok()?;

    if !output.status.success() {
        return Some(GitRepoMetadata {
            origin_url: None,
            repo_owner: None,
            repo_name: None,
            repo_root: git_ctx.repo_root,
        });
    }

    let origin_url = String::from_utf8(output.stdout).ok()?;
    let origin_url = origin_url.trim();
    if origin_url.is_empty() {
        return Some(GitRepoMetadata {
            origin_url: None,
            repo_owner: None,
            repo_name: None,
            repo_root: git_ctx.repo_root,
        });
    }

    // Parse owner and repo name from various URL formats:
    // - https://github.com/owner/repo.git
    // - git@github.com:owner/repo.git
    // - ssh://git@github.com/owner/repo.git
    let (repo_owner, repo_name) = parse_git_url(origin_url);

    Some(GitRepoMetadata {
        origin_url: Some(origin_url.to_string()),
        repo_owner,
        repo_name,
        repo_root: git_ctx.repo_root,
    })
}

/// Parse owner and repo name from a git URL.
///
/// Supports HTTPS, SSH, and git protocols.
/// Returns (owner, repo_name) or (None, None) if parsing fails.
fn parse_git_url(url: &str) -> (Option<String>, Option<String>) {
    // Remove .git suffix if present
    let url = url.strip_suffix(".git").unwrap_or(url);

    // Handle SSH format: git@github.com:owner/repo
    if let Some(rest) = url.strip_prefix("git@")
        && let Some((_, path)) = rest.split_once(':')
    {
        return parse_git_path(path);
    }

    // Handle HTTPS format: https://github.com/owner/repo
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://"))
    {
        // Skip the host part and get the path
        // splitn returns an iterator, we need to get the second element (index 1)
        let parts: Vec<&str> = rest.splitn(2, '/').collect();
        if parts.len() > 1 {
            return parse_git_path(parts[1]);
        }
    }

    (None, None)
}

/// Parse owner/repo from a path string.
///
/// Uses the last two path segments to handle nested namespaces (e.g., GitLab groups/subgroups).
fn parse_git_path(path: &str) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        let owner = Some(parts[parts.len() - 2].to_string());
        let repo_name = Some(parts[parts.len() - 1].to_string());
        (owner, repo_name)
    } else {
        (None, None)
    }
}

/// Fallback identity detection using system username when git config is unavailable.
pub fn detect_fallback_identity() -> GitIdentity {
    let user_name = Some(
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "unknown".to_string()),
    );

    let user_email = None;

    GitIdentity { user_name, user_email }
}

/// The checkout a file is in, as [`checkout_for_file`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCheckout {
    /// The directory the file's repo-relative path is measured from.
    pub root: PathBuf,
    /// The branch checked out there when it is a linked worktree (`None`
    /// for the main checkout or a detached worktree). Recorded on a new
    /// bookmark so readers keep opening it in that worktree.
    pub worktree_branch: Option<String>,
}

/// The checkout `file` is in: where its bookmark `file_path` is measured
/// from, and the branch to open it on.
///
/// [`detect_context`]'s `repo_root` is the main checkout, where the database
/// every worktree shares lives. A file in a linked worktree of that same
/// repository is measured from the worktree's root instead, so its path comes
/// out repo-relative (`src/lib.rs`) like everywhere else, not prefixed with
/// the worktree's location (`.worktrees/x/src/lib.rs`), and a worktree
/// outside the main checkout works at all (#395). Anything else (the main
/// checkout, a submodule or an unrelated nested repository) keeps
/// `repo_root`.
///
/// The file is found by its canonical path, as [`relative_to_root`]
/// measures it: a symlink counts where its target is.
pub fn checkout_for_file(repo_root: &Path, file: &Path) -> FileCheckout {
    let file = canonicalize_best_effort(file);
    let worktree = file
        .parent()
        .and_then(|dir| git2::Repository::discover(dir).ok())
        .filter(|repo| repo.is_worktree())
        // The same repository: its common git dir is the one `repo_root`
        // was derived from (`detect_context` takes its parent).
        .filter(|repo| {
            canonicalize_best_effort(repo.commondir()).parent()
                == Some(canonicalize_best_effort(repo_root).as_path())
        });
    let Some(repo) = worktree else {
        return FileCheckout { root: repo_root.to_path_buf(), worktree_branch: None };
    };
    let Some(root) = repo.workdir().map(Path::to_path_buf) else {
        return FileCheckout { root: repo_root.to_path_buf(), worktree_branch: None };
    };
    // Read through the symbolic ref: `head()` fails on a worktree whose
    // branch has no commit yet (`git worktree add --orphan`).
    let worktree_branch = super::checkout::head_branch(&repo);
    tracing::debug!(
        target: "codemark::git",
        worktree = %root.display(),
        branch = ?worktree_branch,
        "file is in a linked worktree; measuring its path from there"
    );
    FileCheckout { root, worktree_branch }
}

/// Make a path relative to the repo root, normalized (no ./, forward slashes only).
pub fn relative_to_root(repo_root: &Path, file_path: &Path) -> Result<String> {
    let abs_file = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(file_path)
    };

    let abs_file = canonicalize_best_effort(&abs_file);
    let abs_root = canonicalize_best_effort(repo_root);

    let rel = abs_file.strip_prefix(&abs_root).map_err(|_| {
        Error::Input(format!(
            "file {} is not under repo root {}",
            abs_file.display(),
            abs_root.display()
        ))
    })?;

    let normalized =
        rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");

    Ok(normalized)
}

/// Get the list of files changed between a commit and HEAD.
/// Returns paths relative to the repo root.
pub fn changed_files_since(from_path: &Path, since_commit: &str) -> Result<Vec<String>> {
    let repo = git2::Repository::discover(from_path)
        .map_err(|e| Error::Git(format!("cannot open repo: {e}")))?;

    let since_obj = repo
        .revparse_single(since_commit)
        .map_err(|e| Error::Git(format!("cannot resolve '{since_commit}': {e}")))?;
    let since_commit = since_obj
        .peel_to_commit()
        .map_err(|e| Error::Git(format!("'{since_commit}' is not a commit: {e}")))?;
    let since_tree =
        since_commit.tree().map_err(|e| Error::Git(format!("cannot get tree: {e}")))?;

    let head = repo
        .head()
        .map_err(|e| Error::Git(format!("cannot get HEAD: {e}")))?
        .peel_to_commit()
        .map_err(|e| Error::Git(format!("HEAD is not a commit: {e}")))?;
    let head_tree = head.tree().map_err(|e| Error::Git(format!("cannot get HEAD tree: {e}")))?;

    let diff = repo
        .diff_tree_to_tree(Some(&since_tree), Some(&head_tree), None)
        .map_err(|e| Error::Git(format!("cannot diff: {e}")))?;

    let mut files = Vec::new();
    for delta in diff.deltas() {
        if let Some(path) = delta.new_file().path() {
            files.push(path.to_string_lossy().to_string());
        }
    }

    files.sort();
    files.dedup();
    Ok(files)
}

/// Read the contents of a file at a specific commit.
/// `file_path` must be relative to the repo root.
pub fn read_file_at_commit(from_path: &Path, commit_sha: &str, file_path: &str) -> Result<String> {
    let repo = git2::Repository::discover(from_path)
        .map_err(|e| Error::Git(format!("cannot open repo: {e}")))?;

    let obj = repo
        .revparse_single(commit_sha)
        .map_err(|e| Error::Git(format!("cannot resolve '{commit_sha}': {e}")))?;
    let commit = obj
        .peel_to_commit()
        .map_err(|e| Error::Git(format!("'{commit_sha}' is not a commit: {e}")))?;
    let tree = commit.tree().map_err(|e| Error::Git(format!("cannot get tree: {e}")))?;

    let entry = tree
        .get_path(Path::new(file_path))
        .map_err(|_| Error::Git(format!("file '{file_path}' not found at commit {commit_sha}")))?;

    let blob =
        entry.to_object(&repo).map_err(|e| Error::Git(format!("cannot read object: {e}")))?;
    let blob = blob.as_blob().ok_or_else(|| Error::Git("object is not a blob".into()))?;

    String::from_utf8(blob.content().to_vec())
        .map_err(|_| Error::Git("file is not valid UTF-8".into()))
}

/// The working directory of the worktree containing `from_path`.
///
/// Unlike [`detect_context`]'s `repo_root` (the main checkout, shared by every
/// worktree), this is the linked worktree the caller is actually in.
pub fn worktree_root(from_path: &Path) -> Option<PathBuf> {
    let repo = git2::Repository::discover(from_path).ok()?;
    repo.workdir().map(|p| p.to_path_buf())
}

/// Find where `file_path` was renamed to between two revisions.
///
/// Diffs the two commits' trees with git's rename detection and returns the new
/// repo-relative path when `file_path` shows up as the source of a rename.
/// Returns `None` when there's no such rename or either revision can't be read.
pub fn find_renamed_path(
    from_path: &Path,
    from_rev: &str,
    to_rev: &str,
    file_path: &str,
) -> Option<String> {
    let repo = git2::Repository::discover(from_path).ok()?;
    let tree_of = |rev: &str| -> Option<git2::Tree<'_>> {
        repo.revparse_single(rev).ok()?.peel_to_commit().ok()?.tree().ok()
    };
    let (from_tree, to_tree) = (tree_of(from_rev)?, tree_of(to_rev)?);
    let mut diff = repo.diff_tree_to_tree(Some(&from_tree), Some(&to_tree), None).ok()?;
    let mut opts = git2::DiffFindOptions::new();
    opts.renames(true);
    diff.find_similar(Some(&mut opts)).ok()?;

    let renamed = diff.deltas().find_map(|delta| {
        if delta.status() != git2::Delta::Renamed {
            return None;
        }
        let old = delta.old_file().path()?.to_str()?.replace('\\', "/");
        if old != file_path {
            return None;
        }
        Some(delta.new_file().path()?.to_str()?.replace('\\', "/"))
    });
    tracing::debug!(target: "codemark::git", from_rev, to_rev, file = %file_path, renamed = ?renamed, "rename lookup");
    renamed
}

/// Check if `ancestor_commit` is an ancestor of `descendant_commit`.
///
/// Returns Ok(true) if `ancestor_commit` is an ancestor of `descendant_commit`.
/// Returns Ok(false) if not (including unrelated branches).
/// Returns Err if repo/commits can't be accessed (graceful degradation).
pub fn is_ancestor(
    repo_path: &Path,
    ancestor_commit: &str,
    descendant_commit: &str,
) -> Result<bool> {
    let repo = Repository::discover(repo_path)
        .map_err(|e| Error::Git(format!("cannot open repo: {e}")))?;
    let ancestor = repo
        .revparse_single(ancestor_commit)
        .and_then(|obj: git2::Object| obj.peel_to_commit())
        .map_err(|e| Error::Git(format!("cannot resolve '{ancestor_commit}': {e}")))?;
    let descendant = repo
        .revparse_single(descendant_commit)
        .and_then(|obj: git2::Object| obj.peel_to_commit())
        .map_err(|e| Error::Git(format!("cannot resolve '{descendant_commit}': {e}")))?;

    // graph_descendant_of returns true if descendant is a descendant of ancestor
    // (i.e., if ancestor is an ancestor of descendant)
    repo.graph_descendant_of(descendant.id(), ancestor.id())
        .map_err(|e| Error::Git(format!("graph check failed: {e}")))
}

/// Check if a commit exists in the repository.
///
/// Returns Ok(true) if the commit exists and is accessible.
/// Returns Ok(false) if the commit does not exist.
/// Returns Err if the repo cannot be accessed.
pub fn commit_exists(repo_path: &Path, commit_hash: &str) -> Result<bool> {
    let repo = Repository::discover(repo_path)
        .map_err(|e| Error::Git(format!("cannot open repo: {e}")))?;

    match repo.revparse_single(commit_hash) {
        Ok(_) => Ok(true),
        // All revparse errors (except repo-level errors above) indicate the commit doesn't exist
        Err(_) => Ok(false),
    }
}

/// Find the nearest ancestor commit from a list of candidate commit hashes.
///
/// Given the current HEAD and a list of candidate commits, returns the commit hash
/// from the list that is an ancestor of HEAD and is "nearest" to HEAD (i.e., has
/// the fewest commits between it and HEAD).
///
/// Returns Ok(Some(commit_hash)) if a valid ancestor is found.
/// Returns Ok(None) if no candidate is an ancestor (or list is empty).
/// Returns Err if repo/HEAD can't be accessed.
pub fn find_nearest_ancestor(
    repo_path: &Path,
    candidate_hashes: &[String],
) -> Result<Option<String>> {
    if candidate_hashes.is_empty() {
        return Ok(None);
    }

    let repo = Repository::discover(repo_path)
        .map_err(|e| Error::Git(format!("cannot open repo: {e}")))?;

    let head = repo.head().map_err(|e| Error::Git(format!("cannot get HEAD: {e}")))?;
    let head_commit =
        head.peel_to_commit().map_err(|e| Error::Git(format!("HEAD is not a commit: {e}")))?;
    let head_id = head_commit.id();

    // Filter to ancestors of HEAD, then find the one with the shortest merge base distance
    let mut nearest: Option<(git2::Oid, usize)> = None;

    for candidate_hash in candidate_hashes {
        let obj = match repo.revparse_single(candidate_hash) {
            Ok(o) => o,
            Err(_) => continue, // Skip commits that don't exist
        };

        let commit = match obj.peel_to_commit() {
            Ok(c) => c,
            Err(_) => continue, // Skip non-commits
        };

        let candidate_id = commit.id();

        // Special case: if candidate IS HEAD, it's always the nearest (distance 0)
        if candidate_id == head_id {
            return Ok(Some(candidate_hash.to_string()));
        }

        // Check if this candidate is an ancestor of HEAD
        if !repo.graph_descendant_of(head_id, candidate_id).unwrap_or(false) {
            continue;
        }

        // Find merge base to determine distance
        let merge_base = repo.merge_base(head_id, candidate_id);
        let distance = match merge_base {
            Ok(base_id) if base_id == candidate_id => {
                // Direct ancestry - count commits from candidate to HEAD
                count_commits_between(&repo, candidate_id, head_id).unwrap_or(usize::MAX)
            }
            Ok(_) => {
                // Not a direct ancestor - use a large distance to deprioritize
                usize::MAX
            }
            Err(_) => continue,
        };

        // Update nearest if this is closer
        match nearest {
            None => nearest = Some((candidate_id, distance)),
            Some((_, current_distance)) if distance < current_distance => {
                nearest = Some((candidate_id, distance));
            }
            Some(_) => {}
        }
    }

    Ok(nearest.map(|(oid, _)| oid.to_string()))
}

/// Count the number of commits from `start` (exclusive) to `end` (inclusive).
///
/// Used to determine how "close" an ancestor commit is to HEAD.
fn count_commits_between(repo: &Repository, start: git2::Oid, end: git2::Oid) -> Result<usize> {
    // Special case: if start == end, there are 0 commits between
    if start == end {
        return Ok(0);
    }

    let mut revwalk = repo.revwalk().map_err(|e| Error::Git(format!("revwalk failed: {e}")))?;
    revwalk.push(end).map_err(|e| Error::Git(format!("push failed: {e}")))?;
    revwalk.hide(start).map_err(|e| Error::Git(format!("hide failed: {e}")))?;

    Ok(revwalk.count())
}

/// Try to canonicalize a path; fall back to the original path if it doesn't exist yet.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The repo root a database's relative bookmark paths are expressed against:
/// the main checkout holding `.codemark/codemark.db`.
///
/// Falls back to the git repo around the database (for a database in a
/// non-standard location, e.g. a temp dir in tests) and finally to the current
/// directory. Always absolute.
pub fn repo_root_for_db(db_path: &Path) -> Result<PathBuf> {
    // Try to determine the repo root from the database path
    // The database is typically at `<repo_root>/.codemark/codemark.db`
    let repo_root_from_db = db_path
        .parent() // .codemark/
        .and_then(|codemark_dir| {
            // Check if the parent directory is named ".codemark"
            if codemark_dir.file_name() == Some(std::ffi::OsStr::new(".codemark")) {
                // db is at repo/.codemark/codemark.db, return the repo root
                codemark_dir.parent().map(|p| p.to_path_buf())
            } else {
                None
            }
        });

    let base_path = if let Some(root) = repo_root_from_db {
        root
    } else {
        // Fallback: try to detect git context starting from the database location
        // This handles cases where the db is in a non-standard location (e.g., temp dirs in tests)
        if let Some(ctx) = detect_context(db_path.parent().unwrap_or(db_path)) {
            ctx.repo_root
        } else {
            // Last resort: use current directory
            std::env::current_dir()?
        }
    };

    // Ensure base_path is absolute; if not, convert it using current_dir
    let base_path = if base_path.is_absolute() {
        base_path
    } else {
        std::env::current_dir()?.join(&base_path).canonicalize().unwrap_or(base_path)
    };

    Ok(base_path)
}

/// A bookmark's file in the main checkout, joined but *not* canonicalized.
///
/// Used as the path handed to a [`FileProvider`](crate::vfs::FileProvider):
/// a worktree provider re-roots it before touching disk, so it must not have
/// followed the main checkout's symlinks first (a `src -> legacy` link on
/// main would otherwise send a worktree read to `legacy/`).
pub fn main_checkout_path(file_path: &str, db_path: &Path) -> Result<PathBuf> {
    Ok(repo_root_for_db(db_path)?.join(file_path))
}

/// Resolve a bookmark's file path to an absolute path.
///
/// Bookmarks store file paths relative to the repo root. This function
/// reconstructs the absolute path by:
/// 1. Using the provided db_path to find the associated repo root
/// 2. Joining the relative file_path with that repo root
/// 3. Falling back to CWD if not in a git repo
pub fn resolve_bookmark_file_path(file_path: &str, db_path: &Path) -> Result<PathBuf> {
    let base_path = repo_root_for_db(db_path)?;

    // Join relative path with base path
    let full_path = base_path.join(file_path);

    // Canonicalize to resolve symlinks and get absolute path
    Ok(canonicalize_best_effort(&full_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::Signature;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn relative_to_root_normalizes() {
        let root = PathBuf::from("/repo");
        let file = PathBuf::from("/repo/src/main.swift");
        // Since these paths don't exist, canonicalize falls back to original
        let rel = relative_to_root(&root, &file).unwrap();
        assert_eq!(rel, "src/main.swift");
        assert!(!rel.starts_with("./"));
        assert!(!rel.contains('\\'));
    }

    /// A repo with one commit, plus a linked worktree of it at `wt_path`.
    fn repo_with_worktree(root: &Path, wt_path: &Path) {
        let repo = git2::Repository::init(root).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("src/lib.rs")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = Signature::now("t", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[]).unwrap();
        if let Some(parent) = wt_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        repo.worktree("wt", wt_path, None).unwrap();
    }

    #[test]
    fn a_worktree_inside_the_checkout_measures_from_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let wt = root.join(".worktrees/wt");
        repo_with_worktree(&root, &wt);
        let ctx = detect_context(&wt).expect("context");
        let file = wt.join("src/lib.rs");
        let base = checkout_for_file(&ctx.repo_root, &file).root;
        assert_eq!(
            relative_to_root(&base, &file).unwrap(),
            "src/lib.rs",
            "no .worktrees/wt/ prefix"
        );
    }

    #[test]
    fn a_worktree_outside_the_checkout_measures_from_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let wt = dir.path().join("elsewhere/wt");
        repo_with_worktree(&root, &wt);
        let ctx = detect_context(&wt).expect("context");
        let file = wt.join("src/lib.rs");
        // Measured from the main checkout, it isn't under it at all.
        assert!(relative_to_root(&ctx.repo_root, &file).is_err());
        let base = checkout_for_file(&ctx.repo_root, &file).root;
        assert_eq!(relative_to_root(&base, &file).unwrap(), "src/lib.rs");
    }

    #[test]
    fn the_main_checkout_and_nested_repos_keep_the_repo_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        repo_with_worktree(&root, &dir.path().join("wt"));
        let ctx = detect_context(&root).expect("context");
        let main_file = root.join("src/lib.rs");
        assert_eq!(
            canonicalize_best_effort(&checkout_for_file(&ctx.repo_root, &main_file).root),
            canonicalize_best_effort(&ctx.repo_root)
        );
        // An unrelated repository nested inside (a vendored checkout, a
        // submodule's own repo) is not this repository's worktree.
        let nested = root.join("vendor/dep");
        git2::Repository::init(&nested).unwrap();
        fs::write(nested.join("x.rs"), "").unwrap();
        let file = nested.join("x.rs");
        let base = checkout_for_file(&ctx.repo_root, &file).root;
        assert_eq!(relative_to_root(&base, &file).unwrap(), "vendor/dep/x.rs");
        assert_eq!(checkout_for_file(&ctx.repo_root, &main_file).worktree_branch, None);
    }

    #[test]
    fn a_worktree_branch_is_named_before_its_first_commit_but_not_when_detached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        repo_with_worktree(&root, &dir.path().join("wt"));
        let git = |args: &[&str]| {
            let out =
                std::process::Command::new("git").args(args).current_dir(&root).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let orphan = dir.path().join("orphan");
        git(&["worktree", "add", "-q", "--orphan", "-b", "fresh", orphan.to_str().unwrap()]);
        fs::write(orphan.join("new.rs"), "").unwrap();
        let detached = dir.path().join("detached");
        git(&["worktree", "add", "-q", "--detach", detached.to_str().unwrap()]);

        let ctx = detect_context(&root).expect("context");
        let fresh = checkout_for_file(&ctx.repo_root, &orphan.join("new.rs"));
        assert_eq!(fresh.worktree_branch.as_deref(), Some("fresh"));
        let detached = checkout_for_file(&ctx.repo_root, &detached.join("src/lib.rs"));
        assert_eq!(detached.worktree_branch, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_counts_where_its_target_is() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        repo_with_worktree(&root, &dir.path().join("wt"));
        std::os::unix::fs::symlink(root.join("src/lib.rs"), root.join("src/link.rs")).unwrap();
        let ctx = detect_context(&root).expect("context");
        let link = root.join("src/link.rs");
        let checkout = checkout_for_file(&ctx.repo_root, &link);
        assert_eq!(relative_to_root(&checkout.root, &link).unwrap(), "src/lib.rs");
    }

    #[test]
    fn relative_to_root_rejects_outside_file() {
        let root = PathBuf::from("/repo");
        let file = PathBuf::from("/other/file.swift");
        assert!(relative_to_root(&root, &file).is_err());
    }

    #[test]
    fn detect_context_in_real_repo() {
        // This test runs from within the codemark repo itself
        let ctx = detect_context(Path::new("."));
        assert!(ctx.is_some());
        let ctx = ctx.unwrap();
        assert!(ctx.repo_root.exists());
        // HEAD should exist since we have commits
        assert!(ctx.head_commit.is_some());
        let commit = ctx.head_commit.unwrap();
        assert_eq!(commit.len(), 40); // full SHA hex
        // Branch name should also exist
        assert!(ctx.branch_name.is_some());
    }

    #[test]
    fn detect_context_outside_repo() {
        let tmp = std::env::temp_dir().join("codemark_test_no_git");
        let _ = fs::create_dir_all(&tmp);
        let ctx = detect_context(&tmp);
        // temp dir might be inside a git repo on some systems, so just check it doesn't panic
        // The important thing is graceful behavior
        drop(ctx);
        let _ = fs::remove_dir(&tmp);
    }

    #[test]
    fn is_ancestor_true() {
        // HEAD~1 should be an ancestor of HEAD in a repo with commits
        let ctx = detect_context(Path::new(".")).unwrap();
        let _head = ctx.head_commit.unwrap();

        // Create a temp repo with known ancestry
        let tmp = std::env::temp_dir().join("codemark_test_ancestor_true");
        let _ = fs::create_dir_all(&tmp);

        let repo = Repository::init(&tmp).unwrap();
        let mut index = repo.index().unwrap();

        // Create first commit
        let path = tmp.join("test.txt");
        fs::write(&path, "initial").unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();
        let parent_commit_oid =
            repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[]).unwrap();
        let parent_commit = repo.find_commit(parent_commit_oid).unwrap();

        // Create second commit
        fs::write(&path, "modified").unwrap();
        let mut index = repo.index().unwrap();
        index.update_all(vec![Path::new("test.txt")], None).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let child_commit_oid =
            repo.commit(Some("HEAD"), &sig, &sig, "modified", &tree, &[&parent_commit]).unwrap();

        let parent_oid = parent_commit_oid.to_string();
        let child_oid = child_commit_oid.to_string();

        // Test that parent is ancestor of child
        let result = is_ancestor(&tmp, &parent_oid, &child_oid);
        assert!(result.is_ok());
        assert!(result.unwrap(), "parent should be ancestor of child");

        // Cleanup
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn is_ancestor_false_unrelated() {
        // Create a temp repo with unrelated branches
        let tmp = std::env::temp_dir().join("codemark_test_ancestor_unrelated");
        let _ = fs::create_dir_all(&tmp);

        let repo = Repository::init(&tmp).unwrap();
        let mut index = repo.index().unwrap();

        // Create first commit on main
        let path = tmp.join("test.txt");
        fs::write(&path, "initial").unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();
        let commit1_oid = repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[]).unwrap();

        // Create an orphan branch
        let mut index = repo.index().unwrap();
        fs::write(&path, "orphan").unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();

        // Create a commit without parent (orphan branch)
        let orphan_oid =
            repo.commit(Some("refs/heads/orphan"), &sig, &sig, "orphan", &tree, &[]).unwrap();

        let commit1_oid_str = commit1_oid.to_string();
        let orphan_oid_str = orphan_oid.to_string();

        // Test that unrelated commits return false
        let result = is_ancestor(&tmp, &commit1_oid_str, &orphan_oid_str);
        assert!(result.is_ok());
        assert!(!result.unwrap(), "unrelated commits should return false");

        // Cleanup
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn is_ancestor_missing_commit_graceful() {
        // Missing commits should return Err, not panic
        let tmp = std::env::temp_dir().join("codemark_test_ancestor_missing");
        let _ = fs::create_dir_all(&tmp);

        let _repo = Repository::init(&tmp).unwrap();
        // Empty repo, no commits

        let result = is_ancestor(&tmp, "nonexistent", "alsofake");
        assert!(result.is_err(), "missing commits should return Err");

        // Cleanup
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_nearest_ancestor_selects_closest() {
        // Create a repo with a chain of commits: A -> B -> C (HEAD)
        let tmp = std::env::temp_dir().join("codemark_test_nearest_ancestor");
        let _ = fs::create_dir_all(&tmp);

        let repo = Repository::init(&tmp).unwrap();
        let mut index = repo.index().unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();

        // Commit A
        let path = tmp.join("test.txt");
        fs::write(&path, "A").unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let commit_a_oid = repo.commit(Some("HEAD"), &sig, &sig, "A", &tree, &[]).unwrap();

        // Commit B
        fs::write(&path, "B").unwrap();
        let mut index = repo.index().unwrap();
        index.update_all(vec![Path::new("test.txt")], None).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let commit_b_oid = repo
            .commit(
                Some("HEAD"),
                &sig,
                &sig,
                "B",
                &tree,
                &[&repo.find_commit(commit_a_oid).unwrap()],
            )
            .unwrap();

        // Commit C (HEAD)
        fs::write(&path, "C").unwrap();
        let mut index = repo.index().unwrap();
        index.update_all(vec![Path::new("test.txt")], None).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let _commit_c_oid = repo
            .commit(
                Some("HEAD"),
                &sig,
                &sig,
                "C",
                &tree,
                &[&repo.find_commit(commit_b_oid).unwrap()],
            )
            .unwrap();

        let commit_a = commit_a_oid.to_string();
        let commit_b = commit_b_oid.to_string();

        // Test: from B and A, should select B (closer to HEAD)
        let candidates = vec![commit_a.clone(), commit_b.clone()];
        let result = find_nearest_ancestor(&tmp, &candidates);
        assert!(result.is_ok());
        let found = result.unwrap();
        assert_eq!(found, Some(commit_b), "should select the closer ancestor (B)");

        // Cleanup
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_nearest_ancestor_empty_list() {
        let tmp = std::env::temp_dir().join("codemark_test_nearest_empty");
        let _ = fs::create_dir_all(&tmp);

        let result = find_nearest_ancestor(&tmp, &[]);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None, "empty list should return None");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_nearest_ancestor_filters_non_ancestors() {
        // Create a repo where only one candidate is an ancestor
        let tmp = std::env::temp_dir().join("codemark_test_nearest_filter");
        let _ = fs::create_dir_all(&tmp);

        let repo = Repository::init(&tmp).unwrap();
        let mut index = repo.index().unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();

        // Commit A (ancestor)
        let path = tmp.join("test.txt");
        fs::write(&path, "A").unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let commit_a_oid = repo.commit(Some("HEAD"), &sig, &sig, "A", &tree, &[]).unwrap();

        // Commit B (HEAD)
        fs::write(&path, "B").unwrap();
        let mut index = repo.index().unwrap();
        index.update_all(vec![Path::new("test.txt")], None).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "B",
            &tree,
            &[&repo.find_commit(commit_a_oid).unwrap()],
        )
        .unwrap();

        // Create an orphan branch (not an ancestor of HEAD)
        fs::write(&path, "orphan").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let orphan_oid =
            repo.commit(Some("refs/heads/orphan"), &sig, &sig, "orphan", &tree, &[]).unwrap();

        let commit_a = commit_a_oid.to_string();
        let orphan = orphan_oid.to_string();

        // Only A should be found (orphan is not an ancestor)
        let candidates = vec![commit_a.clone(), orphan.clone()];
        let result = find_nearest_ancestor(&tmp, &candidates);
        assert!(result.is_ok());
        let found = result.unwrap();
        assert_eq!(found, Some(commit_a), "should filter out non-ancestors");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_bookmark_file_path_standard_db_location() {
        // Test standard database location: <repo>/.codemark/codemark.db
        let tmp =
            std::env::temp_dir().join(format!("codemark_test_resolve_standard_{}", Uuid::new_v4()));
        let _ = fs::create_dir_all(&tmp);

        // Create the standard .codemark directory structure
        let codemark_dir = tmp.join(".codemark");
        let _ = fs::create_dir_all(&codemark_dir);
        let db_path = codemark_dir.join("codemark.db");

        // Create a test file in the repo
        let test_file = tmp.join("src").join("test.swift");
        let _ = fs::create_dir_all(test_file.parent().unwrap());
        fs::write(&test_file, "test content").unwrap();

        // The bookmark stores the path relative to repo root
        let relative_path = "src/test.swift";

        // Resolve should give us the absolute path
        let resolved = resolve_bookmark_file_path(relative_path, &db_path).unwrap();

        // Should resolve to the absolute path of the test file
        assert_eq!(resolved, test_file.canonicalize().unwrap());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_bookmark_file_path_nested_db_location() {
        // Test nested database location (e.g., monorepo subdirectory)
        let tmp =
            std::env::temp_dir().join(format!("codemark_test_resolve_nested_{}", Uuid::new_v4()));
        let _ = fs::create_dir_all(&tmp);

        // Create a nested structure like /repo/subdir/.codemark/codemark.db
        let subdir = tmp.join("subdir");
        let codemark_dir = subdir.join(".codemark");
        let _ = fs::create_dir_all(&codemark_dir);
        let db_path = codemark_dir.join("codemark.db");

        // Create a test file in the subdirectory (repo root for this db)
        let test_file = subdir.join("src").join("lib.swift");
        let _ = fs::create_dir_all(test_file.parent().unwrap());
        fs::write(&test_file, "test content").unwrap();

        // The bookmark stores the path relative to the db's repo root (subdir)
        let relative_path = "src/lib.swift";

        let resolved = resolve_bookmark_file_path(relative_path, &db_path).unwrap();
        assert_eq!(resolved, test_file.canonicalize().unwrap());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_bookmark_file_path_worktree_scenario() {
        // Simulate a worktree scenario:
        // - Main repo at /repo
        // - Worktree at /repo-worktree
        // - Database at /repo/.codemark/codemark.db
        // - File at /repo/src/file.swift
        // - Bookmark stores "src/file.swift" relative to main repo
        //
        // In a real worktree, both main and worktree have the same files,
        // and the database is at the main repo's .codemark directory.
        // The resolution should still work correctly from either location.

        let tmp =
            std::env::temp_dir().join(format!("codemark_test_resolve_worktree_{}", Uuid::new_v4()));
        let _ = fs::create_dir_all(&tmp);

        // Main repo structure
        let main_repo = tmp.join("main_repo");
        let codemark_dir = main_repo.join(".codemark");
        let _ = fs::create_dir_all(&codemark_dir);
        let db_path = codemark_dir.join("codemark.db");

        // Create the file in the main repo (where the db expects it)
        let test_file = main_repo.join("src").join("feature.swift");
        let _ = fs::create_dir_all(test_file.parent().unwrap());
        fs::write(&test_file, "feature content").unwrap();

        // The bookmark stores "src/feature.swift" relative to the db's repo root
        let relative_path = "src/feature.swift";

        // Resolve from db path should give us main_repo/src/feature.swift
        let resolved = resolve_bookmark_file_path(relative_path, &db_path).unwrap();

        // The resolved path should match the actual file location
        assert_eq!(resolved, test_file.canonicalize().unwrap());

        // Clean up
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_bookmark_file_path_with_deeply_nested_file() {
        let tmp =
            std::env::temp_dir().join(format!("codemark_test_resolve_deep_{}", Uuid::new_v4()));
        let _ = fs::create_dir_all(&tmp);

        let codemark_dir = tmp.join(".codemark");
        let _ = fs::create_dir_all(&codemark_dir);
        let db_path = codemark_dir.join("codemark.db");

        // Create a deeply nested file structure
        let test_file =
            tmp.join("src").join("modules").join("core").join("utils").join("helpers.swift");
        let _ = fs::create_dir_all(test_file.parent().unwrap());
        fs::write(&test_file, "deep content").unwrap();

        let relative_path = "src/modules/core/utils/helpers.swift";

        let resolved = resolve_bookmark_file_path(relative_path, &db_path).unwrap();
        assert_eq!(resolved, test_file.canonicalize().unwrap());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_bookmark_file_path_fallback_for_missing_file() {
        // Test that canonicalize_best_effort falls back gracefully
        // when the file doesn't exist (e.g., deleted file in stale bookmark)
        let tmp =
            std::env::temp_dir().join(format!("codemark_test_resolve_missing_{}", Uuid::new_v4()));
        let _ = fs::create_dir_all(&tmp);

        let codemark_dir = tmp.join(".codemark");
        let _ = fs::create_dir_all(&codemark_dir);
        let db_path = codemark_dir.join("codemark.db");

        // Don't create the actual file - simulate a stale bookmark
        let relative_path = "deleted/file.swift";

        // Should still return a path (joined with repo root)
        let resolved = resolve_bookmark_file_path(relative_path, &db_path).unwrap();
        let expected = tmp.join("deleted").join("file.swift");
        assert_eq!(resolved, expected);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_git_url_https() {
        let (owner, repo) = parse_git_url("https://github.com/owner/repo.git");
        assert_eq!(owner, Some("owner".to_string()));
        assert_eq!(repo, Some("repo".to_string()));
    }

    #[test]
    fn parse_git_url_https_without_git() {
        let (owner, repo) = parse_git_url("https://github.com/owner/repo");
        assert_eq!(owner, Some("owner".to_string()));
        assert_eq!(repo, Some("repo".to_string()));
    }

    #[test]
    fn parse_git_url_ssh() {
        let (owner, repo) = parse_git_url("git@github.com:owner/repo.git");
        assert_eq!(owner, Some("owner".to_string()));
        assert_eq!(repo, Some("repo".to_string()));
    }

    #[test]
    fn parse_git_url_ssh_without_git() {
        let (owner, repo) = parse_git_url("git@github.com:owner/repo");
        assert_eq!(owner, Some("owner".to_string()));
        assert_eq!(repo, Some("repo".to_string()));
    }

    #[test]
    fn parse_git_url_ssh_protocol() {
        let (owner, repo) = parse_git_url("ssh://git@github.com/owner/repo.git");
        assert_eq!(owner, Some("owner".to_string()));
        assert_eq!(repo, Some("repo".to_string()));
    }

    #[test]
    fn parse_git_url_invalid() {
        let (owner, repo) = parse_git_url("not-a-git-url");
        assert_eq!(owner, None);
        assert_eq!(repo, None);
    }

    #[test]
    fn parse_git_url_with_nested_path() {
        let (owner, repo) = parse_git_url("https://github.com/owner/group/repo.git");
        // parse_git_path takes last two parts to handle nested namespaces
        assert_eq!(owner, Some("group".to_string()));
        assert_eq!(repo, Some("repo".to_string()));
    }

    #[test]
    fn detect_identity_from_git_config() {
        // This test runs from within the codemark repo itself
        let identity = detect_identity(Path::new("."));
        // Should have at least user.name or user.email configured in most dev environments
        // If not, the test still passes as long as it doesn't panic
        drop(identity);
    }

    #[test]
    fn test_detect_fallback_identity() {
        let identity = detect_fallback_identity();
        // Should always return at least a username or "unknown"
        assert!(identity.user_name.is_some());
    }

    /// Helper: create a temp git repo with an initial commit.
    fn create_git_repo() -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("codemark_test_file_clean_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();

        let repo = Repository::init(&tmp).unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();

        // Create initial commit so HEAD exists
        let path = tmp.join("init.txt");
        fs::write(&path, "init").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("init.txt")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "initial commit", &tree, &[]).unwrap();

        tmp
    }

    #[test]
    fn test_is_file_clean_committed_file() {
        let repo_path = create_git_repo();
        let file = repo_path.join("test.txt");
        fs::write(&file, "committed content").unwrap();

        // Stage and commit
        let repo = Repository::open(&repo_path).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "add test.txt", &tree, &[&head]).unwrap();

        let result = is_file_clean(&repo_path, "test.txt");
        assert!(result.is_ok());
        assert!(result.unwrap(), "committed file should be clean");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn test_is_file_clean_modified_file() {
        let repo_path = create_git_repo();
        let file = repo_path.join("test.txt");
        fs::write(&file, "original").unwrap();

        let repo = Repository::open(&repo_path).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "add test.txt", &tree, &[&head]).unwrap();

        // Modify without staging
        fs::write(&file, "modified").unwrap();

        let result = is_file_clean(&repo_path, "test.txt");
        assert!(result.is_ok());
        assert!(!result.unwrap(), "modified unstaged file should not be clean");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn test_is_file_clean_staged_file() {
        let repo_path = create_git_repo();
        let file = repo_path.join("test.txt");
        fs::write(&file, "original").unwrap();

        let repo = Repository::open(&repo_path).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test User", "test@example.com").unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "add test.txt", &tree, &[&head]).unwrap();

        // Modify and stage (but don't commit)
        fs::write(&file, "staged changes").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        index.write().unwrap();

        let result = is_file_clean(&repo_path, "test.txt");
        assert!(result.is_ok());
        assert!(!result.unwrap(), "staged but uncommitted file should not be clean");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn test_is_file_clean_untracked_file() {
        let repo_path = create_git_repo();
        // Write a new file without adding or committing
        let file = repo_path.join("new.txt");
        fs::write(&file, "untracked").unwrap();

        let result = is_file_clean(&repo_path, "new.txt");
        assert!(result.is_ok());
        assert!(!result.unwrap(), "untracked file should not be clean");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn test_is_file_clean_non_git_dir() {
        let tmp = std::env::temp_dir().join(format!("codemark_test_no_git_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();

        let result = is_file_clean(&tmp, "anything.txt");
        assert!(result.is_err(), "non-git directory should return Err");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_is_file_clean_nonexistent_file() {
        let repo_path = create_git_repo();

        // Ask about a file that doesn't exist — porcelain output is empty
        let result = is_file_clean(&repo_path, "missing.txt");
        assert!(result.is_ok());
        assert!(result.unwrap(), "nonexistent file should show as clean (empty porcelain)");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn detect_repo_metadata_from_current_repo() {
        // Test with the current codemark repo
        let metadata = detect_repo_metadata(Path::new("."));
        assert!(metadata.is_some());
        let metadata = metadata.unwrap();
        // repo_root should be set
        assert!(metadata.repo_root.exists());
        // origin_url might or might not be set depending on git config
    }

    #[test]
    fn test_commit_exists_with_valid_commit() {
        let repo_path = create_git_repo();

        // Get the HEAD commit
        let repo = Repository::open(&repo_path).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let commit_hash = head.id().to_string();

        // Should exist
        let result = commit_exists(&repo_path, &commit_hash);
        assert!(result.is_ok());
        assert!(result.unwrap(), "valid commit should exist");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn test_commit_exists_with_invalid_commit() {
        let repo_path = create_git_repo();

        // Should not exist
        let result = commit_exists(&repo_path, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert!(result.is_ok());
        assert!(!result.unwrap(), "invalid commit should not exist");

        let _ = fs::remove_dir_all(&repo_path);
    }

    #[test]
    fn test_commit_exists_non_git_dir() {
        let tmp = std::env::temp_dir().join(format!("codemark_test_no_git_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();

        let result = commit_exists(&tmp, "anyhash");
        assert!(result.is_err(), "non-git directory should return Err");

        let _ = fs::remove_dir_all(&tmp);
    }
}
