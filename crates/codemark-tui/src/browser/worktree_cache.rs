//! Process-wide cache of each repo's branch → worktree map.
//!
//! Listing worktrees opens every worktree's repository, so it must stay off
//! the per-keypress path. The collection rows (worktree icon), the preview
//! pane and the editor action all read from here; `FocusGained` calls
//! [`invalidate`] so a branch checked out (or a worktree removed) while the
//! TUI was in the background is picked up on return.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use codemark_core::engine::bookmark::Collection;
use codemark_core::git::checkout::{Checkout, Worktrees};

static CACHE: Mutex<Option<HashMap<PathBuf, Arc<Worktrees>>>> = Mutex::new(None);

/// The worktrees of the repo whose database is at `db_path`.
pub(crate) fn for_db(db_path: &Path) -> Arc<Worktrees> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(HashMap::new)
        .entry(db_path.to_path_buf())
        .or_insert_with(|| {
            tracing::debug!(target: "codemark::git", db = %db_path.display(), "listing worktrees");
            Arc::new(Worktrees::for_db(db_path))
        })
        .clone()
}

/// The worktrees of the repo rooted at `repo_root` (its database being
/// `<repo_root>/.codemark/codemark.db`).
pub(crate) fn for_root(repo_root: &Path) -> Arc<Worktrees> {
    for_db(&repo_root.join(".codemark").join("codemark.db"))
}

/// Forget every listed repo so the next lookup lists worktrees afresh.
pub(crate) fn invalidate() {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache = None;
}

/// Whether `collection` is read from a linked worktree (its branch is checked
/// out somewhere other than the main checkout). Drives the worktree icon
/// after the collection's name, as lazygit marks such branches.
pub(crate) fn in_linked_worktree(worktrees: &Worktrees, collection: &Collection) -> bool {
    matches!(worktrees.checkout_for_collection(collection), Checkout::Worktree { .. })
}
