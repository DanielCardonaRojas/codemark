//! An individual item displayed within a [`Panel`](super::Panel), plus its
//! builder API and line-rendering logic.

use ratatui::{
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
};

use codemark_core::sort::Sortable;

use super::health::HealthStatus;
use super::path::shorten_path;

/// An item in a panel.
#[derive(Debug, Clone)]
pub struct PanelItem {
    /// The primary text to display
    text: String,
    /// Optional emphasized text rendered bold (shown after primary text)
    emphasis_text: Option<String>,
    /// Optional secondary text (shown in a different color)
    secondary_text: Option<String>,
    /// Optional metadata associated with this item
    metadata: Option<String>,
    /// Optional icon (NERD font symbol)
    icon: Option<String>,
    /// Render the icon in the normal foreground color instead of the accent color.
    plain_icon: bool,
    /// Health status indicator
    health: Option<HealthStatus>,
    /// Primary text color
    text_color: Option<Color>,
    /// Whether the item has a trailing checkmark (e.g., published tour)
    checkmark: bool,
    /// Sync direction indicator for tours (push/pull)
    sync_direction: Option<SyncDirection>,
    /// Whether this item is currently active (e.g., active workspace)
    active: bool,
    /// Whether the item is published to a server (shows cloud upload icon)
    published: bool,
    /// Whether the item lives in a linked git worktree (a collection whose
    /// branch is checked out outside the main checkout). Draws
    /// [`LINKED_WORKTREE_ICON`] right after the primary text.
    linked_worktree: bool,
    /// A bookmark in no collection: renders a dimmed [`ORPHAN_TAG`]. Most
    /// bookmarks belong to a collection, so only the exception is marked.
    orphan: bool,
    /// Optional spinner text shown at the very end of the item
    spinner_text: Option<String>,
    /// When true, the primary `text` is treated as a file path that is
    /// compressed at render time to fit the available width of the pane.
    compress_path: bool,
    /// Char indices into `text` a search matched (sorted), drawn highlighted
    /// like a fuzzy finder's matches. Empty for no highlight.
    match_indices: Vec<u32>,
    /// Optional creation timestamp (ISO-8601), used as the key for date-based
    /// [`SortMethod`](codemark_core::sort::SortMethod) ordering. ISO strings
    /// sort chronologically as plain text.
    created_at: Option<String>,
    /// Optional hidden user data (e.g., database ID)
    pub user_data: Option<String>,
    /// Optional repository display name this item belongs to (multi-repo view).
    repo_name: Option<String>,
    /// Optional repository root path key this item belongs to (multi-repo view).
    repo_root: Option<String>,
}

/// Marks a collection read from a linked worktree, after its name. The same
/// glyph lazygit uses for branches checked out in another worktree
/// (Nerd Font `nf-md-link_variant`).
pub const LINKED_WORKTREE_ICON: &str = "\u{f0339}";

/// Tag shown on a bookmark row that belongs to no collection.
pub const ORPHAN_TAG: &str = "orphan";

/// Sync direction indicator for tours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    /// Tour can be pushed up (local changes need to be published)
    Push,
    /// Tour can be pulled down (remote updates available)
    Pull,
    /// Tour is in sync
    Synced,
}

