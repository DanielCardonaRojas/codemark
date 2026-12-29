//! Writing a comment from the code preview: `c` comments on the code under
//! the cursor, `r` replies to the comment the cursor is on, `E` edits your
//! latest comment in that thread, `d` deletes the thread the cursor is on
//! (after a confirmation).
//!
//! The anchor is generated when the draft opens, so a cursor outside the
//! bookmark's deepest landmark is caught right away instead of after the user
//! has typed a comment. It offers to bookmark that code (its own enclosing
//! landmark, added to the entered collection) and comment there instead.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Widget, Wrap};
use std::sync::Arc;
use syntect::highlighting::Theme;

use codemark_core::engine::bookmark::BookmarkComment;
use codemark_core::engine::comment_anchor::{self, CommentAnchor};

use super::BrowserLayout;
use super::inline_threads::{bookmark_span, trimmed_line_span};
use super::mention_complete::{self, MentionCandidate};
use super::text_area::TextArea;
use crate::component::highlight;

/// What saving the draft will create.
#[derive(Debug, Clone)]
pub(crate) enum DraftKind {
    /// A new comment anchored to the code under the cursor.
    Anchored(CommentAnchor),
    /// A reply to the thread with this root comment id.
    Reply { root_id: String },
    /// A new body for the existing comment with this id.
    Edit { comment_id: String },
}

/// Which pane of the draft modal is showing. Only anchored drafts have a
/// query, so replies stay on [`DraftTab::Body`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DraftTab {
    /// The comment text, editable.
    #[default]
    Body,
    /// The generated anchor query, read-only.
    Query,
}

/// A comment `c` couldn't anchor because the code was outside the shown
/// bookmark's scope, waiting for the user to accept bookmarking that code.
#[derive(Debug, Clone)]
pub struct OutOfScopeComment {
    /// The repo whose database the bookmark goes into (`None` → focused).
    repo_root: Option<String>,
    /// The bookmark shown, whose step the new one is inserted after.
    source_bookmark_id: String,
    /// Repo-relative path of the file shown.
    file_path: String,
    /// The shown bookmark's repo, so the new one dedups against its siblings.
    repo_id: Option<String>,
    language: codemark_core::parser::languages::Language,
    /// The file as the preview showed it, so the bookmark targets what the
    /// user saw (possibly a linked worktree's copy).
    code: String,
    /// Byte range to bookmark: the comment's enclosing landmark.
    scope: (usize, usize),
    /// Byte range the comment targets.
    comment_range: (usize, usize),
    /// The entered collection to add the bookmark to.
    collection: Option<String>,
}

/// A comment being typed in the modal.
#[derive(Debug, Clone)]
pub(crate) struct CommentDraft {
    bookmark_id: String,
    repo_root: Option<String>,
    kind: DraftKind,
    body: TextArea,
    tab: DraftTab,
    /// Wrapped rows of the Query tab scrolled past.
    query_scroll: usize,
    /// The furthest the Query tab can scroll, as of its last render (wrapping
    /// depends on the modal's width, which only rendering knows).
    query_scroll_max: std::cell::Cell<usize>,
    /// Where the Query tab was last drawn, so only the wheel over it scrolls.
    query_area: std::cell::Cell<ratatui::layout::Rect>,
    /// The anchor query, syntax-highlighted with the theme it was built for,
    /// so rendering doesn't re-parse it every frame. Rebuilt on theme change.
    query_highlight: std::cell::RefCell<Option<(Arc<Theme>, Vec<Line<'static>>)>>,
    /// Where the Body and Query tab labels were last drawn, so a click on
    /// one switches to it (empty for drafts without a Query tab).
    tab_areas: std::cell::Cell<[(DraftTab, ratatui::layout::Rect); 2]>,
    /// Agents an `@` can complete to, read when the first `@` is typed.
    mentions: Option<Vec<MentionCandidate>>,
    /// The highlighted row of the `@` list.
    mention_sel: usize,
    /// The `@` (byte offset) whose list Esc closed, until another is typed.
    mention_dismissed: Option<usize>,
}

impl CommentDraft {
    pub(super) fn new(
        bookmark_id: String,
        repo_root: Option<String>,
        kind: DraftKind,
        body: TextArea,
    ) -> Self {
        Self {
            bookmark_id,
            repo_root,
            kind,
            body,
            tab: DraftTab::Body,
            query_scroll: 0,
            query_scroll_max: Default::default(),
            query_area: Default::default(),
            query_highlight: Default::default(),
            tab_areas: Default::default(),
            mentions: None,
            mention_sel: 0,
            mention_dismissed: None,
        }
    }

    /// The `@` list to show: where the `@` is, the names matching what
    /// follows it, and the highlighted row. `None` when there is none.
    fn mention_list(&self) -> Option<(usize, Vec<&MentionCandidate>, usize)> {
        if self.tab != DraftTab::Body {
            return None;
        }
        let (at, query) = mention_complete::active_query(self.body.text(), self.body.cursor())?;
        if self.mention_dismissed == Some(at) {
            return None;
        }
        let shown = mention_complete::filter(self.mentions.as_deref()?, query);
        if shown.is_empty() {
            return None;
        }
        let sel = self.mention_sel.min(shown.len() - 1);
        Some((at, shown, sel))
    }

    /// Move the Query tab by `delta` wrapped rows, clamped to what its last
    /// render could show.
    fn scroll_query(&mut self, delta: isize) {
        let max = self.query_scroll_max.get();
        self.query_scroll = self.query_scroll.min(max).saturating_add_signed(delta).min(max);
    }

    fn title(&self) -> &'static str {
        match self.kind {
            DraftKind::Anchored(_) => " New comment ",
            DraftKind::Reply { .. } => " Reply ",
            DraftKind::Edit { .. } => " Edit comment ",
        }
    }

    /// The anchor `query`, syntax-highlighted with the current preview theme
    /// (cached per theme).
    fn highlighted_query(&self, query: &str) -> Vec<Line<'static>> {
        let theme = crate::component::code_preview::current_default_theme();
        let mut cache = self.query_highlight.borrow_mut();
        if let Some((cached, lines)) = cache.as_ref()
            && Arc::ptr_eq(cached, &theme)
        {
            return lines.clone();
        }
        let lines: Vec<Line<'static>> =
            highlight::highlight_lines(query, highlight::QUERY_EXTENSION, &theme)
                .into_iter()
                .map(|spans| {
                    Line::from(
                        spans
                            .into_iter()
                            .map(|(fg, text)| Span::styled(text, Style::default().fg(fg)))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
        *cache = Some((theme, lines.clone()));
        lines
    }

    fn anchor(&self) -> Option<&CommentAnchor> {
        match &self.kind {
            DraftKind::Anchored(anchor) => Some(anchor),
            DraftKind::Reply { .. } | DraftKind::Edit { .. } => None,
        }
    }

    fn footer(&self) -> &'static str {
        match (self.anchor(), self.tab) {
            (None, _) => " Enter new line · Ctrl+S save · Esc cancel ",
            (Some(_), DraftTab::Body) => " Enter new line · Tab query · Ctrl+S save · Esc cancel ",
            (Some(_), DraftTab::Query) => " ↑↓ scroll · Tab body · Ctrl+S save · Esc cancel ",
        }
    }

    /// A line above the body saying what the draft is for. New comments have
    /// none: the code they target stays highlighted behind the modal (the
    /// cursor node or line, or the visual selection, kept until it closes).
    fn context(&self) -> Option<&'static str> {
        match &self.kind {
            DraftKind::Anchored(_) => None,
            DraftKind::Reply { .. } => Some("Replying to the comment under the cursor"),
            DraftKind::Edit { .. } => Some("Editing your comment"),
        }
    }
}

