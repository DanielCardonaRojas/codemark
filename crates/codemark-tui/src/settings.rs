use crate::browser::ExternalCommand;
use crate::theme::ThemeRegistry;
use codemark_core::config::{OpenConfig, global_config_dir};
use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, List, ListItem, ListState, Paragraph, Widget, Wrap},
};
use std::cell::RefCell;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub enum SettingsAction {
    Handled,
    Unhandled,
    ThemeChanged,
    /// Surface a transient message to the user (e.g. a failed save or open).
    Notify(String),
    /// Fetch the grammar registry index on a background task and report back
    /// via `Event::RegistryIndexLoaded`. `refresh` bypasses the on-disk cache.
    FetchRegistry {
        refresh: bool,
    },
    /// Download and install a registry grammar on a background task and report
    /// back via `Event::GrammarInstalled`.
    InstallGrammar(String),
    /// Launch an external editor command (e.g. from the Configuration tab).
    OpenExternal(ExternalCommand),
}

/// The tabs available in the settings overlay, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    /// Important paths: database, registry, config, data/templates/models dirs,
    /// logs, plus the embeddings model and theme.
    Configuration,
    /// Theme selector.
    Theme,
    /// Installed and installable grammars, from the grammar registry.
    Languages,
    /// Version and project links (repository, support).
    About,
}

impl SettingsTab {
    /// Every tab, in the order they appear in the tab bar.
    pub const ALL: &'static [SettingsTab] = &[
        SettingsTab::Configuration,
        SettingsTab::Theme,
        SettingsTab::Languages,
        SettingsTab::About,
    ];

    /// The label shown for this tab in the tab bar.
    fn title(self) -> &'static str {
        match self {
            SettingsTab::Configuration => "Configuration",
            SettingsTab::Theme => "Theme",
            SettingsTab::Languages => "Languages",
            SettingsTab::About => "About",
        }
    }

    /// This tab's position in [`SettingsTab::ALL`].
    fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    /// The tab at `index`, wrapping around the ends.
    fn at(index: usize) -> SettingsTab {
        Self::ALL[index % Self::ALL.len()]
    }
}

/// Read the persisted `tui.theme` from the global `config.toml`, if present.
///
/// Used only as a fallback when no theme is actively applied — see
/// [`SettingsOverlay::new`].
fn read_global_config_theme() -> Option<String> {
    let path = global_config_dir()?.join("config.toml");
    let content = std::fs::read_to_string(&path).ok()?;
    let table = content.parse::<toml::Table>().ok()?;
    table
        .get("tui")
        .and_then(|tui| tui.as_table())
        .and_then(|tui| tui.get("theme"))
        .and_then(|theme| theme.as_str())
        .map(|s| s.to_string())
}

/// Whether `path` refers to a file rather than a directory.
///
/// Existing directories always return `false` (even when their name contains a
/// dot), as do paths ending with a path separator. Existing files always return
/// `true`, and non-existent paths with a file extension (such as `config.toml`
/// before it is created, or the daily-rotated log path) are also treated as
/// files so `[open]` can launch an editor for them instead of failing in the OS
/// opener.
fn is_file_target(path: &Path) -> bool {
    if path.is_dir()
        || path.to_str().is_some_and(|s| s.chars().last().is_some_and(std::path::is_separator))
    {
        return false;
    }
    path.is_file() || path.extension().is_some()
}