impl PanelItem {
    /// Create a new panel item.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            emphasis_text: None,
            secondary_text: None,
            metadata: None,
            icon: None,
            plain_icon: false,
            health: Some(HealthStatus::Unknown),
            text_color: None,
            checkmark: false,
            sync_direction: None,
            active: false,
            published: false,
            linked_worktree: false,
            orphan: false,
            spinner_text: None,
            compress_path: false,
            match_indices: Vec::new(),
            created_at: None,
            user_data: None,
            repo_name: None,
            repo_root: None,
        }
    }

    /// Set the creation timestamp used for date-based sorting (see
    /// [`SortMethod`](codemark_core::sort::SortMethod)).
    pub fn created_at(mut self, created_at: impl Into<String>) -> Self {
        self.created_at = Some(created_at.into());
        self
    }

    /// Set the icon.
    pub fn icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    /// Render the icon in the normal foreground color instead of the accent color.
    pub fn plain_icon(mut self) -> Self {
        self.plain_icon = true;
        self
    }

    /// Set the emphasized text (rendered bold, after primary text).
    pub fn emphasis(mut self, text: impl Into<String>) -> Self {
        self.emphasis_text = Some(text.into());
        self
    }

    /// Set hidden user data.
    pub fn user_data(mut self, data: impl Into<String>) -> Self {
        self.user_data = Some(data.into());
        self
    }

    /// Set whether this item is active.
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    /// Set whether the item is published.
    pub fn published(mut self, published: bool) -> Self {
        self.published = published;
        self
    }

    /// Mark the item as living in a linked git worktree (see
    /// [`LINKED_WORKTREE_ICON`]).
    pub fn linked_worktree(mut self, linked: bool) -> Self {
        self.linked_worktree = linked;
        self
    }

    /// Mark this (bookmark) item as belonging to no collection (see
    /// [`ORPHAN_TAG`]).
    pub fn orphan(mut self, orphan: bool) -> Self {
        self.orphan = orphan;
        self
    }

    /// Whether the item is tagged as an orphan (see [`ORPHAN_TAG`]).
    pub fn is_orphan(&self) -> bool {
        self.orphan
    }

    /// Whether the item is marked as living in a linked git worktree.
    pub fn is_linked_worktree(&self) -> bool {
        self.linked_worktree
    }

    /// Get the item text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Get the secondary text value.
    pub fn get_secondary_text(&self) -> Option<&str> {
        self.secondary_text.as_deref()
    }

    /// Get the metadata value.
    pub fn get_metadata(&self) -> Option<&str> {
        self.metadata.as_deref()
    }

    /// Get the emphasized text value.
    pub fn get_emphasis(&self) -> Option<&str> {
        self.emphasis_text.as_deref()
    }

    /// Tag this item with the repository it belongs to (display name + root path key).
    pub fn repo(mut self, name: impl Into<String>, root: impl Into<String>) -> Self {
        self.repo_name = Some(name.into());
        self.repo_root = Some(root.into());
        self
    }

    /// Get the repository display name this item belongs to, if any.
    pub fn repo_name(&self) -> Option<&str> {
        self.repo_name.as_deref()
    }

    /// Get the repository root path key this item belongs to, if any.
    pub fn repo_root(&self) -> Option<&str> {
        self.repo_root.as_deref()
    }

    /// Whether this item is currently active (selected/activated).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Set the secondary text.
    pub fn secondary_text(mut self, text: impl Into<String>) -> Self {
        self.secondary_text = Some(text.into());
        self
    }

    /// Update the secondary text in place.
    pub fn set_secondary_text(&mut self, text: impl Into<String>) {
        self.secondary_text = Some(text.into());
    }

    /// Update the metadata in place.
    pub fn set_metadata(&mut self, metadata: impl Into<String>) {
        self.metadata = Some(metadata.into());
    }

    /// Get the creation timestamp used for date-based sorting, if any.
    pub fn created_at_str(&self) -> Option<&str> {
        self.created_at.as_deref()
    }

    /// Set the active flag in place.
    pub(super) fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    /// Update the spinner text in place. `None` clears it.
    pub(super) fn set_spinner_text(&mut self, text: Option<String>) {
        self.spinner_text = text;
    }

    /// Update the health status in place. `None` hides the indicator.
    pub(super) fn set_health(&mut self, health: Option<HealthStatus>) {
        self.health = health;
    }

    /// Whether this item matches the (already lowercased) filter `query`,
    /// testing the primary text and the emphasis text.
    pub(super) fn matches_query(&self, query: &str) -> bool {
        self.text.to_lowercase().contains(query)
            || self.emphasis_text.as_ref().is_some_and(|e| e.to_lowercase().contains(query))
    }

    /// Set the metadata.
    pub fn metadata(mut self, metadata: impl Into<String>) -> Self {
        self.metadata = Some(metadata.into());
        self
    }

    /// Set the health status.
    pub fn health(mut self, health: HealthStatus) -> Self {
        self.health = Some(health);
        self
    }

    /// Set the health status to None (hide the indicator).
    pub fn no_health(mut self) -> Self {
        self.health = None;
        self
    }

    /// Set the primary text color.
    pub fn color(mut self, color: Color) -> Self {
        self.text_color = Some(color);
        self
    }

    /// Set whether to show a trailing checkmark (e.g., for published tours).
    pub fn checkmark(mut self, checkmark: bool) -> Self {
        self.checkmark = checkmark;
        self
    }

    /// Set the sync direction indicator for tours.
    pub fn sync_direction(mut self, direction: Option<SyncDirection>) -> Self {
        self.sync_direction = direction;
        self
    }

    /// Mark the primary text as a file path that should be compressed at render
    /// time to fit the available width of the pane. The full, untruncated path
    /// is kept in `text` so the displayed length can grow or shrink as the pane
    /// is resized (e.g. when cycling through left-pane layouts).
    pub fn compressible_path(mut self) -> Self {
        self.compress_path = true;
        self
    }

    /// Highlight the characters of the primary text at `indices` (char
    /// indices, sorted), e.g. the ones a fuzzy query matched.
    pub fn match_indices(mut self, indices: Vec<u32>) -> Self {
        self.match_indices = indices;
        self
    }

    /// Total display width consumed by the spans rendered *after* the primary
    /// text. Used to compute how much horizontal space a compressible path may
    /// occupy. Each optional segment is preceded by a single space separator,
    /// mirroring the layout in [`Self::to_line`].
    fn trailing_width(&self) -> usize {
        use unicode_width::UnicodeWidthStr;

        let mut width = 0;

        if self.linked_worktree {
            width += 1 + LINKED_WORKTREE_ICON.width();
        }
        if let Some(emphasis) = &self.emphasis_text {
            width += 1 + emphasis.width();
        }
        if let Some(secondary) = &self.secondary_text {
            width += 1 + secondary.width();
        }
        if let Some(metadata) = self.metadata.as_deref().filter(|m| !m.is_empty()) {
            width += 1 + metadata.width();
        }
        if self.orphan {
            width += 1 + ORPHAN_TAG.width();
        }
        if matches!(self.sync_direction, Some(SyncDirection::Push) | Some(SyncDirection::Pull)) {
            width += 2; // separator + arrow
        }
        if self.checkmark || self.active {
            width += 2; // separator + check
        }
        if self.published {
            width += 2; // separator + cloud icon
        }
        if let Some(spinner) = &self.spinner_text {
            width += 1 + spinner.width();
        }

        width
    }

    /// Render this item as a Line, compressing a path-style primary text to fit
    /// `available_width` (the inner content width of the pane) when applicable.
    pub(super) fn to_line(&self, selected: bool, focused: bool, available_width: u16) -> Line<'_> {
        use unicode_width::UnicodeWidthStr;

        let mut spans = Vec::new();

        // Add padding prefix for alignment
        spans.push(Span::raw("  "));

        // Add health status indicator if present
        if let Some(health) = self.health {
            spans.push(Span::styled(health.symbol(), Style::default().fg(health.color())));
            spans.push(Span::raw(" "));
        }

        // Add icon if present
        if let Some(icon) = &self.icon
            && !icon.is_empty()
        {
            let icon_style = if self.plain_icon {
                Style::default()
            } else {
                Style::default().fg(crate::theme::palette().accent)
            };
            spans.push(Span::styled(icon, icon_style));
            spans.push(Span::raw(" "));
        }

        // Add primary text
        let primary_style = if self.health == Some(HealthStatus::NotCheckedOut) {
            // On a branch no worktree has checked out: dim and strike the row
            // through so it reads as "not here", not as broken.
            Style::default().fg(crate::theme::palette().dim).add_modifier(Modifier::CROSSED_OUT)
        } else if let Some(color) = self.text_color {
            Style::default().fg(color)
        } else {
            Style::default()
        };
        if self.compress_path {
            // Reserve the width consumed by the leading spans (padding, health,
            // icon) and the trailing spans (emphasis, secondary, metadata, …),
            // then give the path whatever width remains in the pane.
            let leading: usize = spans.iter().map(|s| s.content.width()).sum();
            let budget = (available_width as usize)
                .saturating_sub(leading)
                .saturating_sub(self.trailing_width());
            let short = shorten_path(&self.text, budget);
            // A shortened path is a `../` or `...` marker plus a suffix of
            // the full path: shift the match indices onto that suffix. Compare
            // the strings, not their lengths: `日本/file.rs` and its short
            // form `../file.rs` have the same char count.
            let (marker, offset) = if short == self.text {
                (0, 0)
            } else {
                (3, (self.text.chars().count() + 3).saturating_sub(short.chars().count()))
            };
            push_highlighted(&mut spans, short, marker, offset, &self.match_indices, primary_style);
        } else {
            push_highlighted(
                &mut spans,
                self.text.clone(),
                0,
                0,
                &self.match_indices,
                primary_style,
            );
        }

        // Trailing spans begin here. Any span added below must be mirrored in
        // `trailing_width()` so a compressible path reserves the right amount of
        // space; `test_compress_path_fits_with_all_trailing_segments` guards
        // against drift between the two.
        //
        // Linked-worktree marker right after the name, as lazygit does.
        if self.linked_worktree {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                LINKED_WORKTREE_ICON,
                Style::default().fg(crate::theme::palette().accent),
            ));
        }

        // Add emphasized text if present (bold)
        if let Some(emphasis) = &self.emphasis_text {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(emphasis, Style::default().add_modifier(Modifier::BOLD)));
        }

        // Add secondary text if present
        if let Some(secondary) = &self.secondary_text {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(secondary, Style::default().fg(crate::theme::palette().dim)));
        }

        // Add metadata if present
        // (An empty value, e.g. a bookmark with no author, adds no separator.)
        if let Some(metadata) = self.metadata.as_deref().filter(|m| !m.is_empty()) {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(metadata, Style::default().fg(crate::theme::palette().accent)));
        }

        // Dimmed tag on a bookmark that belongs to no collection.
        if self.orphan {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                ORPHAN_TAG,
                Style::default().fg(crate::theme::palette().dim).add_modifier(Modifier::ITALIC),
            ));
        }

        // Add sync direction arrow for tours (omit if synced)
        if let Some(direction) = &self.sync_direction {
            match direction {
                SyncDirection::Synced => {
                    // Don't show anything when synced
                }
                _ => {
                    spans.push(Span::raw(" "));
                    let (arrow, color) = match direction {
                        SyncDirection::Push => ("↑", crate::theme::palette().accent),
                        SyncDirection::Pull => ("↓", crate::theme::palette().warning),
                        SyncDirection::Synced => unreachable!(),
                    };
                    spans.push(Span::styled(arrow, Style::default().fg(color)));
                }
            }
        }
        // Add trailing checkmark if enabled or active
        if self.checkmark || self.active {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                "✓",
                Style::default().fg(crate::theme::palette().success).add_modifier(Modifier::BOLD),
            ));
        }

        // Add cloud upload icon if published to server (pushed)
        if self.published {
            spans.push(Span::raw(" "));
            spans.push(Span::styled("☁", Style::default().fg(crate::theme::palette().accent)));
        }

        // Add spinner at the very end
        if let Some(spinner) = &self.spinner_text {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(spinner, Style::default().fg(crate::theme::palette().warning)));
        }

        let mut line = Line::from(spans);
        if selected && focused {
            line = line.bold();
        }
        line
    }
}