impl BrowserLayout {
    /// `c` in the code preview: open a draft anchored to the code under the
    /// cursor: the visual (`v`) selection, else the node at the cursor column
    /// in selection mode, else the whole line. Returns whether the key was
    /// used.
    pub(super) fn open_comment_draft(&mut self) -> bool {
        self.flush_pending_step_preview();
        let Some(step) = self.right_pane.current_step() else { return false };
        if !step.resolved {
            self.notify(
                false,
                "This bookmark doesn't resolve right now; heal it before commenting".into(),
            );
            return true;
        }
        let bookmark = step.bookmark.clone();
        let bookmark_lines = (step.line_number, step.line_end.unwrap_or(step.line_number));
        let bookmark_bytes = step.byte_range;
        let bookmark_bytes_source = step.byte_range_source;
        let Some(preview) = self.right_pane.steps.get_step_preview_mut() else { return false };
        let Some((line, col)) = preview.cursor_position() else { return false };
        let visual = preview.visual_selection();
        let code = preview.code().to_string();
        let bookmark_bytes =
            super::inline_threads::trusted_range(&code, bookmark_bytes, bookmark_bytes_source);

        let comment_range = if let Some(((l1, c1), (l2, c2))) = visual {
            selection_span(&code, (l1, c1), (l2, c2)).ok_or("the selection is outside the code")
        } else {
            match col.and_then(|c| point_offset(&code, line, c)) {
                Some(offset) => Ok((offset, offset)),
                None => trimmed_line_span(&code, line, line).ok_or("the cursor line is blank"),
            }
        };
        let anchor = (|| {
            let language = bookmark.grammar()?;
            let bookmark_range = bookmark_span(&code, bookmark_lines, bookmark_bytes)
                .ok_or_else(|| codemark_core::error::Error::Input("empty bookmark range".into()))?;
            let comment_range =
                comment_range.map_err(|e| codemark_core::error::Error::Input(e.into()))?;
            comment_anchor::generate_comment_anchor_from_source(
                &code,
                &language,
                bookmark_range,
                comment_range,
            )
        })();

        match anchor {
            // A visual selection stays painted while the modal is open, so the
            // commented span stays visible; closing the draft clears it.
            Ok(anchor) => {
                self.comment_draft = Some(CommentDraft::new(
                    bookmark.id,
                    self.right_pane.active_repo_root.clone(),
                    DraftKind::Anchored(anchor),
                    TextArea::default(),
                ));
            }
            Err(codemark_core::error::Error::CommentOutOfScope {
                landmark,
                start_line,
                end_line,
            }) => {
                // Only reached once the comment range was found.
                if let Ok(comment_range) = comment_range {
                    self.offer_bookmark_for_comment(
                        &bookmark,
                        code,
                        comment_range,
                        (landmark, start_line, end_line),
                    );
                }
            }
            Err(e) => self.notify(false, e.to_string()),
        }
        true
    }

    /// The code under the cursor is outside the bookmark's scope: offer to
    /// bookmark it (its enclosing function, type...) and comment there,
    /// instead of only saying it can't be done.
    fn offer_bookmark_for_comment(
        &mut self,
        bookmark: &codemark_core::engine::bookmark::Bookmark,
        code: String,
        comment_range: (usize, usize),
        (landmark, start_line, end_line): (String, usize, usize),
    ) {
        let out_of_scope = format!(
            "Comments on this bookmark must target code inside `{landmark}` \
             (lines {start_line}-{end_line})."
        );
        let scope = bookmark.grammar().and_then(|language| {
            let scope =
                comment_anchor::bookmark_range_for_comment(&code, &language, comment_range)?;
            Ok((language, scope))
        });
        let (language, scope) = match scope {
            Ok(found) => found,
            Err(why) => {
                tracing::debug!(target: "codemark::comments", %why, "no bookmark to offer for an out-of-scope comment");
                self.notify(false, format!("{out_of_scope} {why}"));
                return;
            }
        };
        let collection = (!self.right_pane.overview_active)
            .then(|| self.right_pane.active_tour_name.clone())
            .flatten();
        let into = collection.as_deref().map_or(String::new(), |c| format!(" in \"{c}\""));
        let message = format!(
            "This code is outside the bookmark.\n\nCreate a new bookmark{into} and comment there?"
        );
        tracing::debug!(
            target: "codemark::comments",
            file = %bookmark.file_path,
            ?scope,
            ?collection,
            "offering a bookmark for an out-of-scope comment"
        );
        let mut dialog = super::ConfirmDialog::new(
            "Outside Bookmark",
            message,
            super::DialogAction::BookmarkForComment(Box::new(OutOfScopeComment {
                repo_root: self.right_pane.active_repo_root.clone(),
                source_bookmark_id: bookmark.id.clone(),
                file_path: bookmark.file_path.clone(),
                repo_id: bookmark.repo_id.clone(),
                language,
                code,
                scope,
                comment_range,
                collection,
            })),
        );
        // Nothing is lost by confirming, so Enter goes straight through.
        dialog.selected = super::DialogButton::Confirm;
        self.request_confirmation(dialog);
    }

    /// A confirmed [`OutOfScopeComment`]: create the bookmark, add it to the
    /// collection on screen (after the current step), show it, and open the
    /// comment draft on it.
    pub(super) fn bookmark_for_comment(&mut self, pending: &OutOfScopeComment) {
        use codemark_core::engine::new_bookmark::{NewBookmark, create_from_source};
        let db = self.workspace.db_for(pending.repo_root.as_deref());
        // The code may come from a linked worktree: date it from there.
        let root = match &self.right_pane.active_checkout {
            codemark_core::git::checkout::Checkout::Worktree { root, .. } => root.clone(),
            _ => codemark_core::storage::Workspace::project_root(db),
        };
        let branch = match &self.right_pane.active_checkout {
            codemark_core::git::checkout::Checkout::Worktree { branch, .. } => Some(branch.clone()),
            _ => None,
        };
        let commit_hash =
            codemark_core::git::context::detect_context(&root).and_then(|ctx| ctx.head_commit);
        // Judge the code the user saw, not the file now on disk: it may have
        // changed since the preview loaded.
        let is_dirty = commit_hash.as_deref().is_none_or(|commit| {
            codemark_core::git::context::read_file_at_commit(&root, commit, &pending.file_path)
                .map_or(true, |committed| committed != pending.code)
        });
        let author = comment_author();
        let created = create_from_source(
            db,
            &NewBookmark {
                source: &pending.code,
                language: &pending.language,
                file_path: &pending.file_path,
                byte_range: pending.scope,
                created_by: &author,
                repo_id: pending.repo_id.clone(),
                commit_hash,
                is_dirty,
                branch,
                collection: pending.collection.as_deref(),
            },
        );
        let created = match created {
            Ok(created) => created,
            Err(e) => {
                tracing::warn!(target: "codemark::comments", error = %e, "bookmark for comment failed");
                self.notify(false, format!("Could not bookmark the code: {e}"));
                return;
            }
        };

        // Into the collection on screen, right after the step it came from.
        let collection = pending
            .collection
            .as_deref()
            .and_then(|name| db.get_collection_by_name(name).ok().flatten());
        let mut added_to = None;
        if let Some(collection) = &collection {
            let already = db
                .list_bookmarks_in_collection(&collection.id)
                .is_ok_and(|bms| bms.iter().any(|bm| bm.id == created.id));
            // Stored positions can have gaps: go by the source step's own.
            let at = db
                .collection_position(&collection.id, &pending.source_bookmark_id)
                .ok()
                .flatten()
                .map(|position| position + 1);
            if !already
                && let Err(e) =
                    db.add_to_collection_at(&collection.id, std::slice::from_ref(&created.id), at)
            {
                tracing::warn!(target: "codemark::comments", error = %e, "adding the new bookmark to the collection failed");
                self.notify(false, format!("Bookmarked, but not added to the collection: {e}"));
            }
            added_to = Some(collection.name.clone());
        }
        tracing::debug!(
            target: "codemark::comments",
            id = %created.id,
            is_new = created.is_new,
            ?added_to,
            "bookmark created for an out-of-scope comment"
        );

        // Show the new bookmark, then rebuild the lists around it.
        self.cancel_inflight_preview();
        let db = self.workspace.db_for(pending.repo_root.as_deref());
        let shown = match &collection {
            Some(collection) => {
                let shown = self.right_pane.load_collection_live_at(
                    db,
                    collection,
                    &mut self.session_cache,
                    super::right_pane::StepTarget::Bookmark(&created.id),
                );
                if shown {
                    self.spawn_collection_live_resolve();
                }
                shown
            }
            None => false,
        };
        if !shown {
            self.right_pane.load_bookmark_live(db, &created.id, &mut self.session_cache);
        }
        self.refresh_all_panels();

        let anchor = comment_anchor::generate_comment_anchor_from_source(
            &pending.code,
            &pending.language,
            created.byte_range,
            pending.comment_range,
        );
        match anchor {
            Ok(anchor) => {
                self.comment_draft = Some(CommentDraft::new(
                    created.id,
                    pending.repo_root.clone(),
                    DraftKind::Anchored(anchor),
                    TextArea::default(),
                ));
            }
            Err(e) => {
                tracing::warn!(target: "codemark::comments", error = %e, "comment anchor on the new bookmark failed");
                self.notify(false, format!("Bookmarked, but the comment can't anchor there: {e}"));
            }
        }
    }