/// Resolve the configured `[open]` editor command for a Configuration-tab path
/// row, if it targets a file and an `[open]` template is configured.
///
/// Resolution order for file rows is `[open.extensions]` → `[open]` `default`
/// (with `{LINE_START}` = `1`, `{LINE_END}` = `1`, `{ID}` = `""`), without
/// falling back to `$EDITOR` or `"vim"`. Returns `None` for directory rows or
/// when no `[open]` template applies (or fails to tokenize), so the caller
/// falls back to `open::that`.
fn resolve_config_open_command(path: &str, open_config: &OpenConfig) -> Option<ExternalCommand> {
    let target = Path::new(path);
    if !is_file_target(target) {
        tracing::debug!(
            target: "codemark::shell",
            path = %path,
            "settings open: directory target, falling back to OS default"
        );
        return None;
    }

    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");
    let Some(template) = open_config.configured_template(ext) else {
        tracing::debug!(
            target: "codemark::shell",
            path = %path,
            extension = %ext,
            "settings open: no [open] template configured, falling back to OS default"
        );
        return None;
    };

    let Some(cmd) = open_config.build_configured_editor_command(path, ext, 1, 1, "") else {
        tracing::warn!(
            target: "codemark::shell",
            path = %path,
            extension = %ext,
            template = %template,
            "settings open: [open] template failed to tokenize, falling back to OS default"
        );
        return None;
    };

    tracing::debug!(
        target: "codemark::shell",
        path = %path,
        extension = %ext,
        program = %cmd.program,
        args = ?cmd.args,
        should_wait = cmd.should_wait,
        "settings open: resolved editor command"
    );

    Some(ExternalCommand::from(cmd))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigTarget {
    File(String),
    Directory(String),
}

pub type ConfigRow = (&'static str, String, Option<ConfigTarget>);

/// Modal, tabbed settings overlay: owns its visibility and selected-tab state.
pub struct SettingsOverlay {
    visible: bool,
    tab: SettingsTab,
    theme_registry: ThemeRegistry,
    available_themes: Vec<String>,
    selected_theme: usize,
    saved_theme: Option<String>,
    selected_about_link: usize,
    selected_config_row: usize,
    languages: crate::languages_tab::LanguagesTab,
    /// Screen rectangles of each tab label in the title bar, recorded on every
    /// render so [`SettingsOverlay::handle_mouse`] can map a click back to a
    /// tab. Interior mutability keeps `render` taking `&self`.
    tab_hit_areas: RefCell<Vec<(SettingsTab, Rect)>>,
}

impl Default for SettingsOverlay {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SettingsOverlay {
    /// Create a hidden overlay defaulting to the Configuration tab.
    ///
    /// `active_theme` is the theme that is actually applied right now, as
    /// resolved by `main.rs` (the `CODEMARK_TUI_THEME` env var or the layered
    /// config). It is the baseline for both the initial selection and the
    /// revert-on-close target, so previewing then cancelling restores exactly
    /// what was on screen — not whatever the persisted global config happens to
    /// hold. When `None` (no theme applied), we fall back to reading the
    /// persisted global `config.toml`.
    pub fn new(active_theme: Option<String>) -> Self {
        let theme_registry = ThemeRegistry::new();
        let available_themes = theme_registry.available();

        let saved_theme = active_theme.or_else(read_global_config_theme);

        // Determine the selected theme index from the baseline theme, or use default
        let selected_theme = available_themes
            .iter()
            .position(|t| Some(t) == saved_theme.as_ref())
            .unwrap_or_else(|| {
                // If not found, see if we can find the fallback theme
                available_themes.iter().position(|t| t == crate::theme::FALLBACK_THEME).unwrap_or(0)
            });

        Self {
            visible: false,
            tab: SettingsTab::Configuration,
            theme_registry,
            available_themes,
            selected_theme,
            saved_theme,
            selected_about_link: 0,
            selected_config_row: 0,
            languages: crate::languages_tab::LanguagesTab::new(),
            tab_hit_areas: RefCell::new(Vec::new()),
        }
    }

    /// Whether the overlay is currently shown.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// The currently selected tab.
    pub fn tab(&self) -> SettingsTab {
        self.tab
    }

    /// The Languages tab, for the main loop to deliver background results to.
    pub fn languages_mut(&mut self) -> &mut crate::languages_tab::LanguagesTab {
        &mut self.languages
    }

    /// Open the overlay on the Languages tab, selecting `language` when given
    /// (the `I` entry point, from a bookmark that shows "No grammar").
    pub fn open_languages(&mut self, language: Option<&str>) -> SettingsAction {
        self.visible = true;
        self.tab = SettingsTab::Languages;
        // Always called, so opening without a language drops an earlier request.
        self.languages.preselect(language);
        self.on_tab_shown()
    }

    /// Toggle visibility (the `,` entry point).
    pub fn toggle(&mut self) -> SettingsAction {
        self.visible = !self.visible;
        if !self.visible {
            return self.hide();
        }
        self.on_tab_shown()
    }

    /// Run the shown tab's first-show work: the Languages tab fetches the
    /// registry index the first time it is displayed.
    fn on_tab_shown(&mut self) -> SettingsAction {
        if self.tab == SettingsTab::Languages
            && let Some(action) = self.languages.on_shown()
        {
            return action;
        }
        SettingsAction::Handled
    }

    /// Hide the overlay and revert theme if un-saved.
    pub fn hide(&mut self) -> SettingsAction {
        self.visible = false;

        // Revert to saved theme when closing, returning ThemeChanged if it differs
        // from what's currently active (previewed).
        let current_preview = self.available_themes.get(self.selected_theme).cloned();

        // Reset selected index
        self.selected_theme = self
            .available_themes
            .iter()
            .position(|t| Some(t) == self.saved_theme.as_ref())
            .unwrap_or_else(|| {
                self.available_themes
                    .iter()
                    .position(|t| t == crate::theme::FALLBACK_THEME)
                    .unwrap_or(0)
            });

        let actual_saved = self.available_themes.get(self.selected_theme).cloned();

        if current_preview != actual_saved {
            self.apply_preview_theme();
            return SettingsAction::ThemeChanged;
        }
        SettingsAction::Handled
    }

    fn next_tab(&mut self) {
        self.tab = SettingsTab::at(self.tab.index() + 1);
    }

    fn prev_tab(&mut self) {
        // + len keeps the index non-negative before the modulo in `at`.
        self.tab = SettingsTab::at(self.tab.index() + SettingsTab::ALL.len() - 1);
    }

    /// Handle a mouse event while the overlay is open.
    ///
    /// A left click on a tab label in the title bar selects that tab; the hit
    /// rectangles are those recorded by the most recent [`render`](Self::render).
    /// Every event is swallowed so the overlay stays modal.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> SettingsAction {
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            let clicked = self.tab_hit_areas.borrow().iter().find_map(|(tab, rect)| {
                let hit = mouse.row == rect.y
                    && mouse.column >= rect.x
                    && mouse.column < rect.x.saturating_add(rect.width);
                hit.then_some(*tab)
            });
            if let Some(tab) = clicked {
                self.tab = tab;
                return self.on_tab_shown();
            }
        }
        SettingsAction::Handled
    }

    fn apply_preview_theme(&self) {
        if let Some(theme_name) = self.available_themes.get(self.selected_theme) {
            let (theme, palette) = self.theme_registry.resolve_full(theme_name);
            crate::theme::set_palette(palette);
            crate::component::code_preview::set_default_theme(theme);
        }
    }

    /// Persist the selected theme to the global `config.toml`'s `tui.theme` key.
    ///
    /// Edits the file in place with `toml_edit` so existing comments and
    /// formatting are preserved, and creates the config directory if it doesn't
    /// exist yet. `saved_theme` is only updated once the write actually
    /// succeeds; on failure an `Err(message)` is returned for the caller to
    /// surface, so a discarded error can't leave the in-memory state claiming a
    /// theme is persisted when it isn't.
    fn save_selected_theme(&mut self) -> Result<(), String> {
        let Some(theme_name) = self.available_themes.get(self.selected_theme).cloned() else {
            return Ok(());
        };
        let Some(config_dir) = global_config_dir() else {
            return Err("Could not resolve the global config directory".to_string());
        };

        std::fs::create_dir_all(&config_dir)
            .map_err(|e| format!("Failed to create config directory: {e}"))?;

        let path = config_dir.join("config.toml");
        // Only treat a missing file as an empty config — surfacing other read
        // failures (permissions, encoding, transient I/O) prevents clobbering an
        // existing config with just `tui.theme`.
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("Failed to read config.toml: {e}")),
        };
        let mut doc = content
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| format!("Failed to parse config.toml: {e}"))?;

        doc["tui"]["theme"] = toml_edit::value(theme_name.clone());

        std::fs::write(&path, doc.to_string())
            .map_err(|e| format!("Failed to write config.toml: {e}"))?;

        self.saved_theme = Some(theme_name);
        Ok(())
    }

    /// Handle a key while the overlay is open.
    pub fn handle_key(
        &mut self,
        code: KeyCode,
        config: &[ConfigRow],
        open_config: &OpenConfig,
    ) -> SettingsAction {
        match code {
            KeyCode::Esc | KeyCode::Char(',') => {
                return self.hide();
            }
            KeyCode::Char(']') | KeyCode::Right | KeyCode::Tab => {
                self.next_tab();
                return self.on_tab_shown();
            }
            KeyCode::Char('[') | KeyCode::Left | KeyCode::BackTab => {
                self.prev_tab();
                return self.on_tab_shown();
            }
            _ if self.tab == SettingsTab::Languages => return self.languages.handle_key(code),
            KeyCode::Char('j') | KeyCode::Down => {
                if self.tab == SettingsTab::Theme {
                    let max = self.available_themes.len().saturating_sub(1);
                    if self.selected_theme < max {
                        self.selected_theme += 1;
                        self.apply_preview_theme();
                        return SettingsAction::ThemeChanged;
                    }
                } else if self.tab == SettingsTab::About {
                    if self.selected_about_link < 1 {
                        self.selected_about_link += 1;
                    }
                } else if self.tab == SettingsTab::Configuration {
                    let max = config.len().saturating_sub(1);
                    if self.selected_config_row < max {
                        self.selected_config_row += 1;
                    }
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if self.tab == SettingsTab::Theme {
                    if self.selected_theme > 0 {
                        self.selected_theme -= 1;
                        self.apply_preview_theme();
                        return SettingsAction::ThemeChanged;
                    }
                } else if self.tab == SettingsTab::About {
                    if self.selected_about_link > 0 {
                        self.selected_about_link -= 1;
                    }
                } else if self.tab == SettingsTab::Configuration && self.selected_config_row > 0 {
                    self.selected_config_row -= 1;
                }
            }
            KeyCode::Enter => {
                if self.tab == SettingsTab::Theme {
                    if let Err(msg) = self.save_selected_theme() {
                        return SettingsAction::Notify(msg);
                    }
                } else if self.tab == SettingsTab::About {
                    let url = if self.selected_about_link == 0 {
                        env!("CARGO_PKG_REPOSITORY")
                    } else {
                        "https://github.com/sponsors/DanielCardonaRojas"
                    };
                    if let Err(e) = open::that(url) {
                        return SettingsAction::Notify(format!("Failed to open {url}: {e}"));
                    }
                } else if self.tab == SettingsTab::Configuration
                    && let Some((_, _, Some(target))) = config.get(self.selected_config_row)
                {
                    let path = match target {
                        ConfigTarget::Directory(path) => path,
                        ConfigTarget::File(path) => {
                            if let Some(cmd) = resolve_config_open_command(path, open_config) {
                                return SettingsAction::OpenExternal(cmd);
                            }
                            path
                        }
                    };
                    if let Err(e) = open::that(path) {
                        return SettingsAction::Notify(format!("Failed to open {path}: {e}"));
                    }
                }
            }
            _ => {}
        }
        SettingsAction::Handled
    }

    /// Render the overlay as a centered modal over `area`. In the
    /// single-column (`portrait`) layout the screen is narrow, so the modal
    /// takes nearly its full width instead of about half.
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        config: &[ConfigRow],
        portrait: bool,
    ) {
        let width_pct = if portrait { PORTRAIT_WIDTH_PCT } else { LANDSCAPE_WIDTH_PCT };
        let popup = centered_rect(area, width_pct, 0.7);
        crate::selection::clear_popup(popup, buf);

        let palette = crate::theme::palette();

        // A left-aligned bordered-block title starts at `popup.x + 1` (just
        // inside the left border) on row `popup.y`; track the running column so
        // each tab's screen rectangle can be recorded for click detection.
        let mut title_spans: Vec<Span> = vec![Span::raw(" ")];
        let mut hit_areas: Vec<(SettingsTab, Rect)> = Vec::new();
        let mut col = popup.x + 1 + 1; // left border + leading space span
        for (i, tab) in SettingsTab::ALL.iter().enumerate() {
            if i > 0 {
                title_spans.push(Span::styled(" · ", Style::default().fg(palette.gray)));
                col += 3;
            }
            let style = if *tab == self.tab {
                Style::default().fg(palette.accent).bold()
            } else {
                Style::default().fg(palette.dim)
            };
            let title = tab.title();
            let width = title.len() as u16;
            // Clamp the recorded rectangle to the visible title region so a
            // click on the top border can't select a tab whose label was
            // clipped on a narrow terminal. The right border occupies
            // `popup.x + popup.width - 1`, so that column is the exclusive bound.
            let title_right = popup.x.saturating_add(popup.width).saturating_sub(1);
            if col < title_right {
                let visible_width = width.min(title_right - col);
                hit_areas
                    .push((*tab, Rect { x: col, y: popup.y, width: visible_width, height: 1 }));
            }
            col += width;
            title_spans.push(Span::styled(title, style));
        }
        *self.tab_hit_areas.borrow_mut() = hit_areas;

        let block = Block::bordered()
            .border_type(crate::browser::tabs::popup_border_type())
            .border_style(Style::default().fg(palette.accent))
            .title(Line::from(title_spans))
            .title_alignment(Alignment::Left);
        let inner = block.inner(popup);
        block.render(popup, buf);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(inner);

        match self.tab {
            SettingsTab::Configuration => {
                render_configuration(chunks[0], buf, config, self.selected_config_row)
            }
            SettingsTab::Theme => {
                render_theme(chunks[0], buf, &self.available_themes, self.selected_theme)
            }
            SettingsTab::Languages => self.languages.render(chunks[0], buf),
            SettingsTab::About => render_about(chunks[0], buf, self.selected_about_link),
        }

        let hint = match self.tab {
            SettingsTab::Theme => Line::from(vec![
                Span::styled("j/k", Style::default().fg(palette.accent).bold()),
                Span::styled(" preview theme    ", Style::default().fg(palette.dim)),
                Span::styled("Enter", Style::default().fg(palette.accent).bold()),
                Span::styled(" save    ", Style::default().fg(palette.dim)),
                Span::styled("Esc", Style::default().fg(palette.accent).bold()),
                Span::styled(" close/revert", Style::default().fg(palette.dim)),
            ])
            .alignment(Alignment::Center),
            SettingsTab::Languages => self.languages.hint(),
            SettingsTab::About | SettingsTab::Configuration => Line::from(vec![
                Span::styled("j/k", Style::default().fg(palette.accent).bold()),
                Span::styled(" select link    ", Style::default().fg(palette.dim)),
                Span::styled("Enter", Style::default().fg(palette.accent).bold()),
                Span::styled(" open link    ", Style::default().fg(palette.dim)),
                Span::styled("[ / ]", Style::default().fg(palette.accent).bold()),
                Span::styled(" switch tabs    ", Style::default().fg(palette.dim)),
                Span::styled("Esc", Style::default().fg(palette.accent).bold()),
                Span::styled(" close", Style::default().fg(palette.dim)),
            ])
            .alignment(Alignment::Center),
        };
        Paragraph::new(hint).render(chunks[1], buf);
    }
}

