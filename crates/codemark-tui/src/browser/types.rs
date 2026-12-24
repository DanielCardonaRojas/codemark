use crate::component::{CodePreview, Component, HealthStatus, MarkdownPanel, Panel};
use crate::event::Event;
use codemark_core::engine::bookmark::{Bookmark, Resolution};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

/// An external command to be executed by the TUI host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCommand {
    /// The program to execute
    pub program: String,
    /// Arguments for the program
    pub args: Vec<String>,
    /// Whether the TUI should wait for this command to complete (terminal editors)
    pub should_wait: bool,
    /// Working directory to run the program in (`None` = inherit the TUI's).
    pub cwd: Option<String>,
}

impl From<codemark_core::config::EditorCommand> for ExternalCommand {
    fn from(cmd: codemark_core::config::EditorCommand) -> Self {
        Self { program: cmd.program, args: cmd.args, should_wait: cmd.should_wait, cwd: cmd.cwd }
    }
}

/// Result of a heal operation that can be displayed as a notification.
#[derive(Debug, Clone)]
pub struct HealNotification {
    /// Message to display
    pub message: String,
    /// Whether the operation was successful
    pub success: bool,
}

/// A modal confirmation dialog displayed over the browser layout.
///
/// While a dialog is active it captures all key input. The user moves between
/// the Cancel and Confirm buttons (←/→/Tab) and activates the focused one with
/// Enter; Esc cancels outright. Confirming runs the pending [`DialogAction`].
#[derive(Debug, Clone)]
pub struct ConfirmDialog {
    /// Title rendered in the dialog border.
    pub title: String,
    /// Message body explaining the consequence of confirming.
    pub message: String,
    /// The action performed when the user confirms.
    pub action: DialogAction,
    /// Which button currently has focus.
    pub selected: DialogButton,
}

impl ConfirmDialog {
    /// Create a dialog with the Cancel button focused by default, a safe
    /// default for destructive actions.
    pub fn new(title: impl Into<String>, message: impl Into<String>, action: DialogAction) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            action,
            selected: DialogButton::Cancel,
        }
    }
}

/// The two buttons of a [`ConfirmDialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogButton {
    /// Runs the pending action.
    Confirm,
    /// Dismisses the dialog without side effects.
    Cancel,
}

impl DialogButton {
    /// Switch focus to the other button.
    pub fn toggle(self) -> Self {
        match self {
            Self::Confirm => Self::Cancel,
            Self::Cancel => Self::Confirm,
        }
    }
}

/// An action awaiting user confirmation in a [`ConfirmDialog`].
#[derive(Debug, Clone)]
pub enum DialogAction {
    /// Delete the bookmark with the given id.
    ///
    /// `repo_root` is the owning repo of the selected row (from its
    /// `PanelItem::repo_root()`), so the delete is routed to that repo's
    /// database. `None` resolves to the focused repo.
    DeleteBookmark { id: String, repo_root: Option<String> },
    /// Delete the collection with the given id.
    ///
    /// Collection names are not uniquely constrained, so deletion is keyed on
    /// the stable id rather than the display name. `repo_root` routes the delete
    /// to the owning repo's database (`None` → focused repo).
    DeleteCollection { id: String, repo_root: Option<String> },
    /// Delete a comment thread (the root comment and all its replies) on the
    /// bookmark with `bookmark_id`. `repo_root` routes the delete to the repo
    /// the preview's bookmark lives in (`None` → focused repo).
    DeleteCommentThread { root_id: String, bookmark_id: String, repo_root: Option<String> },
    /// Copy or move a collection onto another branch by applying a plan that
    /// was computed (and shown) before the dialog opened. `db_path` is the
    /// database the plan was computed against, so the write lands there even
    /// if the repo scope changed in between.
    ApplyTransfer {
        plan: Box<codemark_core::engine::transfer::TransferPlan>,
        mode: codemark_core::engine::transfer::TransferMode,
        db_path: std::path::PathBuf,
    },
    /// Delete a tag (and every use of it) from the repos that had it when the
    /// dialog opened. `usage` is the (collections, bookmarks) count the dialog
    /// showed; if it changed by the time the user confirms, they're asked
    /// again.
    DeleteTag { name: String, repo_roots: Vec<std::path::PathBuf>, usage: (usize, usize) },
    /// Bookmark code a comment couldn't anchor to (it was outside the
    /// shown bookmark's scope), then open the comment draft on the new
    /// bookmark. Offered by `c` in the code preview.
    BookmarkForComment(Box<super::comment_draft::OutOfScopeComment>),
}