    /// `r` in the code preview: reply to the thread under the cursor. Returns
    /// `false` when the cursor is on no thread, so the key falls through.
    pub(super) fn open_reply_draft(&mut self) -> bool {
        self.flush_pending_step_preview();
        let Some(step) = self.right_pane.current_step() else { return false };
        let bookmark_id = step.bookmark.id.clone();
        let Some(preview) = self.right_pane.steps.get_step_preview_mut() else { return false };
        let Some(root_id) = preview.focused_thread_id().map(str::to_string) else { return false };
        self.comment_draft = Some(CommentDraft::new(
            bookmark_id,
            self.right_pane.active_repo_root.clone(),
            DraftKind::Reply { root_id },
            TextArea::default(),
        ));
        true
    }

    /// `E` in the code preview: edit your most recent comment in the thread
    /// under the cursor. Returns `false` when the cursor is on no thread, so
    /// the key falls through.
    pub(super) fn open_edit_draft(&mut self) -> bool {
        self.open_edit_draft_as(&comment_author())
    }

    fn open_edit_draft_as(&mut self, author: &str) -> bool {
        self.flush_pending_step_preview();
        let Some(step) = self.right_pane.current_step() else { return false };
        let bookmark_id = step.bookmark.id.clone();
        let Some(preview) = self.right_pane.steps.get_step_preview() else { return false };
        let Some(thread) = preview.focused_inline_thread() else { return false };
        let Some(entry) = thread.entries.iter().rev().find(|e| e.author == author) else {
            self.notify(false, format!("No comment by {author} in this thread to edit"));
            return true;
        };
        self.comment_draft = Some(CommentDraft::new(
            bookmark_id,
            self.right_pane.active_repo_root.clone(),
            DraftKind::Edit { comment_id: entry.id.clone() },
            TextArea::new(entry.body.clone()),
        ));
        true
    }

    /// `d` in the code preview: ask to delete the thread under the cursor.
    /// Returns `false` when the cursor is on no thread, so the key falls
    /// through.
    pub(super) fn confirm_delete_thread(&mut self) -> bool {
        self.flush_pending_step_preview();
        let Some(step) = self.right_pane.current_step() else { return false };
        let bookmark_id = step.bookmark.id.clone();
        let Some(preview) = self.right_pane.steps.get_step_preview() else { return false };
        let Some(thread) = preview.focused_inline_thread() else { return false };
        let root_id = thread.root_id.clone();
        let Some(root) = thread.entries.first() else { return false };
        let excerpt = excerpt(&root.body, 60);
        let replies = match thread.entries.len() - 1 {
            0 => String::new(),
            1 => "\n1 reply will be deleted too.".to_string(),
            n => format!("\n{n} replies will be deleted too."),
        };
        let message = format!("Delete {}'s comment \"{excerpt}\"?{replies}", root.author);
        self.request_confirmation(super::ConfirmDialog::new(
            "Delete Comment",
            message,
            super::DialogAction::DeleteCommentThread {
                root_id,
                bookmark_id,
                repo_root: self.right_pane.active_repo_root.clone(),
            },
        ));
        true
    }

    /// Delete a confirmed thread and refresh the preview's comments.
    pub(super) fn delete_comment_thread(
        &mut self,
        root_id: &str,
        bookmark_id: &str,
        repo_root: Option<&str>,
    ) {
        let db = self.workspace.db_for(repo_root);
        match db.delete_comment_thread(root_id) {
            Ok(removed) => {
                tracing::debug!(target: "codemark::comments", %root_id, removed, "thread deleted from TUI");
                // The dialog is modal, so the step is normally unchanged; if it
                // isn't, the other bookmark's comments are fresh on its next load.
                if self.right_pane.current_step().is_some_and(|s| s.bookmark.id == bookmark_id) {
                    self.right_pane.reload_step_comments(db);
                }
                let message = match removed {
                    0 => "Comment was already gone".to_string(),
                    1 => "Comment deleted".to_string(),
                    n => format!("Comment and {} replies deleted", n - 1),
                };
                self.notify(true, message);
            }
            Err(e) => {
                tracing::warn!(target: "codemark::comments", error = %e, "failed to delete comment thread");
                self.notify(false, format!("Delete failed: {e}"));
            }
        }
    }

    /// Keys while the draft is open: type, Enter for a new line, arrows /
    /// Home / End to move the cursor, Tab to flip an anchored draft between
    /// its body and its (read-only) query, Ctrl+S to save, Esc to cancel.
    /// Always handled (the modal swallows input).
    pub(super) fn handle_comment_draft_key(&mut self, key: &ratatui::crossterm::event::KeyEvent) {
        if self.handle_mention_key(key) {
            return;
        }
        self.edit_comment_draft(key);
        self.load_mention_candidates();
        if let Some(draft) = self.comment_draft.as_mut() {
            // What's typed changes the matches: start at the top again. Off
            // the `@` word, a closed list may open again on the next `@`.
            draft.mention_sel = 0;
            if mention_complete::active_query(draft.body.text(), draft.body.cursor()).is_none() {
                draft.mention_dismissed = None;
            }
        }
    }

    /// Keys for an open `@` list: ↑/↓ move through it, Tab or Enter put the
    /// name in (with a space after it), Esc closes it and keeps the draft.
    /// Returns whether the key went to the list.
    fn handle_mention_key(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> bool {
        use ratatui::crossterm::event::KeyCode;
        let Some(draft) = self.comment_draft.as_mut() else { return false };
        let Some((at, shown, sel)) = draft.mention_list() else { return false };
        let (len, name) = (shown.len(), shown[sel].name.clone());
        match key.code {
            KeyCode::Up => draft.mention_sel = sel.checked_sub(1).unwrap_or(len - 1),
            KeyCode::Down => draft.mention_sel = (sel + 1) % len,
            KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => {
                // The whole word goes, not just what's before the cursor:
                // completing `@open|code` gives `@opencode`, not
                // `@opencode code`.
                let (text, cursor) = (draft.body.text(), draft.body.cursor());
                // The cursor ends after the separator, so the finished word
                // no longer counts as being typed: an existing one is kept
                // (and stepped over), else a space is added.
                let end = mention_complete::word_end(text, cursor);
                let sep = text[end..].chars().next().filter(|c| c.is_whitespace());
                let end = end + sep.map_or(0, char::len_utf8);
                let sep = sep.map_or_else(|| " ".to_string(), String::from);
                draft.body.replace_around_cursor(at, end, &format!("@{name}{sep}"));
                draft.mention_sel = 0;
            }
            KeyCode::Esc => draft.mention_dismissed = Some(at),
            _ => return false,
        }
        true
    }

    /// Read the agents an `@` can name, once per draft, when the first `@`
    /// is typed (it syncs Claude Code's sessions, so not on every key).
    fn load_mention_candidates(&mut self) {
        let Some(draft) = self.comment_draft.as_ref() else { return };
        if draft.mentions.is_some()
            || mention_complete::active_query(draft.body.text(), draft.body.cursor()).is_none()
        {
            return;
        }
        let db = self.workspace.db_for(draft.repo_root.as_deref());
        let found = mention_complete::candidates(db);
        if let Some(draft) = self.comment_draft.as_mut() {
            draft.mentions = Some(found);
        }
    }

    /// The draft's own keys (the `@` list had none of it).
    fn edit_comment_draft(&mut self, key: &ratatui::crossterm::event::KeyEvent) {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        let Some(draft) = self.comment_draft.as_mut() else { return };
        match key.code {
            KeyCode::Esc => self.close_comment_draft(),
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.save_comment_draft()
            }
            KeyCode::Tab | KeyCode::BackTab if draft.anchor().is_some() => {
                draft.tab = match draft.tab {
                    DraftTab::Body => DraftTab::Query,
                    DraftTab::Query => DraftTab::Body,
                };
            }
            _ if draft.tab == DraftTab::Query => match key.code {
                KeyCode::Up => draft.scroll_query(-1),
                KeyCode::Down => draft.scroll_query(1),
                KeyCode::Home => draft.query_scroll = 0,
                _ => {}
            },
            _ => {
                draft.body.handle_key(key);
            }
        }
    }