fn render_theme(area: Rect, buf: &mut Buffer, themes: &[String], selected: usize) {
    let palette = crate::theme::palette();
    let items: Vec<ListItem> = themes
        .iter()
        .enumerate()
        .map(|(i, name)| {
            if i == selected {
                ListItem::new(Line::from(vec![
                    Span::styled("  \u{276f} ", Style::default().fg(palette.marker).bold()),
                    Span::styled(name.to_string(), Style::default().fg(palette.emphasis).bold()),
                ]))
            } else {
                ListItem::new(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(name.to_string(), Style::default().fg(palette.dim)),
                ]))
            }
        })
        .collect();

    let list = List::new(items);
    let mut state = ListState::default();
    state.select(Some(selected));

    ratatui::widgets::StatefulWidget::render(list, area, buf, &mut state);
}

/// Hard-wrap `s` into chunks no wider than `width` display columns.
///
/// Paths have few spaces, so word wrapping would leave long ones unbroken;
/// splitting on grapheme boundaries keeps every chunk within the column, and
/// measuring whole graphemes matches how the terminal renders them (e.g. an
/// emoji presentation sequence is wider than its code points summed).
fn wrap_to_width(s: &str, width: usize) -> Vec<String> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    let width = width.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for grapheme in s.graphemes(true) {
        let w = grapheme.width();
        if current_width + w > width && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push_str(grapheme);
        current_width += w;
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Narrowest value column the side-by-side Configuration layout accepts before
/// falling back to the compact (value-under-label) layout.
const MIN_VALUE_WIDTH: usize = 16;

/// Indent of value lines in the compact Configuration layout.
const COMPACT_VALUE_INDENT: usize = 4;

/// Render the Configuration tab: a `label : value` list of important paths and
/// settings, with labels aligned to the widest one.
///
/// Long values wrap onto continuation lines indented under the value column,
/// so each row's height is known up front. The text is then scrolled line by
/// line to keep the selected row visible on short terminals — showing its
/// first lines even when the row is taller than the whole area.
fn render_configuration(
    area: Rect,
    buf: &mut Buffer,
    rows: &[ConfigRow],
    selected_row: usize,
) {
    let palette = crate::theme::palette();
    let label_width = rows.iter().map(|(label, _, _)| label.len()).max().unwrap_or(0);
    // Side-by-side: marker (2) + label + two-space gap, then the value. When
    // that leaves too little room for the value (narrow terminals), switch to a
    // compact layout with the value on its own lines under the label.
    let side_by_side_indent = 2 + label_width + 2;
    let compact = (area.width as usize).saturating_sub(side_by_side_indent) < MIN_VALUE_WIDTH;
    let value_indent = if compact { COMPACT_VALUE_INDENT } else { side_by_side_indent };
    let value_width = (area.width as usize).saturating_sub(value_indent);

    let mut text = Text::default();
    // Line span (start, end) of the selected row, for scrolling.
    let mut selected_span = (0, 0);
    for (i, (label, value, has_path)) in rows.iter().enumerate() {
        let is_selected = i == selected_row;
        let is_link = has_path.is_some();

        let marker = if is_selected {
            Span::styled("\u{276f} ", Style::default().fg(palette.marker).bold())
        } else {
            Span::raw("  ")
        };

        // The label colour is constant; only the value/marker reflect selection.
        let label_style = Style::default().fg(palette.accent).bold();

        let value_style = if is_selected {
            if is_link {
                Style::default().fg(palette.inverse).bg(palette.accent).bold()
            } else {
                Style::default().fg(palette.emphasis).bold()
            }
        } else if is_link {
            Style::default().fg(palette.emphasis).underlined()
        } else {
            Style::default().fg(palette.emphasis)
        };

        let mut chunks = wrap_to_width(value, value_width).into_iter();
        let mut lines = if compact {
            vec![Line::from(vec![marker, Span::styled(label.to_string(), label_style)])]
        } else {
            let first = chunks.next().unwrap_or_default();
            vec![Line::from(vec![
                marker,
                Span::styled(format!("{label:<label_width$}  "), label_style),
                Span::styled(first, value_style),
            ])]
        };
        lines.extend(chunks.map(|chunk| {
            Line::from(vec![Span::raw(" ".repeat(value_indent)), Span::styled(chunk, value_style)])
        }));
        if is_selected {
            selected_span = (text.lines.len(), text.lines.len() + lines.len());
        }
        text.lines.extend(lines);
    }

    // Bring the selected row's end into view, but never scroll past its start.
    let (row_start, row_end) = selected_span;
    let offset = row_end.saturating_sub(area.height as usize).min(row_start);
    let offset = u16::try_from(offset).unwrap_or(u16::MAX);
    Paragraph::new(text).scroll((offset, 0)).render(area, buf);
}

/// Render the About tab: version and project links.
fn render_about(area: Rect, buf: &mut Buffer, selected_link: usize) {
    let palette = crate::theme::palette();

    let mut text = Text::default();
    text.push_line(Line::from(vec![
        Span::raw(" "),
        Span::styled("Codemark", Style::default().fg(palette.emphasis).bold()),
        Span::styled(
            "  — structural code bookmarks that survive refactoring",
            Style::default().fg(palette.dim),
        ),
    ]));
    text.push_line(Line::raw(""));

    // Version is not a link
    text.push_line(Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("{:<10}  ", "Version"), Style::default().fg(palette.accent).bold()),
        Span::styled(crate::VERSION, Style::default().fg(palette.emphasis)),
    ]));

    let links = [
        ("Repository", env!("CARGO_PKG_REPOSITORY")),
        ("Support", "https://github.com/sponsors/DanielCardonaRojas"),
    ];

    for (i, (name, url)) in links.iter().enumerate() {
        let value_style = if i == selected_link {
            Style::default().fg(palette.inverse).bg(palette.accent).bold()
        } else {
            Style::default().fg(palette.emphasis).underlined()
        };

        let marker = if i == selected_link {
            Span::styled("\u{276f} ", Style::default().fg(palette.marker).bold())
        } else {
            Span::raw("  ")
        };

        let link_label =
            Span::styled(format!("{name:<10}  "), Style::default().fg(palette.accent).bold());

        text.push_line(Line::from(vec![
            marker,
            link_label,
            Span::styled(url.to_string(), value_style),
        ]));
    }

    Paragraph::new(text).wrap(Wrap { trim: false }).render(area, buf);
}