impl DialogAction {
    /// A short name for logs. The full action can carry a transfer plan (with
    /// the collection's prompt and notes), which doesn't belong in a log file.
    pub fn label(&self) -> &'static str {
        match self {
            Self::DeleteBookmark { .. } => "delete_bookmark",
            Self::DeleteCollection { .. } => "delete_collection",
            Self::DeleteCommentThread { .. } => "delete_comment_thread",
            Self::ApplyTransfer { .. } => "apply_transfer",
            Self::DeleteTag { .. } => "delete_tag",
            Self::BookmarkForComment(_) => "bookmark_for_comment",
        }
    }
}

/// Target for healing operation.
#[derive(Debug, Clone)]
pub enum HealTarget {
    /// Heal a single bookmark by ID
    Bookmark(String),
    /// Heal all bookmarks in a collection by ID
    Collection(String),
}

/// A panel item that is currently showing an animated spinner.
#[derive(Debug, Clone)]
pub struct SpinningItem {
    /// The `user_data` value that identifies the item in its panel
    pub user_data_key: String,
    /// Index of the panel tab containing the item
    pub tab_index: usize,
    /// Tick count when this spinner was started (for minimum duration)
    pub start_tick: usize,
}

/// Areas that can be focused in the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusArea {
    /// Search bar is focused
    Search,
    /// Context panel (Repos/Owners/Auth) is focused
    ContextPanel,
    /// Filters panel (Tags/Branches) is focused
    FiltersPanel,
    /// Content panel (Bookmarks/Collections/Tours) is focused
    ContentPanel,
    /// Right main panel is focused
    Main,
    /// Bottom filter bar is focused
    Filter,
}

impl FocusArea {
    /// Check if this focus area can be resized with +/- keys.
    /// Left side panels and the main preview pane support resizing.
    pub fn is_resizable(self) -> bool {
        matches!(
            self,
            FocusArea::ContextPanel
                | FocusArea::FiltersPanel
                | FocusArea::ContentPanel
                | FocusArea::Main
        )
    }
}

/// How the browser arranges its two columns, from `[tui].layout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    /// Portrait on a narrow, tall-enough terminal; landscape otherwise.
    #[default]
    Auto,
    /// Always stack the lists column above the preview column.
    Portrait,
    /// Always put the lists column beside the preview column.
    Landscape,
}

impl LayoutMode {
    /// `auto` turns portrait below this width...
    const AUTO_PORTRAIT_MAX_WIDTH: u16 = 99;
    /// ...when there are at least this many rows to stack the columns in.
    /// Measured on the browser area, which excludes the status bar row, so
    /// this is a 24-row terminal.
    const AUTO_PORTRAIT_MIN_HEIGHT: u16 = 23;

    /// Parse the config value; unset or unknown values mean [`Self::Auto`].
    pub fn from_config(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("portrait") => Self::Portrait,
            Some("landscape") => Self::Landscape,
            _ => Self::Auto,
        }
    }

    /// Whether a `width` x `height` browser area is laid out in portrait.
    pub fn is_portrait(self, width: u16, height: u16) -> bool {
        match self {
            Self::Portrait => true,
            Self::Landscape => false,
            Self::Auto => {
                width <= Self::AUTO_PORTRAIT_MAX_WIDTH && height >= Self::AUTO_PORTRAIT_MIN_HEIGHT
            }
        }
    }
}

/// Size mode for the left pane, similar to lazy git's panel sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LeftPaneSize {
    /// Regular size (40% width)
    #[default]
    Regular,
    /// Half width (50%), only focused left panel shown (right pane still visible at 50%)
    Half,
    /// Full window width (100%)
    Full,
}

impl LeftPaneSize {
    /// Cycle to the next larger size.
    pub fn increase(self) -> Self {
        match self {
            Self::Regular => Self::Half,
            Self::Half => Self::Full,
            Self::Full => Self::Regular, // Cycle back to regular
        }
    }

    /// Cycle to the next smaller size.
    pub fn decrease(self) -> Self {
        match self {
            Self::Regular => Self::Half, // Wrap to middle size
            Self::Half => Self::Regular,
            Self::Full => Self::Half,
        }
    }