    /// A left click on a tab label switches to it; the mouse wheel over the
    /// draft's Query tab scrolls it (the body follows its caret instead; the
    /// wheel elsewhere does nothing). The modal swallows mouse input, so
    /// this is always handled.
    pub(super) fn handle_comment_draft_mouse(
        &mut self,
        mouse: &ratatui::crossterm::event::MouseEvent,
    ) {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let Some(draft) = self.comment_draft.as_mut() else { return };
        let pos = ratatui::layout::Position::new(mouse.column, mouse.row);
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) && draft.anchor().is_some() {
            if let Some((tab, _)) =
                draft.tab_areas.get().into_iter().find(|(_, rect)| rect.contains(pos))
            {
                tracing::debug!(target: "codemark::comments", ?tab, "draft tab clicked");
                draft.tab = tab;
            }
            return;
        }
        let over_query = draft.query_area.get().contains(pos);
        if draft.tab != DraftTab::Query || !over_query {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => draft.scroll_query(1),
            MouseEventKind::ScrollUp => draft.scroll_query(-1),
            _ => return,
        }
        tracing::debug!(target: "codemark::comments", scroll = draft.query_scroll, "draft query wheel scroll");
    }

    /// Close the draft modal. A new comment ends the visual selection it was
    /// opened on; a reply or edit never used it, so the selection stays.
    fn close_comment_draft(&mut self) {
        let Some(draft) = self.comment_draft.take() else { return };
        if draft.anchor().is_some()
            && let Some(preview) = self.right_pane.steps.get_step_preview_mut()
        {
            preview.exit_visual();
        }
    }

    /// Save the draft. The modal closes only once the comment is written:
    /// an empty body or a failed write (say, a locked database) keeps it open
    /// with the text intact so nothing typed is lost.
    fn save_comment_draft(&mut self) {
        let Some(draft) = self.comment_draft.as_ref() else { return };
        let body = draft.body.text().trim().to_string();
        if body.is_empty() {
            return;
        }
        let db = self.workspace.db_for(draft.repo_root.as_deref());
        // An `@name` must find a Claude Code session started since the last
        // 5 s refresh: mirror the repo's sessions before routing. Only file
        // reads (and a cached git call); no socket I/O on this thread.
        if !matches!(draft.kind, DraftKind::Edit { .. })
            && !codemark_core::engine::agent::mentions(&body).is_empty()
        {
            let root = codemark_core::storage::Workspace::project_root(db);
            let found = codemark_agents::claude_inbox::sessions_for_repo(
                codemark_agents::claude_inbox::list_sessions(),
                &root,
            );
            if let Err(e) = codemark_agents::claude_inbox::sync(db, &found) {
                tracing::warn!(target: "codemark::agent", error = %e, "claude session sync failed");
            }
        }
        let new_comment = || BookmarkComment::new(&draft.bookmark_id, comment_author(), &body);
        // `(success, message)` once written; the modal then closes.
        let written = match &draft.kind {
            // A new thread that @mentions an agent becomes that agent's; a
            // reply goes to the thread's agent and any it mentions. Queued in
            // the same transaction (see `Database::insert_comment_routed`).
            DraftKind::Anchored(anchor) => {
                let comment = new_comment().with_anchor(anchor.clone());
                db.insert_comment_routed(&comment, &comment.id).map(|routed| {
                    tracing::debug!(target: "codemark::comments", id = %comment.id, agents = routed.sessions.len(), "comment saved from TUI");
                    (true, routed_message(&routed))
                })
            }
            DraftKind::Reply { root_id } => {
                let comment = BookmarkComment { parent_id: Some(root_id.clone()), ..new_comment() };
                db.insert_comment_routed(&comment, root_id).map(|routed| {
                    tracing::debug!(target: "codemark::comments", id = %comment.id, agents = routed.sessions.len(), "reply saved from TUI");
                    (true, routed_message(&routed))
                })
            }
            DraftKind::Edit { comment_id } => db.update_comment_body(comment_id, &body).map(|found| {
                tracing::debug!(target: "codemark::comments", id = %comment_id, found, "comment edited from TUI");
                if found {
                    (true, "Comment updated".to_string())
                } else {
                    (false, "The comment was deleted meanwhile".to_string())
                }
            }),
        };
        match written {
            Ok((success, message)) => {
                let path = db.path().to_path_buf();
                // Before the inbox worker commits: else the next poll blames
                // this comment on it and rebuilds every panel.
                self.absorb_own_writes();
                // What the save queued for a Claude Code session goes to its
                // inbox now, off the event loop. (The 5 s tick keeps the
                // repo's sessions mirrored, so `@codemark-47` reached one.)
                super::agent_picker::run_inbox_in_background(path);
                let repo_root = self.comment_draft.as_ref().and_then(|d| d.repo_root.clone());
                let db = self.workspace.db_for(repo_root.as_deref());
                self.right_pane.reload_step_comments(db);
                self.close_comment_draft();
                self.notify(success, message);
            }
            Err(e) => {
                tracing::warn!(target: "codemark::comments", error = %e, "failed to save comment");
                self.notify(false, format!("Failed to save comment (draft kept): {e}"));
            }
        }
    }

    /// Bracketed paste while the draft is open goes into its body.
    pub(super) fn paste_into_comment_draft(&mut self, text: &str) -> bool {
        let Some(draft) = self.comment_draft.as_mut() else { return false };
        draft.tab = DraftTab::Body;
        draft.body.insert_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
        true
    }

    /// Draw the draft modal centred over `area`.
    pub(super) fn render_comment_draft(&self, area: Rect, buf: &mut Buffer) {
        let Some(draft) = &self.comment_draft else { return };
        let palette = crate::theme::palette();
        let width = (area.width.saturating_mul(4) / 5).clamp(30.min(area.width), 76);
        let height = area.height.saturating_sub(2).clamp(6.min(area.height), 14);
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        crate::selection::clear_popup(popup, buf);
        let block = Block::bordered()
            .border_type(crate::browser::tabs::popup_border_type())
            .border_style(Style::default().fg(palette.accent))
            .title(Span::styled(draft.title(), Style::default().add_modifier(Modifier::BOLD)))
            .title_bottom(Line::from(Span::styled(
                if draft.mention_list().is_some() {
                    " ↑↓ choose · Tab/Enter insert · Esc close list "
                } else {
                    draft.footer()
                },
                Style::default().fg(palette.dim),
            )));
        let inner = block.inner(popup);
        block.render(popup, buf);

        let tab_bar = match draft.anchor() {
            None => Line::default(),
            Some(_) => {
                let tab = |label: &'static str, which: DraftTab| {
                    if draft.tab == which {
                        Span::styled(
                            label,
                            Style::default()
                                .fg(palette.accent)
                                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        )
                    } else {
                        Span::styled(label, Style::default().fg(palette.dim))
                    }
                };
                Line::from(vec![
                    tab("Body", DraftTab::Body),
                    Span::raw("  "),
                    tab("Query", DraftTab::Query),
                ])
            }
        };
        // The body is wrapped here, by display width, rather than by
        // `Paragraph::wrap`, so the cursor's row is known exactly and the
        // caret cell past a full line's end isn't dropped at the wrap.
        let width = inner.width as usize;
        // The tab bar ("Body  Query", blank without an anchor) gets one row
        // under the wrapped context. It's drawn unwrapped (clipped instead)
        // so its labels sit exactly where the click areas say they do.
        let tab_rows = inner.height.min(1);
        let context = draft.context().map(|c| {
            Paragraph::new(Line::from(Span::styled(c, Style::default().fg(palette.dim))))
                .wrap(Wrap { trim: false })
        });
        let context_rows = context
            .as_ref()
            .map_or(0, |p| p.line_count(inner.width))
            .min((inner.height - tab_rows) as usize) as u16;
        if let Some(context) = context {
            context.render(Rect { height: context_rows, ..inner }, buf);
        }
        let tab_bar_area = Rect { y: inner.y + context_rows, height: tab_rows, ..inner };
        tab_bar.render(tab_bar_area, buf);
        // Reset every render, so a too-small draft keeps no stale areas.
        let label = |x: u16, w: u16| {
            Rect { x: tab_bar_area.x + x, width: w, ..tab_bar_area }.intersection(tab_bar_area)
        };
        draft.tab_areas.set(match draft.anchor() {
            Some(_) => [(DraftTab::Body, label(0, 4)), (DraftTab::Query, label(6, 5))],
            None => Default::default(),
        });
        let header_rows = context_rows + tab_rows;
        let body_area =
            Rect { y: inner.y + header_rows, height: inner.height - header_rows, ..inner };

        if let (DraftTab::Query, Some(anchor)) = (draft.tab, draft.anchor()) {
            let mut lines = draft.highlighted_query(&anchor.query);
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                format!("content hash {}", anchor.content_hash),
                Style::default().fg(palette.dim),
            )));
            // Scroll by wrapped rows, so a long line's tail can be reached.
            let query = Paragraph::new(lines).wrap(Wrap { trim: false });
            let max = query.line_count(body_area.width).saturating_sub(body_area.height as usize);
            draft.query_scroll_max.set(max);
            draft.query_area.set(body_area);
            let scroll = draft.query_scroll.min(max) as u16;
            query.scroll((scroll, 0)).render(body_area, buf);
            return;
        }
        let text_style = Style::default().fg(palette.emphasis);
        let (cursor_line, cursor_col) = draft.body.cursor_line_col();
        let mut rows = Vec::new();
        let mut cursor_row = 0;
        for (i, text) in draft.body.text().split('\n').enumerate() {
            let cursor = (i == cursor_line).then_some(cursor_col);
            if let Some(row) = wrap_draft_line(text, cursor, width, text_style, &mut rows) {
                cursor_row = row;
            }
        }
        // Scroll just enough to keep the cursor's row in view.
        let scroll = (cursor_row + 1).saturating_sub(body_area.height as usize);
        Paragraph::new(rows).scroll((scroll as u16, 0)).render(body_area, buf);

        // No body rows (a tiny terminal): no caret to put the list by.
        if body_area.height > 0
            && let Some((_, shown, sel)) = draft.mention_list()
        {
            let caret =
                Position { x: (cursor_col % width.max(1)) as u16, y: (cursor_row - scroll) as u16 };
            render_mention_list(body_area, caret, &shown, sel, buf);
        }
    }
}