/// Push `text` as spans, drawing the chars at `indices` (into the original
/// text) in the match style. The first `marker` chars of `text` are a
/// truncation marker standing in for the original's first `offset` chars, so
/// char `c` of `text` (past the marker) is original char `c - marker + offset`.
fn push_highlighted(
    spans: &mut Vec<Span<'_>>,
    text: String,
    marker: usize,
    offset: usize,
    indices: &[u32],
    style: Style,
) {
    if indices.is_empty() {
        spans.push(Span::styled(text, style));
        return;
    }
    let matched = style.fg(crate::theme::palette().warning).add_modifier(Modifier::BOLD);
    let is_match =
        |c: usize| c >= marker && indices.binary_search(&((c - marker + offset) as u32)).is_ok();
    // Split runs only between graphemes: a combining mark drawn in its own
    // span would leave its base letter's cell. A grapheme is highlighted
    // when any of its chars matched.
    use unicode_segmentation::UnicodeSegmentation;
    let mut run = String::new();
    let mut run_match = false;
    let mut c = 0;
    for grapheme in text.graphemes(true) {
        let len = grapheme.chars().count();
        let m = (c..c + len).any(is_match);
        c += len;
        if m != run_match && !run.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut run),
                if run_match { matched } else { style },
            ));
        }
        run_match = m;
        run.push_str(grapheme);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, if run_match { matched } else { style }));
    }
}