    /// Get the width percentage for the left pane.
    pub fn left_width_percent(self) -> u16 {
        match self {
            Self::Regular => 40,
            Self::Half => 50,
            Self::Full => 100,
        }
    }

    /// Get the width percentage for the right pane.
    pub fn right_width_percent(self) -> Option<u16> {
        match self {
            Self::Regular => Some(60),
            Self::Half => Some(50), // Right pane at 50% in half mode
            Self::Full => None,     // Right pane is hidden in full mode
        }
    }
}

/// Size mode for the right pane (preview), allowing expansion to full screen.
///
/// Cycles: Regular → Full → PreviewOnly → Regular. Both expanded states take the
/// full window width (left pane hidden) and always keep the pagination widget
/// visible; they differ only in whether the details pane is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPaneSize {
    /// Regular size (shares space with left pane based on left_pane_size)
    #[default]
    Regular,
    /// Full window width (100%) - left pane hidden, preview + pagination + details
    Full,
    /// Full window width (100%) - left pane hidden, preview + pagination only
    /// (details pane hidden)
    PreviewOnly,
    /// Full window width (100%) - left pane hidden, preview + pagination with
    /// the details pane beside it on the right, its Comments tab listing the
    /// comment threads level with their code instead of inline
    SideComments,
}

impl RightPaneSize {
    /// Cycle to the next layout
    /// (Regular → Full → SideComments → PreviewOnly → Regular): the details
    /// pane goes from below the preview, to beside it, to hidden.
    pub fn increase(self) -> Self {
        match self {
            Self::Regular => Self::Full,
            Self::Full => Self::SideComments,
            Self::SideComments => Self::PreviewOnly,
            Self::PreviewOnly => Self::Regular,
        }
    }

    /// Cycle to the previous layout
    /// (Regular → PreviewOnly → SideComments → Full → Regular).
    pub fn decrease(self) -> Self {
        match self {
            Self::Regular => Self::PreviewOnly,
            Self::PreviewOnly => Self::SideComments,
            Self::SideComments => Self::Full,
            Self::Full => Self::Regular,
        }
    }

    /// Step the layout cycle ([`Self::increase`] when `grow`, else
    /// [`Self::decrease`]), skipping [`Self::SideComments`] when `portrait`:
    /// a single column is too narrow to put the comments beside the code.
    pub fn cycle(self, grow: bool, portrait: bool) -> Self {
        let step = |size: Self| if grow { size.increase() } else { size.decrease() };
        let next = step(self);
        if portrait && next.details_beside() { step(next) } else { next }
    }

    /// The layout to draw: [`Self::SideComments`] falls back to [`Self::Full`]
    /// in the portrait layout, e.g. when the terminal narrows while it's on.
    pub fn effective(self, portrait: bool) -> Self {
        if portrait && self.details_beside() { Self::Full } else { self }
    }

    /// Check if the right pane should override the default layout.
    /// When true, the right pane takes full width regardless of left pane size.
    pub fn is_fullscreen(self) -> bool {
        matches!(self, Self::Full | Self::PreviewOnly | Self::SideComments)
    }

    /// Check if the details pane should be hidden (preview + pagination only).
    pub fn hides_details(self) -> bool {
        matches!(self, Self::PreviewOnly)
    }

    /// Check if the details pane sits beside the preview rather than below.
    pub fn details_beside(self) -> bool {
        matches!(self, Self::SideComments)
    }
}

/// Size mode for the details pane, allowing expansion like the preview pane.
///
/// Cycles: Regular → Half (full right-pane height) → Full (full screen).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetailsPaneSize {
    /// Regular size (shares vertical space with the steps panel)
    #[default]
    Regular,
    /// Full right-pane height (steps/pager hidden, left pane still visible)
    Half,
    /// Full screen (left pane hidden, steps/pager hidden)
    Full,
}

impl DetailsPaneSize {
    /// Cycle to the next larger size.
    pub fn increase(self) -> Self {
        match self {
            Self::Regular => Self::Half,
            Self::Half => Self::Full,
            Self::Full => Self::Regular,
        }
    }

    /// Cycle to the next smaller size.
    pub fn decrease(self) -> Self {
        match self {
            Self::Regular => Self::Half,
            Self::Half => Self::Regular,
            Self::Full => Self::Half,
        }
    }