/// Where the caret is inside the draft body, in cells from its top-left.
struct Position {
    x: u16,
    y: u16,
}

/// The `@` list: a small box under the caret (over it when there's no room
/// below), each name with its kind beside it, `sel` highlighted.
fn render_mention_list(
    area: Rect,
    caret: Position,
    shown: &[&MentionCandidate],
    sel: usize,
    buf: &mut Buffer,
) {
    let palette = crate::theme::palette();
    let name_w = shown.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
    let detail_w = shown.iter().map(|c| c.detail.chars().count()).max().unwrap_or(0);
    let width = ((name_w + detail_w + 6) as u16).min(area.width);
    let height = (shown.len() as u16 + 2).min(area.height);
    if width < 8 || height < 3 {
        return;
    }
    let below = area.y + caret.y + 1;
    let y = if below + height <= area.y + area.height {
        below
    } else {
        (area.y + caret.y).saturating_sub(height).max(area.y)
    };
    let x = (area.x + caret.x).min(area.x + area.width - width);
    let popup = Rect { x, y, width, height };
    crate::selection::clear_popup(popup, buf);
    let block = Block::bordered()
        .border_type(crate::browser::tabs::popup_border_type())
        .border_style(Style::default().fg(palette.dim));
    let inner = block.inner(popup);
    block.render(popup, buf);
    // A short terminal shows fewer rows than names: scroll so the selected
    // one stays in view (Enter inserts what the highlight is on).
    let rows = usize::from(inner.height).max(1);
    let first = sel.saturating_sub(rows - 1);
    let lines: Vec<Line> = shown
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, c)| {
            let mut name = Style::default().fg(palette.emphasis);
            let mut detail = Style::default().fg(palette.dim);
            if i == sel {
                name = name.add_modifier(Modifier::REVERSED | Modifier::BOLD);
                detail = detail.add_modifier(Modifier::REVERSED);
            }
            Line::from(vec![
                Span::styled(format!("@{:<name_w$}", c.name), name),
                Span::styled(format!("  {:<detail_w$}", c.detail), detail),
            ])
        })
        .collect();
    Paragraph::new(lines).render(inner, buf);
}

/// Append `text`'s rows, wrapped at `width` display columns, to `rows`. With
/// `cursor` (a grapheme column), the grapheme there is drawn reversed as the
/// caret (a reversed space past the end, which gets its own cell like any
/// other), and the caret's index in `rows` is returned. Wrapping goes by whole
/// grapheme clusters, so joined emoji and accented letters stay together.
fn wrap_draft_line(
    text: &str,
    cursor: Option<usize>,
    width: usize,
    style: Style,
    rows: &mut Vec<Line<'static>>,
) -> Option<usize> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    let mut graphemes: Vec<&str> = text.graphemes(true).collect();
    if cursor == Some(graphemes.len()) {
        graphemes.push(" ");
    }
    let caret = style.add_modifier(Modifier::REVERSED);
    let mut cursor_row = None;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut used = 0;
    let flush = |run: &mut String, spans: &mut Vec<Span<'static>>| {
        if !run.is_empty() {
            spans.push(Span::styled(std::mem::take(run), style));
        }
    };
    for (i, g) in graphemes.into_iter().enumerate() {
        let w = g.width();
        if used + w > width && used > 0 {
            flush(&mut run, &mut spans);
            rows.push(Line::from(std::mem::take(&mut spans)));
            used = 0;
        }
        if cursor == Some(i) {
            flush(&mut run, &mut spans);
            spans.push(Span::styled(g.to_string(), caret));
            cursor_row = Some(rows.len());
        } else {
            run.push_str(g);
        }
        used += w;
    }
    flush(&mut run, &mut spans);
    rows.push(Line::from(spans));
    cursor_row
}

/// The first line of `body`, cut to `max` chars with an ellipsis.
fn excerpt(body: &str, max: usize) -> String {
    // The text as the bubble shows it, so markdown syntax stays out.
    let (lines, _links) = crate::component::markdown_panel::parse_markdown(body);
    let text = |line: &ratatui::text::Line<'_>| -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    };
    let first = lines.first().map(text).unwrap_or_default();
    let mut out: String = first.chars().take(max).collect();
    if first.chars().count() > max || lines.len() > 1 {
        out.push('…');
    }
    out
}

/// Byte offset of `(line, col)` (0-indexed, `col` in chars) in `code`.
pub(super) fn point_offset(code: &str, line: usize, col: usize) -> Option<usize> {
    let mut offset = 0;
    for (i, text) in code.split_inclusive('\n').enumerate() {
        if i == line {
            let within = text.char_indices().nth(col).map(|(b, _)| b)?;
            return Some(offset + within);
        }
        offset += text.len();
    }
    None
}

/// Byte span of a visual selection from `start` to `end` (`(line, col)`,
/// both characters included).
pub(super) fn selection_span(
    code: &str,
    start: (usize, usize),
    end: (usize, usize),
) -> Option<(usize, usize)> {
    let from = point_offset(code, start.0, start.1)?;
    let last = point_offset(code, end.0, end.1)?;
    let width = code[last..].chars().next().map_or(0, char::len_utf8);
    Some((from, last + width))
}