/// Share of the screen width the modal takes in the two-column layout.
const LANDSCAPE_WIDTH_PCT: f32 = 0.55;
/// Share of the screen width the modal takes in the single-column layout.
const PORTRAIT_WIDTH_PCT: f32 = 0.92;

/// Compute a rectangle centered in `area`, sized to the given fraction of its
/// width and height.
fn centered_rect(area: Rect, width_pct: f32, height_pct: f32) -> Rect {
    let width = ((area.width as f32 * width_pct) as u16).clamp(0, area.width);
    let height = ((area.height as f32 * height_pct) as u16).clamp(0, area.height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_hidden_on_configuration_tab() {
        let overlay = SettingsOverlay::new(None);
        assert!(!overlay.is_visible());
        assert_eq!(overlay.tab(), SettingsTab::Configuration);
    }

    #[test]
    fn toggle_flips_visibility() {
        let mut overlay = SettingsOverlay::new(None);
        overlay.toggle();
        assert!(overlay.is_visible());
        overlay.toggle();
        assert!(!overlay.is_visible());
    }

    #[test]
    fn navigation_keys_cycle_tabs_and_wrap() {
        let mut overlay = SettingsOverlay::new(None);
        let open = OpenConfig::default();
        overlay.toggle();

        // Forward wraps from the last tab back to the first.
        for _ in 0..SettingsTab::ALL.len() {
            let action = overlay.handle_key(KeyCode::Char(']'), &[], &open);
            assert_eq!(action, expected_on_arrival(overlay.tab()));
        }
        assert_eq!(overlay.tab(), SettingsTab::Configuration);

        // Backward from the first tab wraps to the last.
        assert_eq!(overlay.handle_key(KeyCode::Char('['), &[], &open), SettingsAction::Handled);
        assert_eq!(overlay.tab(), *SettingsTab::ALL.last().unwrap());
    }

    /// What arriving on `tab` for the first time asks the main loop to do: the
    /// Languages tab fetches the registry index; every other tab nothing.
    fn expected_on_arrival(tab: SettingsTab) -> SettingsAction {
        match tab {
            SettingsTab::Languages => SettingsAction::FetchRegistry { refresh: false },
            _ => SettingsAction::Handled,
        }
    }

    #[test]
    fn the_languages_tab_fetches_the_registry_once() {
        let mut overlay = SettingsOverlay::new(None);
        let open = OpenConfig::default();
        overlay.toggle();
        while overlay.tab() != SettingsTab::Theme {
            overlay.handle_key(KeyCode::Char(']'), &[], &open);
        }
        assert_eq!(
            overlay.handle_key(KeyCode::Char(']'), &[], &open),
            SettingsAction::FetchRegistry { refresh: false }
        );
        assert_eq!(overlay.tab(), SettingsTab::Languages);

        // Leaving and coming back doesn't fetch again while one is in flight.
        overlay.handle_key(KeyCode::Char(']'), &[], &open);
        assert_eq!(overlay.handle_key(KeyCode::Char('['), &[], &open), SettingsAction::Handled);

        // Closing and reopening on the tab doesn't either.
        overlay.handle_key(KeyCode::Esc, &[], &open);
        assert_eq!(overlay.toggle(), SettingsAction::Handled);
        assert_eq!(overlay.tab(), SettingsTab::Languages);

        // Keys on the tab go to it: `r` asks for a forced refresh.
        overlay.languages_mut().on_index_loaded(Err("offline".into()));
        assert_eq!(
            overlay.handle_key(KeyCode::Char('r'), &[], &open),
            SettingsAction::FetchRegistry { refresh: true }
        );
    }

    #[test]
    fn esc_and_comma_close_overlay() {
        let mut overlay = SettingsOverlay::new(None);
        let open = OpenConfig::default();

        overlay.toggle();
        assert_eq!(overlay.handle_key(KeyCode::Esc, &[], &open), SettingsAction::Handled);
        assert!(!overlay.is_visible());

        overlay.toggle();
        assert_eq!(overlay.handle_key(KeyCode::Char(','), &[], &open), SettingsAction::Handled);
        assert!(!overlay.is_visible());
    }

    #[test]
    fn clicking_a_tab_label_selects_it() {
        let mut overlay = SettingsOverlay::new(None);
        overlay.toggle();

        // Render once so the title-bar hit areas are populated.
        let area = Rect::new(0, 0, 120, 40);
        let mut buf = Buffer::empty(area);
        overlay.render(area, &mut buf, &[], false);

        // Click the center of each tab's recorded rectangle and verify the
        // overlay switches to it.
        let targets: Vec<(SettingsTab, u16, u16)> = overlay
            .tab_hit_areas
            .borrow()
            .iter()
            .map(|(tab, rect)| (*tab, rect.x + rect.width / 2, rect.y))
            .collect();
        assert_eq!(targets.len(), SettingsTab::ALL.len());

        for (tab, column, row) in targets {
            let click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            };
            assert_eq!(overlay.handle_mouse(click), expected_on_arrival(tab));
            assert_eq!(overlay.tab(), tab);
        }
    }

    #[test]
    fn portrait_layout_widens_the_popup() {
        let mut overlay = SettingsOverlay::new(None);
        overlay.toggle();
        let area = Rect::new(0, 0, 80, 40);
        // The popup's left border: the first `┏` on its top row.
        let left_edge = |portrait: bool| {
            let mut buf = Buffer::empty(area);
            overlay.render(area, &mut buf, &[], portrait);
            (0..area.height)
                .find_map(|y| (0..area.width).find(|&x| buf[(x, y)].symbol() == "┏"))
                .expect("popup border drawn")
        };
        let landscape = left_edge(false);
        let portrait = left_edge(true);
        assert!(portrait < landscape, "portrait edge {portrait} vs landscape {landscape}");
        assert!(portrait <= 4, "portrait popup spans nearly the full width: {portrait}");
    }

    #[test]
    fn clipped_tab_labels_are_not_clickable() {
        let mut overlay = SettingsOverlay::new(None);
        overlay.toggle();

        // A narrow area clips the title bar; recorded hit areas must stay within
        // the visible title region (left of the right border) so a click on the
        // top border can't select a clipped tab.
        let area = Rect::new(0, 0, 24, 20);
        let mut buf = Buffer::empty(area);
        overlay.render(area, &mut buf, &[], false);

        let popup = centered_rect(area, LANDSCAPE_WIDTH_PCT, 0.7);
        let title_right = popup.x + popup.width - 1;
        for (_, rect) in overlay.tab_hit_areas.borrow().iter() {
            assert!(
                rect.x + rect.width <= title_right,
                "hit area {rect:?} extends past visible title bound {title_right}"
            );
        }
    }

    #[test]
    fn clicking_outside_tabs_keeps_selection() {
        let mut overlay = SettingsOverlay::new(None);
        overlay.toggle();

        let area = Rect::new(0, 0, 120, 40);
        let mut buf = Buffer::empty(area);
        overlay.render(area, &mut buf, &[], false);

        let before = overlay.tab();
        // A click well inside the body (not on the title row) is ignored.
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.width / 2,
            row: area.height / 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        assert_eq!(overlay.handle_mouse(click), SettingsAction::Handled);
        assert_eq!(overlay.tab(), before);
    }

    #[test]
    fn handle_key_is_modal_and_swallows_all_keys() {
        let mut overlay = SettingsOverlay::new(None);
        let open = OpenConfig::default();
        overlay.toggle();
        // An unrelated key is still consumed while the overlay is open.
        assert_eq!(overlay.handle_key(KeyCode::Char('q'), &[], &open), SettingsAction::Handled);
        assert!(overlay.is_visible());
    }

    #[test]
    fn wrap_to_width_splits_long_values() {
        assert_eq!(wrap_to_width("abcdef", 4), vec!["abcd", "ef"]);
        assert_eq!(wrap_to_width("abc", 10), vec!["abc"]);
        assert_eq!(wrap_to_width("", 5), vec![""]);
    }

    #[test]
    fn configuration_scrolls_to_keep_selected_row_visible() {
        let rows: Vec<ConfigRow> =
            (0..20).map(|i| ("Row", format!("value-{i}"), None)).collect();
        let area = Rect::new(0, 0, 40, 5);
        let mut buf = Buffer::empty(area);
        render_configuration(area, &mut buf, &rows, 19);
        let rendered: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("value-19"), "selected row scrolled out of view:\n{rendered}");
    }

    #[test]
    fn narrow_configuration_puts_values_under_labels() {
        let rows: Vec<ConfigRow> = vec![
            ("Content tab order", "Bookmarks".to_string(), None),
            ("Executable", "/opt/codemark/bin/codemark".to_string(), None),
        ];
        let area = Rect::new(0, 0, 20, 10);
        let mut buf = Buffer::empty(area);
        render_configuration(area, &mut buf, &rows, 0);
        let rendered: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Bookmarks"), "value hidden on a narrow terminal:\n{rendered}");
        assert!(rendered.contains("/opt/codemark/bi"), "value hidden:\n{rendered}");
    }

    #[test]
    fn wrap_to_width_measures_whole_graphemes() {
        // `#` + VS16 renders as a two-column emoji, so it can't share a
        // three-column chunk with both `a`s.
        assert_eq!(wrap_to_width("a#\u{fe0f}a", 3), vec!["a#\u{fe0f}", "a"]);
    }

    #[test]
    fn oversized_selected_row_shows_its_start() {
        let long = format!("/start/{}", "x".repeat(200));
        let rows: Vec<ConfigRow> =
            vec![("Version", "1.0".to_string(), None), ("Executable", long, None)];
        let area = Rect::new(0, 0, 40, 5);
        let mut buf = Buffer::empty(area);
        render_configuration(area, &mut buf, &rows, 1);
        let rendered: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Executable"), "oversized row not shown:\n{rendered}");
        assert!(rendered.contains("/start/"), "oversized row start not shown:\n{rendered}");
    }

    #[test]
    fn is_file_target_distinguishes_files_and_directories() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Real directory (plain and dotted name) → directory.
        assert!(!is_file_target(dir.path()));
        let dotted_dir = dir.path().join("configs.toml");
        std::fs::create_dir(&dotted_dir).expect("create dotted dir");
        assert!(!is_file_target(&dotted_dir));

        // Real files (with and without extension) → file.
        let toml_file = dir.path().join("config.toml");
        std::fs::write(&toml_file, "").expect("write config.toml");
        assert!(is_file_target(&toml_file));

        let plain_file = dir.path().join("README");
        std::fs::write(&plain_file, "").expect("write README");
        assert!(is_file_target(&plain_file));

        // Non-existent file with extension (e.g. uncreated config.toml or daily log) → file.
        assert!(is_file_target(&dir.path().join("missing.toml")));
        assert!(is_file_target(&dir.path().join("codemark-tui.log")));

        // Non-existent directory without extension (e.g. models/grammars dir) → directory.
        assert!(!is_file_target(&dir.path().join("models")));
        // Non-existent dotted path with trailing separator → directory.
        assert!(!is_file_target(Path::new("/tmp/not-here.d/")));
    }

    #[test]
    fn resolve_config_open_command_uses_extension_then_default_and_skips_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_file = dir.path().join("config.toml");
        std::fs::write(&config_file, "").expect("write config.toml");
        let log_file = dir.path().join("codemark-tui.log");
        let dotted_dir = dir.path().join("dir.toml");
        std::fs::create_dir(&dotted_dir).expect("create dotted dir");

        let mut open = OpenConfig {
            default: Some("vim +{LINE_START} {FILE} --id={ID}".to_string()),
            ..Default::default()
        };
        open.extensions.insert("toml".to_string(), "nvim {FILE}".to_string());

        // Extension match wins over default.
        let config_str = config_file.to_string_lossy().to_string();
        assert_eq!(
            resolve_config_open_command(&config_str, &open),
            Some(ExternalCommand {
                program: "nvim".to_string(),
                args: vec![config_str.clone()],
                should_wait: true,
                cwd: None,
            })
        );

        // Unmatched file extension falls back to `[open] default` with sane placeholders.
        let log_str = log_file.to_string_lossy().to_string();
        assert_eq!(
            resolve_config_open_command(&log_str, &open),
            Some(ExternalCommand {
                program: "vim".to_string(),
                args: vec!["+1".to_string(), log_str, "--id=".to_string()],
                should_wait: true,
                cwd: None,
            })
        );

        // Directory rows always return None (fall back to OS default), even if
        // their name ends in a configured extension.
        assert_eq!(resolve_config_open_command(&dir.path().to_string_lossy(), &open), None);
        assert_eq!(resolve_config_open_command(&dotted_dir.to_string_lossy(), &open), None);
    }

    #[test]
    fn resolve_config_open_command_returns_none_without_configured_template() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_file = dir.path().join("config.toml");
        std::fs::write(&config_file, "").expect("write config.toml");

        let empty = OpenConfig::default();
        assert_eq!(resolve_config_open_command(&config_file.to_string_lossy(), &empty), None);

        // An invalid configured template also falls back cleanly instead of panicking.
        let mut invalid = OpenConfig::default();
        invalid.extensions.insert("toml".to_string(), "nvim 'unterminated {FILE}".to_string());
        assert_eq!(resolve_config_open_command(&config_file.to_string_lossy(), &invalid), None);
    }

    #[test]
    fn resolve_config_open_command_handles_gui_editor_and_spaces_in_path() {
        let mut open = OpenConfig::default();
        open.extensions
            .insert("toml".to_string(), "code --goto {FILE}:{LINE_START}:{LINE_END}".to_string());
        let path = "/Users/alice/Library/Application Support/codemark/config.toml";
        assert_eq!(
            resolve_config_open_command(path, &open),
            Some(ExternalCommand {
                program: "code".to_string(),
                args: vec!["--goto".to_string(), format!("{path}:1:1")],
                should_wait: false,
                cwd: None,
            })
        );
    }

    #[test]
    fn configuration_enter_returns_open_external_for_configured_file_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_file = dir.path().join("config.toml");
        std::fs::write(&config_file, "").expect("write config.toml");
        let config_path = config_file.to_string_lossy().to_string();

        let rows = vec![
            ("Version", "1.0.0".to_string(), None),
            ("Global config", "~/config.toml".to_string(), Some(ConfigTarget::File(config_path.clone()))),
        ];
        let mut open = OpenConfig::default();
        open.extensions.insert("toml".to_string(), "nvim {FILE}".to_string());

        let mut overlay = SettingsOverlay::new(None);
        overlay.toggle();
        assert_eq!(overlay.tab(), SettingsTab::Configuration);

        // Pressing Enter on a non-path row (`None`) is a no-op.
        assert_eq!(overlay.handle_key(KeyCode::Enter, &rows, &open), SettingsAction::Handled);

        // Move down to Global config and press Enter → OpenExternal for nvim.
        assert_eq!(overlay.handle_key(KeyCode::Char('j'), &rows, &open), SettingsAction::Handled);
        assert_eq!(
            overlay.handle_key(KeyCode::Enter, &rows, &open),
            SettingsAction::OpenExternal(ExternalCommand {
                program: "nvim".to_string(),
                args: vec![config_path],
                should_wait: true,
                cwd: None,
            })
        );
        // Overlay stays visible so the user returns right where they left off.
        assert!(overlay.is_visible());
    }
}