    /// Check if the details pane should take the full screen.
    pub fn is_fullscreen(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Check if the details pane should take the full right-pane height.
    pub fn is_expanded(self) -> bool {
        matches!(self, Self::Half | Self::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_mode_parses_config_and_resolves_auto() {
        assert_eq!(LayoutMode::from_config(None), LayoutMode::Auto);
        assert_eq!(LayoutMode::from_config(Some(" Portrait ")), LayoutMode::Portrait);
        assert_eq!(LayoutMode::from_config(Some("landscape")), LayoutMode::Landscape);
        assert_eq!(LayoutMode::from_config(Some("sideways")), LayoutMode::Auto);

        assert!(LayoutMode::Auto.is_portrait(80, 40), "narrow and tall");
        assert!(LayoutMode::Auto.is_portrait(80, 23), "an 80x24 terminal minus the status bar");
        assert!(!LayoutMode::Auto.is_portrait(80, 22));
        assert!(!LayoutMode::Auto.is_portrait(80, 20), "narrow but too short to stack");
        assert!(!LayoutMode::Auto.is_portrait(160, 40), "wide");
        assert!(LayoutMode::Portrait.is_portrait(200, 10));
        assert!(!LayoutMode::Landscape.is_portrait(60, 60));
    }

    #[test]
    fn test_left_pane_size_increase() {
        assert_eq!(LeftPaneSize::Regular.increase(), LeftPaneSize::Half);
        assert_eq!(LeftPaneSize::Half.increase(), LeftPaneSize::Full);
        assert_eq!(LeftPaneSize::Full.increase(), LeftPaneSize::Regular);
    }

    #[test]
    fn test_left_pane_size_decrease() {
        assert_eq!(LeftPaneSize::Regular.decrease(), LeftPaneSize::Half);
        assert_eq!(LeftPaneSize::Half.decrease(), LeftPaneSize::Regular);
        assert_eq!(LeftPaneSize::Full.decrease(), LeftPaneSize::Half);
    }

    #[test]
    fn test_left_pane_size_widths() {
        assert_eq!(LeftPaneSize::Regular.left_width_percent(), 40);
        assert_eq!(LeftPaneSize::Half.left_width_percent(), 50);
        assert_eq!(LeftPaneSize::Full.left_width_percent(), 100);

        assert_eq!(LeftPaneSize::Regular.right_width_percent(), Some(60));
        assert_eq!(LeftPaneSize::Half.right_width_percent(), Some(50));
        assert_eq!(LeftPaneSize::Full.right_width_percent(), None);
    }

    #[test]
    fn test_focus_area_is_resizable() {
        assert!(!FocusArea::Search.is_resizable());
        assert!(FocusArea::ContextPanel.is_resizable());
        assert!(FocusArea::FiltersPanel.is_resizable());
        assert!(FocusArea::ContentPanel.is_resizable());
        assert!(FocusArea::Main.is_resizable());
        assert!(!FocusArea::Filter.is_resizable());
    }

    #[test]
    fn test_right_pane_size_increase() {
        assert_eq!(RightPaneSize::Regular.increase(), RightPaneSize::Full);
        assert_eq!(RightPaneSize::Full.increase(), RightPaneSize::SideComments);
        assert_eq!(RightPaneSize::SideComments.increase(), RightPaneSize::PreviewOnly);
        assert_eq!(RightPaneSize::PreviewOnly.increase(), RightPaneSize::Regular);
    }

    #[test]
    fn test_right_pane_size_decrease() {
        assert_eq!(RightPaneSize::Regular.decrease(), RightPaneSize::PreviewOnly);
        assert_eq!(RightPaneSize::PreviewOnly.decrease(), RightPaneSize::SideComments);
        assert_eq!(RightPaneSize::SideComments.decrease(), RightPaneSize::Full);
        assert_eq!(RightPaneSize::Full.decrease(), RightPaneSize::Regular);
    }

    #[test]
    fn right_pane_cycle_skips_side_comments_in_portrait() {
        use RightPaneSize::*;
        assert_eq!(Full.cycle(true, false), SideComments);
        assert_eq!(PreviewOnly.cycle(false, false), SideComments);
        assert_eq!(Full.cycle(true, true), PreviewOnly);
        assert_eq!(PreviewOnly.cycle(false, true), Full);
        assert_eq!(Regular.cycle(true, true), Full);
        assert_eq!(SideComments.effective(true), Full);
        assert_eq!(SideComments.effective(false), SideComments);
        assert_eq!(PreviewOnly.effective(true), PreviewOnly);
    }

    #[test]
    fn test_right_pane_size_is_fullscreen() {
        assert!(!RightPaneSize::Regular.is_fullscreen());
        assert!(RightPaneSize::Full.is_fullscreen());
        assert!(RightPaneSize::PreviewOnly.is_fullscreen());
        assert!(RightPaneSize::SideComments.is_fullscreen());
    }

    #[test]
    fn test_right_pane_size_hides_details() {
        assert!(!RightPaneSize::Regular.hides_details());
        assert!(!RightPaneSize::Full.hides_details());
        assert!(RightPaneSize::PreviewOnly.hides_details());
        assert!(!RightPaneSize::SideComments.hides_details());
        assert!(RightPaneSize::SideComments.details_beside());
        assert!(!RightPaneSize::Full.details_beside());
    }

    #[test]
    fn test_details_pane_size_increase() {
        assert_eq!(DetailsPaneSize::Regular.increase(), DetailsPaneSize::Half);
        assert_eq!(DetailsPaneSize::Half.increase(), DetailsPaneSize::Full);
        assert_eq!(DetailsPaneSize::Full.increase(), DetailsPaneSize::Regular);
    }

    #[test]
    fn test_details_pane_size_decrease() {
        assert_eq!(DetailsPaneSize::Regular.decrease(), DetailsPaneSize::Half);
        assert_eq!(DetailsPaneSize::Half.decrease(), DetailsPaneSize::Regular);
        assert_eq!(DetailsPaneSize::Full.decrease(), DetailsPaneSize::Half);
    }

    #[test]
    fn test_details_pane_size_is_fullscreen() {
        assert!(!DetailsPaneSize::Regular.is_fullscreen());
        assert!(!DetailsPaneSize::Half.is_fullscreen());
        assert!(DetailsPaneSize::Full.is_fullscreen());
    }

    #[test]
    fn test_details_pane_size_is_expanded() {
        assert!(!DetailsPaneSize::Regular.is_expanded());
        assert!(DetailsPaneSize::Half.is_expanded());
        assert!(DetailsPaneSize::Full.is_expanded());
    }
}

/// Configuration for a sidebar section's height.
#[derive(Debug, Clone, Copy)]
pub struct SectionConfig {
    /// Minimum height when unfocused
    pub min: u16,
    /// Maximum height when focused
    pub max: u16,
}

impl SectionConfig {
    pub fn new(min: u16, max: u16) -> Self {
        Self { min, max }
    }
}

/// Content for a tabbed panel.
pub enum TabContent {
    /// A list of items
    List(Panel),
    /// A code preview
    Preview(CodePreview),
    /// A markdown panel
    Markdown(MarkdownPanel),
}

impl TabContent {
    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        match self {
            TabContent::List(p) => p.render(area, buf),
            TabContent::Preview(p) => p.render(area, buf),
            TabContent::Markdown(p) => p.render(area, buf),
        }
    }

    pub fn handle_event(&mut self, event: &Event) -> bool {
        match self {
            TabContent::List(p) => p.handle_event(event),
            TabContent::Preview(p) => p.handle_event(event),
            TabContent::Markdown(p) => p.handle_event(event),
        }
    }

    pub fn set_focus(&mut self, focused: bool) {
        match self {
            TabContent::List(p) => p.set_focus(focused),
            TabContent::Preview(p) => p.set_focus(focused),
            TabContent::Markdown(p) => p.set_focus(focused),
        }
    }

    /// Set the `/` search query of a preview (empty clears it). Lists are
    /// narrowed by their filter instead, so this ignores them.
    pub fn set_search(&mut self, query: &str) {
        match self {
            TabContent::List(_) => {}
            TabContent::Preview(p) => {
                p.set_search(query);
            }
            TabContent::Markdown(p) => {
                p.set_search(query);
            }
        }
    }

    /// Check for selection changes (for live preview).
    pub fn take_selection_change(&mut self) -> Option<String> {
        match self {
            TabContent::List(p) => p.take_selection_change(),
            _ => None,
        }
    }
}

/// Data for a single step in a tour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepData {
    /// Path to the file for this step
    pub file_path: String,
    /// Line number to jump to (0-indexed)
    pub line_number: usize,
    /// Optional end line number for range highlighting (0-indexed, inclusive)
    pub line_end: Option<usize>,
    /// Real bookmark data
    pub bookmark: Bookmark,
    /// Resolution data if available
    pub resolution: Option<Resolution>,
    /// All resolutions for this bookmark (for showing full resolution history)
    pub resolutions: Vec<Resolution>,
    /// Health status of this step's bookmark, shown as a colored pager dot so
    /// the health of every step is visible while browsing a collection.
    pub health: HealthStatus,
    /// Whether the step's line range came from a successful live resolution.
    ///
    /// When `false` the bookmark's query no longer resolves and the line range
    /// is a stale persisted fallback, so the preview shows the file *without* a
    /// range highlight/gutter rather than pointing at a misleading location.
    pub resolved: bool,
    /// Byte range of the bookmarked node from live resolution; `None` for a
    /// persisted location. Scopes anchored comments exactly: whole lines can
    /// hold more than one function.
    pub byte_range: Option<(usize, usize)>,
    /// [`source_hash`](crate::browser::inline_threads::source_hash) of the
    /// file `byte_range` was resolved against. The range is only trusted
    /// while the shown code still hashes the same: offsets into an edited
    /// file point at other code.
    pub byte_range_source: Option<u64>,
}

/// A fully-computed bookmark preview, produced off the UI thread.
///
/// All expensive work (live resolution, file read, markdown rendering) is done
/// when this is built, so applying it to the [`RightPane`](super::RightPane) is
/// just field assignment with no I/O. Sent back to the UI thread via
/// [`Event::PreviewReady`](crate::event::Event::PreviewReady).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewPayload {
    /// Bookmark this preview belongs to.
    pub bookmark_id: String,
    /// Resolved step (file path + line range + bookmark metadata).
    pub step: StepData,
    /// File contents for the code preview.
    pub code: String,
    /// File extension (for syntax highlighting).
    pub extension: String,
    /// Relative path shown in the preview header.
    pub relative_path: String,
    /// Rendered markdown for the Info tab.
    pub info_markdown: String,
    /// Rendered markdown for the Details pane.
    pub details_markdown: String,
    /// Rendered markdown for the Comments pane.
    pub comments_markdown: String,
    /// The bookmark's query (shown in the Query tab).
    pub query: String,
}