/// Who a TUI comment is from: `CODEMARK_IDENTITY_NAME`, else git's
/// `user.name`, else `user` (the CLI's default author).
pub(super) fn comment_author() -> String {
    if let Ok(name) = std::env::var("CODEMARK_IDENTITY_NAME")
        && !name.trim().is_empty()
    {
        return name;
    }
    std::process::Command::new("git")
        .args(["config", "user.name"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_string())
}

/// The toast after saving a comment: which agents it went to, which are
/// offline, and which `@names` matched no running agent.
fn routed_message(routed: &codemark_core::storage::agent_repo::Routed) -> String {
    let names = |live: bool| -> Vec<&str> {
        routed.sessions.iter().filter(|s| s.is_live() == live).map(|s| s.display_name()).collect()
    };
    let (live, offline) = (names(true), names(false));
    let mut parts = Vec::new();
    if !live.is_empty() {
        parts.push(format!("Sent to {}", live.join(", ")));
    }
    if !offline.is_empty() {
        let lead = if live.is_empty() { "Saved; " } else { "" };
        let verb = if offline.len() == 1 { "is" } else { "are" };
        parts.push(format!("{lead}{} {verb} offline", offline.join(", ")));
    }
    if parts.is_empty() {
        parts.push("Comment added".into());
    }
    if !routed.unmatched.is_empty() {
        let names: Vec<String> = routed.unmatched.iter().map(|n| format!("@{n}")).collect();
        parts.push(format!("no running agent answers to {}", names.join(", ")));
    }
    for (name, names) in &routed.ambiguous {
        let names: Vec<String> = names.iter().map(|n| format!("@{n}")).collect();
        parts.push(format!("@{name} matches {}: mention one, or press a", names.join(", ")));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn routed_message_names_agents_offline_and_unknown() {
        use codemark_core::engine::agent::AgentSession;
        use codemark_core::storage::agent_repo::Routed;
        let live = AgentSession::new("claude-code", Some("claude".into()));
        let offline = AgentSession {
            heartbeat_at: "2026-01-01T00:00:00.000Z".into(),
            ..AgentSession::new("codex", None)
        };
        let routed = |sessions: Vec<AgentSession>, unmatched: &[&str]| Routed {
            sessions,
            deliveries: Vec::new(),
            unmatched: unmatched.iter().map(|s| s.to_string()).collect(),
            ambiguous: Vec::new(),
        };
        assert_eq!(routed_message(&routed(vec![], &[])), "Comment added");
        assert_eq!(routed_message(&routed(vec![live.clone()], &[])), "Sent to claude");
        assert_eq!(routed_message(&routed(vec![offline.clone()], &[])), "Saved; codex is offline");
        assert_eq!(
            routed_message(&routed(vec![live, offline], &["gemini"])),
            "Sent to claude; codex is offline; no running agent answers to @gemini"
        );
        let mut both = routed(vec![], &[]);
        both.ambiguous = vec![("claude".into(), vec!["a".into(), "b".into()])];
        assert_eq!(
            routed_message(&both),
            "Comment added; @claude matches @a, @b: mention one, or press a"
        );
    }

    use super::*;

    #[test]
    fn selection_span_includes_both_ends() {
        let code = "let a = 1;\nlet é = f(x);\n";
        assert_eq!(selection_span(code, (0, 4), (0, 4)), Some((4, 5)), "one char");
        let (s, e) = selection_span(code, (1, 4), (1, 4)).unwrap();
        assert_eq!(&code[s..e], "é", "a multi-byte char is whole");
        let (s, e) = selection_span(code, (0, 8), (1, 11)).unwrap();
        assert_eq!(&code[s..e], "1;\nlet é = f(x)");
        assert_eq!(selection_span(code, (5, 0), (5, 1)), None, "past the end");
    }

    #[test]
    fn point_offset_maps_line_and_char_column() {
        let code = "ab\ncdé f\n";
        assert_eq!(point_offset(code, 0, 1), Some(1));
        assert_eq!(point_offset(code, 1, 0), Some(3));
        assert_eq!(point_offset(code, 1, 3), Some(3 + "cdé".len()));
        assert_eq!(point_offset(code, 5, 0), None);
    }

    fn layout_with_draft() -> (BrowserLayout, tempfile::TempDir) {
        use crate::event::{EventHandler, EventHandlerConfig};
        let dir = tempfile::tempdir().expect("tempdir");
        let db = codemark_core::storage::db::Database::open(&dir.path().join("test.db")).unwrap();
        let handler = EventHandler::new(EventHandlerConfig::default()).unwrap();
        let mut layout = BrowserLayout::new(db, handler);
        layout.comment_draft = Some(CommentDraft::new(
            "missing-bookmark".into(),
            None,
            DraftKind::Reply { root_id: "missing-root".into() },
            TextArea::new("typed "),
        ));
        (layout, dir)
    }

    #[test]
    fn at_offers_agents_and_tab_or_enter_puts_one_in() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, _dir) = layout_with_draft();
        let cand = |name: &str, detail: &str| MentionCandidate {
            name: name.into(),
            detail: detail.into(),
        };
        layout.comment_draft.as_mut().unwrap().mentions = Some(vec![
            cand("agent-messaging", "claude-code · busy"),
            cand("tagging-improvements", "claude-code · idle"),
            cand("opencode", "opencode"),
        ]);
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let body = |l: &BrowserLayout| l.comment_draft.as_ref().unwrap().body.text().to_string();
        let shown = |l: &BrowserLayout| {
            l.comment_draft
                .as_ref()
                .unwrap()
                .mention_list()
                .map(|(_, s, sel)| (s.iter().map(|c| c.name.clone()).collect::<Vec<_>>(), sel))
        };

        layout.handle_event(&key(KeyCode::Char('@')));
        assert_eq!(shown(&layout).unwrap().0.len(), 3, "every agent on a bare @");
        layout.handle_event(&key(KeyCode::Char('a')));
        layout.handle_event(&key(KeyCode::Char('g')));
        assert_eq!(
            shown(&layout).unwrap(),
            (vec!["agent-messaging".into(), "tagging-improvements".into()], 0),
            "prefix match first, then a match inside the name"
        );
        layout.handle_event(&key(KeyCode::Down));
        layout.handle_event(&key(KeyCode::Tab));
        assert_eq!(body(&layout), "typed @tagging-improvements ");
        assert!(shown(&layout).is_none(), "the list closes once the name is in");

        // The list is drawn with the hint for its keys.
        layout.handle_event(&key(KeyCode::Char('@')));
        layout.handle_event(&key(KeyCode::Char('o')));
        let area = Rect::new(0, 0, 70, 14);
        let mut buf = Buffer::empty(area);
        layout.render_comment_draft(area, &mut buf);
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("@opencode") && text.contains("Tab/Enter insert"), "{text}");
        layout.handle_event(&key(KeyCode::Enter));
        assert_eq!(body(&layout), "typed @tagging-improvements @opencode ");

        // Esc closes the list but keeps the draft; Enter is a newline again.
        layout.handle_event(&key(KeyCode::Char('@')));
        layout.handle_event(&key(KeyCode::Esc));
        assert!(layout.comment_draft.is_some() && shown(&layout).is_none());
        layout.handle_event(&key(KeyCode::Enter));
        assert!(body(&layout).ends_with("@\n"));
    }

    #[test]
    fn pasted_text_goes_into_the_draft() {
        let (mut layout, _dir) = layout_with_draft();
        layout.handle_event(&crate::event::Event::Paste("pasted\r\nlines".into()));
        assert_eq!(layout.comment_draft.as_ref().unwrap().body.text(), "typed pasted\nlines");
    }

    #[test]
    fn arrows_move_the_cursor_and_typing_inserts_there() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, _dir) = layout_with_draft();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        // "typed " → cursor after "typ"
        for _ in 0..3 {
            layout.handle_event(&key(KeyCode::Left));
        }
        layout.handle_event(&key(KeyCode::Char('X')));
        assert_eq!(layout.comment_draft.as_ref().unwrap().body.text(), "typXed ");

        // The caret is drawn on the char after the cursor, mid-line.
        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        layout.render_comment_draft(area, &mut buf);
        let cell = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .find(|&(x, y)| buf[(x, y)].modifier.contains(Modifier::REVERSED))
            .expect("a caret cell");
        assert_eq!(buf[cell].symbol(), "e");
    }

    fn caret_rows(text: &str, cursor: usize, width: usize) -> (Vec<String>, Option<usize>) {
        let mut rows = Vec::new();
        let row = wrap_draft_line(text, Some(cursor), width, Style::default(), &mut rows);
        (rows.iter().map(|l| l.to_string()).collect(), row)
    }

    #[test]
    fn wrapping_tracks_the_caret_row() {
        assert_eq!(caret_rows("abcdef", 4, 3), (vec!["abc".into(), "def".into()], Some(1)));
        // A full line with the cursor at its end puts the caret on a new row.
        assert_eq!(caret_rows("abc", 3, 3), (vec!["abc".into(), " ".into()], Some(1)));
        assert_eq!(caret_rows("", 0, 3), (vec![" ".into()], Some(0)));
        // Wide chars take two cells: 3 per 6-wide row.
        let (rows, row) = caret_rows(&"界".repeat(7), 6, 6);
        assert_eq!(rows.len(), 3);
        assert_eq!(row, Some(2));
        // A joined emoji (two cells) stays whole on the next row.
        let (rows, _) = caret_rows("abcd👩‍💻", 0, 5);
        assert_eq!(rows, vec!["abcd".to_string(), "👩‍💻".to_string()]);
        // The caret on an accented letter covers the whole cluster.
        let mut rows = Vec::new();
        wrap_draft_line("e\u{301}x", Some(0), 10, Style::default(), &mut rows);
        let caret =
            rows[0].spans.iter().find(|s| s.style.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(caret.map(|s| s.content.as_ref()), Some("e\u{301}"));
    }

    #[test]
    fn a_long_draft_scrolls_to_keep_the_caret_visible() {
        let (mut layout, _dir) = layout_with_draft();
        layout.comment_draft.as_mut().unwrap().body = TextArea::new("界".repeat(200));
        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        layout.render_comment_draft(area, &mut buf);
        let caret = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .find(|&(x, y)| buf[(x, y)].modifier.contains(Modifier::REVERSED));
        assert!(caret.is_some(), "the caret is on screen");
    }

    fn rendered_text(layout: &BrowserLayout) -> String {
        let area = Rect::new(0, 0, 70, 14);
        let mut buf = Buffer::empty(area);
        layout.render_comment_draft(area, &mut buf);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn tab_shows_an_anchored_drafts_query_read_only() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, _dir) = layout_with_draft();
        layout.comment_draft.as_mut().unwrap().kind = DraftKind::Anchored(CommentAnchor {
            query: "(call_expression\n  function: (identifier) @target)".into(),
            content_hash: "abc123".into(),
            anchor_hint: "L3: ping();".into(),
        });
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(rendered_text(&layout).contains("Tab query"));
        assert!(!rendered_text(&layout).contains("(call_expression"));
        assert!(!rendered_text(&layout).contains("ping();"), "no header echoing the target code");

        layout.handle_event(&key(KeyCode::Tab));
        let shown = rendered_text(&layout);
        assert!(shown.contains("(call_expression"), "{shown}");
        assert!(shown.contains("function: (identifier) @target)"), "{shown}");
        assert!(shown.contains("content hash abc123"), "{shown}");

        // The query tab is read-only: typing doesn't reach the body.
        layout.handle_event(&key(KeyCode::Char('x')));
        layout.handle_event(&key(KeyCode::Backspace));
        assert_eq!(layout.comment_draft.as_ref().unwrap().body.text(), "typed ");

        layout.handle_event(&key(KeyCode::Down));
        assert!(
            rendered_text(&layout).contains("(call_expression"),
            "a query that fits doesn't scroll"
        );

        layout.handle_event(&key(KeyCode::Tab));
        layout.handle_event(&key(KeyCode::Char('x')));
        assert_eq!(layout.comment_draft.as_ref().unwrap().body.text(), "typed x");
    }

    #[test]
    fn query_tab_is_syntax_highlighted() {
        let (mut layout, _dir) = layout_with_draft();
        let draft = layout.comment_draft.as_mut().unwrap();
        draft.kind = DraftKind::Anchored(CommentAnchor {
            query: "(call_expression\n  function: (identifier) @target)".into(),
            content_hash: "abc123".into(),
            anchor_hint: "L3: ping();".into(),
        });
        draft.tab = DraftTab::Query;
        let area = Rect::new(0, 0, 70, 14);
        let mut buf = Buffer::empty(area);
        layout.render_comment_draft(area, &mut buf);
        // The foreground of the first cell of `text` on screen.
        let fg_of = |text: &str| {
            (0..area.height)
                .find_map(|y| {
                    let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                    let col = row.find(text)?;
                    // Byte offset to column: the modal border is multi-byte.
                    let x = row[..col].chars().count() as u16;
                    Some(buf[(x, y)].fg)
                })
                .unwrap_or_else(|| panic!("{text:?} not rendered"))
        };
        let (node, field, capture) =
            (fg_of("call_expression"), fg_of("function"), fg_of("@target"));
        assert_ne!(node, capture);
        assert_ne!(field, capture);
        assert_ne!(node, field);
    }

    #[test]
    fn query_tab_scrolls_through_a_long_wrapped_line() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, _dir) = layout_with_draft();
        let long = format!("(call {} TAIL) @target", "x ".repeat(400));
        layout.comment_draft.as_mut().unwrap().kind = DraftKind::Anchored(CommentAnchor {
            query: long,
            content_hash: "abc123".into(),
            anchor_hint: "L3: ping();".into(),
        });
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        layout.handle_event(&key(KeyCode::Tab));
        assert!(!rendered_text(&layout).contains("TAIL"), "one line taller than the pane");
        for _ in 0..40 {
            layout.handle_event(&key(KeyCode::Down));
            rendered_text(&layout);
        }
        let shown = rendered_text(&layout);
        assert!(shown.contains("TAIL"), "{shown}");
        assert!(shown.contains("content hash abc123"), "{shown}");
        // Down stops at the end, so one Up moves at once.
        layout.handle_event(&key(KeyCode::Up));
        let max = layout.comment_draft.as_ref().unwrap().query_scroll_max.get();
        assert_eq!(layout.comment_draft.as_ref().unwrap().query_scroll, max - 1);
    }

    #[test]
    fn clicking_a_tab_label_switches_tabs() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut layout, _dir) = layout_with_draft();
        layout.comment_draft.as_mut().unwrap().kind = DraftKind::Anchored(CommentAnchor {
            query: "(call) @target".into(),
            content_hash: "abc123".into(),
            anchor_hint: "L3: ping();".into(),
        });
        rendered_text(&layout);
        let click = |rect: Rect| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 1,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            })
        };
        let [(_, body), (_, query)] = layout.comment_draft.as_ref().unwrap().tab_areas.get();
        layout.handle_event(&click(query));
        assert_eq!(layout.comment_draft.as_ref().unwrap().tab, DraftTab::Query);
        assert!(rendered_text(&layout).contains("content hash abc123"));
        layout.handle_event(&click(body));
        assert_eq!(layout.comment_draft.as_ref().unwrap().tab, DraftTab::Body);
    }

    #[test]
    fn tab_click_areas_match_the_drawn_labels_when_narrow_or_hidden() {
        let (mut layout, _dir) = layout_with_draft();
        layout.comment_draft.as_mut().unwrap().kind = DraftKind::Anchored(CommentAnchor {
            query: "(call) @target".into(),
            content_hash: "abc123".into(),
            anchor_hint: "L3: ping();".into(),
        });
        // Too narrow for "Body  Query" on one row: the bar is clipped, not
        // wrapped, and each area still starts on its label.
        let area = Rect::new(0, 0, 12, 14);
        let mut buf = Buffer::empty(area);
        layout.render_comment_draft(area, &mut buf);
        let [(_, body), (_, query)] = layout.comment_draft.as_ref().unwrap().tab_areas.get();
        assert_eq!(body.y, query.y);
        assert_eq!(buf[(body.x, body.y)].symbol(), "B");
        assert_eq!(buf[(query.x, query.y)].symbol(), "Q");

        // No inner rows: no label is drawn, so no stale area remains.
        let area = Rect::new(0, 0, 70, 2);
        layout.render_comment_draft(area, &mut Buffer::empty(area));
        let areas = layout.comment_draft.as_ref().unwrap().tab_areas.get();
        assert!(areas.iter().all(|(_, rect)| rect.is_empty()), "{areas:?}");
    }

    #[test]
    fn mouse_wheel_scrolls_the_query_tab() {
        use crate::event::Event;
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind,
        };
        let (mut layout, _dir) = layout_with_draft();
        let long = format!("(call {} TAIL) @target", "x ".repeat(400));
        layout.comment_draft.as_mut().unwrap().kind = DraftKind::Anchored(CommentAnchor {
            query: long,
            content_hash: "abc123".into(),
            anchor_hint: "L3: ping();".into(),
        });
        let wheel = |kind| {
            Event::Mouse(MouseEvent { kind, column: 10, row: 10, modifiers: KeyModifiers::NONE })
        };
        // On the body tab the wheel does nothing.
        rendered_text(&layout);
        layout.handle_event(&wheel(MouseEventKind::ScrollDown));
        assert_eq!(layout.comment_draft.as_ref().unwrap().query_scroll, 0);
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        rendered_text(&layout);
        // Outside the box (the screen's corner) the wheel does nothing.
        layout.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(layout.comment_draft.as_ref().unwrap().query_scroll, 0);
        for _ in 0..40 {
            layout.handle_event(&wheel(MouseEventKind::ScrollDown));
        }
        let shown = rendered_text(&layout);
        assert!(shown.contains("TAIL"), "{shown}");
        let max = layout.comment_draft.as_ref().unwrap().query_scroll_max.get();
        assert_eq!(layout.comment_draft.as_ref().unwrap().query_scroll, max);
        layout.handle_event(&wheel(MouseEventKind::ScrollUp));
        assert_eq!(layout.comment_draft.as_ref().unwrap().query_scroll, max - 1);
    }

    #[test]
    fn replies_have_no_query_tab() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, _dir) = layout_with_draft();
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        assert_eq!(layout.comment_draft.as_ref().unwrap().tab, DraftTab::Body);
        assert!(!rendered_text(&layout).contains("Query"));
    }

    #[test]
    fn a_failed_save_keeps_the_draft_open_with_its_text() {
        // The bookmark doesn't exist, so the foreign key rejects the insert.
        let (mut layout, _dir) = layout_with_draft();
        layout.save_comment_draft();
        let draft = layout.comment_draft.as_ref().expect("draft survives a failed save");
        assert_eq!(draft.body.text(), "typed ");
        assert!(layout.pending_notification.as_ref().is_some_and(|n| !n.success));
    }

    /// A focused code preview with the cursor on thread `root` (by ana)
    /// holding a reply (by bo); the db also has an unrelated thread `other`.
    fn layout_with_thread() -> (BrowserLayout, tempfile::TempDir) {
        use crate::component::{InlineComment, InlineThread};
        use codemark_core::engine::bookmark::{Bookmark, BookmarkHealth};

        let (mut layout, dir) = layout_with_draft();
        layout.comment_draft = None;
        let bookmark = Bookmark {
            id: "bm".into(),
            query: "(function_item) @target".into(),
            language: "rust".into(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: "lib.rs".into(),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: Vec::new(),
        };
        let comment = |id: &str, author: &str, parent: Option<&str>| BookmarkComment {
            id: id.into(),
            parent_id: parent.map(str::to_string),
            ..BookmarkComment::new("bm", author, format!("{id} body"))
        };
        {
            let db = layout.workspace.db_for(None);
            db.insert_bookmark(&bookmark).unwrap();
            db.insert_comments(&[
                comment("root", "ana", None),
                comment("reply", "bo", Some("root")),
                comment("other", "ana", None),
            ])
            .unwrap();
        }
        layout.right_pane.steps_data = vec![crate::browser::StepData {
            file_path: "lib.rs".into(),
            line_number: 0,
            line_end: Some(3),
            bookmark,
            resolution: None,
            resolutions: Vec::new(),
            health: crate::component::HealthStatus::Healthy,
            resolved: true,
            byte_range: None,
            byte_range_source: None,
        }];
        let entry = |id: &str, author: &str| InlineComment {
            id: id.into(),
            author: author.into(),
            when: "today".into(),
            body: format!("{id} body"),
        };
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        preview.set_code("line0\nline1\nline2\nline3\n".into());
        preview.set_threads(vec![InlineThread {
            root_id: "root".into(),
            anchor_start: 1,
            anchor_end: 1,
            start_col: 0,
            end_col: 4,
            entries: vec![entry("root", "ana"), entry("reply", "bo")],
            agent: None,
        }]);
        layout.set_focus(super::super::FocusArea::Main);
        layout.right_pane.steps.get_step_preview_mut().unwrap().jump_to_line(1);
        (layout, dir)
    }

    fn body_of(layout: &BrowserLayout, id: &str) -> String {
        layout.workspace.db_for(None).get_comment(id).unwrap().unwrap().body
    }

    #[test]
    fn editing_opens_your_latest_comment_in_the_thread_and_saves_it() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, _dir) = layout_with_thread();

        assert!(layout.open_edit_draft_as("bo"));
        let draft = layout.comment_draft.as_ref().expect("a draft opens");
        assert!(matches!(&draft.kind, DraftKind::Edit { comment_id } if comment_id == "reply"));
        assert_eq!(draft.body.text(), "reply body", "prefilled, cursor at the end");

        for c in " v2".chars() {
            layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)));
        }
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)));
        assert!(layout.comment_draft.is_none(), "saving closes the draft");
        assert_eq!(body_of(&layout, "reply"), "reply body v2");
        assert_eq!(body_of(&layout, "root"), "root body", "other comments untouched");
        assert!(layout.pending_notification.as_ref().is_some_and(|n| n.success));
    }

    #[test]
    fn editing_without_a_comment_of_yours_in_the_thread_says_so() {
        let (mut layout, _dir) = layout_with_thread();
        assert!(layout.open_edit_draft_as("zed"), "the key is used");
        assert!(layout.comment_draft.is_none());
        assert!(layout.pending_notification.as_ref().is_some_and(|n| !n.success));
    }

    #[test]
    fn editing_a_comment_deleted_meanwhile_closes_with_a_notice() {
        let (mut layout, _dir) = layout_with_thread();
        assert!(layout.open_edit_draft_as("ana"));
        layout.workspace.db_for(None).delete_comment_thread("root").unwrap();
        layout.save_comment_draft();
        assert!(layout.comment_draft.is_none());
        assert!(layout.pending_notification.as_ref().is_some_and(|n| !n.success));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commenting_outside_the_bookmark_offers_a_bookmark_in_the_collection() {
        use crate::event::Event;
        use codemark_core::engine::bookmark::{Collection, Visibility};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        const CODE: &str = "fn one() {\n    let a = 1;\n}\n\nfn two() {\n    let b = 2;\n}\n";
        let (mut layout, dir) = layout_with_thread();
        std::fs::write(dir.path().join("lib.rs"), CODE).unwrap();
        {
            let db = layout.workspace.db_for(None);
            let collection = Collection {
                id: "col".into(),
                name: "tour".into(),
                description: None,
                visibility: Visibility::Private,
                created_at: "2026-01-01T00:00:00Z".into(),
                created_by: None,
                created_branch: None,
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
            db.insert_collection(&collection).unwrap();
            // Positions with a gap: "gone" was removed, so "bm" (step 0) is
            // stored at 1 and "after" at 2.
            let mut other = db.get_bookmark("bm").unwrap().unwrap();
            for id in ["gone", "after"] {
                other.id = id.into();
                other.query = format!("(function_item) @target ; {id}");
                db.insert_bookmark(&other).unwrap();
            }
            let ids = ["gone", "bm", "after"].map(String::from);
            db.add_to_collection("col", &ids).unwrap();
            db.remove_from_collection("col", &ids[..1]).unwrap();
        }
        layout.right_pane.active_tour_name = Some("tour".into());
        layout.right_pane.overview_active = false;
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        preview.set_threads(Vec::new());
        preview.set_code(CODE.into());
        // `let b = 2;`, inside `fn two`; the bookmark is `fn one` (lines 0-2).
        preview.jump_to_line(5);
        layout.right_pane.steps_data[0].line_end = Some(2);

        assert!(layout.open_comment_draft());
        assert!(layout.comment_draft.is_none(), "no draft on code outside the bookmark");
        let dialog = layout.dialog.as_ref().expect("offers to bookmark the code");
        assert!(!dialog.message.contains("fn "), "no code in the popup: {}", dialog.message);
        assert!(dialog.message.contains("\"tour\""), "{}", dialog.message);

        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        layout.handle_event(&key(KeyCode::Enter));
        assert!(layout.dialog.is_none());

        let db = layout.workspace.db_for(None);
        let steps = db.list_bookmarks_in_collection("col").unwrap();
        assert_eq!(steps.len(), 3, "the new bookmark joins the collection");
        assert_eq!(steps[0].id, "bm");
        assert_eq!(steps[2].id, "after", "inserted right after the current step");
        let new = &steps[1];
        assert_eq!(new.file_path, "lib.rs");
        let draft = layout.comment_draft.as_ref().expect("the draft opens on the new bookmark");
        assert_eq!(draft.bookmark_id, new.id);
        assert!(draft.anchor().is_some());
    }

    #[test]
    fn d_on_a_thread_deletes_it_with_its_replies_after_confirming() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut layout, _dir) = layout_with_thread();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        layout.handle_event(&key(KeyCode::Char('d')));
        let dialog = layout.dialog.as_ref().expect("d on a thread asks first");
        assert!(dialog.message.contains("root body"), "{}", dialog.message);
        assert!(dialog.message.contains("1 reply"), "{}", dialog.message);

        layout.handle_event(&key(KeyCode::Tab));
        layout.handle_event(&key(KeyCode::Enter));
        assert!(layout.dialog.is_none());
        let left: Vec<String> = layout
            .workspace
            .db_for(None)
            .list_comments_for_bookmark("bm")
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(left, vec!["other".to_string()]);
        assert!(layout.pending_notification.as_ref().is_some_and(|n| n.success));
    }

    #[test]
    fn excerpt_keeps_the_first_line_and_marks_cuts() {
        assert_eq!(excerpt("short", 10), "short");
        assert_eq!(excerpt("first\nsecond", 10), "first…");
        assert_eq!(excerpt("abcdefghij", 4), "abcd…");
    }
}