impl Sortable for PanelItem {
    /// Order by the emphasized text (a bookmark's symbol identifier) when
    /// present, otherwise the primary text (a collection's name).
    fn sort_name(&self) -> &str {
        self.emphasis_text.as_deref().unwrap_or(&self.text)
    }

    fn sort_timestamp(&self) -> Option<&str> {
        self.created_at.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_panel_item_creation() {
        let item = PanelItem::new("test").secondary_text("secondary").metadata("meta");
        assert_eq!(item.text, "test");
        assert_eq!(item.secondary_text, Some("secondary".to_string()));
        assert_eq!(item.metadata, Some("meta".to_string()));
    }

    #[test]
    fn panel_item_carries_repo() {
        let item = PanelItem::new("x").repo("codemark", "/home/u/codemark");
        assert_eq!(item.repo_name(), Some("codemark"));
        assert_eq!(item.repo_root(), Some("/home/u/codemark"));
    }

    #[test]
    fn panel_item_repo_defaults_none() {
        let item = PanelItem::new("x");
        assert_eq!(item.repo_name(), None);
        assert_eq!(item.repo_root(), None);
    }

    /// The (possibly shortened) path's matched chars, as rendered.
    fn matched_text(item: &PanelItem, width: u16) -> String {
        item.to_line(false, false, width)
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("|")
    }

    #[test]
    fn match_indices_highlight_the_matched_chars() {
        // "src/main.rs": m=4 a=5 i=6 n=7, r=9 s=10
        let item = PanelItem::new("src/main.rs")
            .no_health()
            .compressible_path()
            .match_indices(vec![4, 5, 6, 7, 9, 10]);
        assert_eq!(matched_text(&item, 80), "main|rs");
        assert!(item.to_line(false, false, 80).to_string().contains("src/main.rs"));
        assert_eq!(matched_text(&PanelItem::new("src/main.rs").no_health(), 80), "");
    }

    #[test]
    fn match_indices_follow_a_shortened_path() {
        // Shortened to "../deep/file.rs": the leading "a" match falls off and
        // the marker is never highlighted.
        let path = "a/very/long/deep/file.rs";
        let file = path.find("file").unwrap() as u32;
        let item = PanelItem::new(path).no_health().compressible_path().match_indices(vec![
            0,
            file,
            file + 1,
            file + 2,
            file + 3,
        ]);
        let line = item.to_line(false, false, 2 + 15).to_string();
        assert!(line.contains("../deep/file.rs"), "{line}");
        assert_eq!(matched_text(&item, 2 + 15), "file");
    }

    #[test]
    fn match_indices_skip_a_marker_as_long_as_the_hidden_prefix() {
        // `日本/file.rs` (12 columns, 10 chars) shortens to `../file.rs`
        // (10 chars too). A match on the hidden `日` must not light up the
        // marker.
        let item = PanelItem::new("日本/file.rs")
            .no_health()
            .compressible_path()
            .match_indices(vec![0, 3, 4, 5, 6]);
        let line = item.to_line(false, false, 2 + 10).to_string();
        assert!(line.contains("../file.rs"), "{line}");
        assert_eq!(matched_text(&item, 2 + 10), "file");
    }

    #[test]
    fn a_matched_grapheme_keeps_its_combining_mark() {
        // "cafe\u{301}.rs": the matcher hits `e` (char 3) but not the accent
        // (char 4); both must land in the same span, drawn in one cell.
        let item = PanelItem::new("cafe\u{301}.rs").no_health().match_indices(vec![0, 1, 2, 3]);
        assert_eq!(matched_text(&item, 80), "cafe\u{301}");

        let area = ratatui::layout::Rect::new(0, 0, 12, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(item.to_line(false, false, 12), area, &mut buf);
        assert_eq!(buf[(5, 0)].symbol(), "e\u{301}");
        assert_eq!(buf[(6, 0)].symbol(), ".");
    }

    #[test]
    fn test_compressible_path_grows_with_width() {
        // A compressible path item shows more of the path as the pane widens.
        let path = "crates/codemark-tui/src/component/panel.rs";
        let item = PanelItem::new(path).no_health().compressible_path();

        let narrow = item.to_line(false, false, 20).to_string();
        let wide = item.to_line(false, false, 80).to_string();

        // Narrow rendering is compressed; wide rendering shows the full path.
        assert!(narrow.trim().len() < path.len());
        assert!(wide.contains(path));
        assert!(wide.trim_end().len() >= narrow.trim_end().len());
    }

    #[test]
    fn test_compress_path_fits_with_all_trailing_segments() {
        // A fully-populated compressible item must never render wider than the
        // available width. If a trailing span is added to `to_line` without a
        // matching entry in `trailing_width`, the path budget is over-estimated
        // and this assertion fails — catching drift between the two sites.
        let mut item = PanelItem::new("crates/codemark-tui/src/component/panel.rs")
            .compressible_path()
            .icon("")
            .emphasis("identifier")
            .secondary_text("secondary")
            .metadata("alice")
            .health(HealthStatus::Healthy)
            .sync_direction(Some(SyncDirection::Push))
            .checkmark(true)
            .published(true)
            .linked_worktree(true)
            .orphan(true);
        item.spinner_text = Some("⠋".to_string());

        // Widths comfortably larger than the fixed trailing content, so the path
        // (not the trailing segments) is the limiting factor.
        for width in [60u16, 75, 90] {
            let line = item.to_line(false, false, width);
            assert!(
                line.width() <= width as usize,
                "rendered width {} exceeded available {}",
                line.width(),
                width
            );
        }
    }

    /// A collection in a linked worktree gets lazygit's worktree glyph right
    /// after its name, before the branch; others don't.
    #[test]
    fn a_linked_worktree_item_shows_the_icon_after_its_name() {
        let text = |item: &PanelItem| {
            item.to_line(false, false, 80)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let linked = PanelItem::new("tour").secondary_text("feature").linked_worktree(true);
        assert!(
            text(&linked).contains(&format!("tour {LINKED_WORKTREE_ICON} feature")),
            "{}",
            text(&linked)
        );
        let plain = PanelItem::new("tour").secondary_text("feature");
        assert!(!text(&plain).contains(LINKED_WORKTREE_ICON));
    }

    /// Only an orphan bookmark (in no collection) gets the tag; bookmarks in a
    /// collection render unchanged.
    #[test]
    fn orphan_bookmark_rows_get_a_tag() {
        let text = |item: &PanelItem| {
            item.to_line(false, false, 80)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let orphan = PanelItem::new("src/a.rs").metadata("alice").orphan(true);
        assert!(text(&orphan).ends_with(&format!("alice {ORPHAN_TAG}")), "{}", text(&orphan));

        let collected = PanelItem::new("src/a.rs").metadata("alice");
        assert!(!text(&collected).contains(ORPHAN_TAG), "{}", text(&collected));
    }
}