/// The Info/Details/Comments markdown for a single collection step, rendered
/// off the UI thread.
///
/// Rendering this markdown is the expensive part of a step preview: it projects
/// each resolution's status (git ancestry queries) and compiles + renders three
/// handlebars templates. Doing it synchronously on every pager move is what made
/// collection paging lag, so the code pane is updated inline (cheap) while this
/// is computed on a background task and applied via
/// [`Event::StepPreviewReady`](crate::event::Event::StepPreviewReady).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepPreviewMarkdown {
    /// Rendered markdown for the Info tab.
    pub info_markdown: String,
    /// Rendered markdown for the Details pane.
    pub details_markdown: String,
    /// Rendered markdown for the Comments pane.
    pub comments_markdown: String,
}

/// A live-resolved update for one collection step, produced off the UI thread.
///
/// Entering a collection renders its steps immediately from cheap persisted data
/// (no tree-sitter parse, no git health projection). The expensive live
/// resolution then runs on a background task and streams back these updates,
/// each patching one [`StepData`] by its index in `steps_data` so the pager
/// corrects every step's location + health shortly after it appears. Mirrors the
/// `LiveHealthBatch` pattern used for the bookmark list dots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepLiveUpdate {
    /// Index into `steps_data` this update patches.
    pub index: usize,
    /// Live-resolved absolute file path (or the persisted fallback path).
    pub file_path: String,
    /// Live-resolved start line (0-indexed).
    pub line_number: usize,
    /// Live-resolved end line (0-indexed, inclusive), if any.
    pub line_end: Option<usize>,
    /// Whether live resolution succeeded; drives whether the range is highlighted.
    pub resolved: bool,
    /// Live-resolved byte range of the bookmarked node, if resolved.
    pub byte_range: Option<(usize, usize)>,
    /// Hash of the source `byte_range` was resolved against.
    pub byte_range_source: Option<u64>,
    /// Freshly projected health for this step's pager dot.
    pub health: HealthStatus,
}

/// Escape special markdown characters.
pub fn escape_markdown(text: &str) -> String {
    text.replace('_', "\\_")
        .replace('*', "\\*")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('#', "\\#")
}
