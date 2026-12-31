use crate::browser::right_pane::INFO_TAB_INDEX;
use crate::browser::{BrowserLayout, ContentTab, ContextTab, FocusArea};
use crate::ui::{HIDDEN_BINDING_PRIORITY, KeyBinding};

impl BrowserLayout {
    /// Get context-aware keybindings for the status bar.
    pub fn get_status_bindings(&self) -> Vec<KeyBinding> {
        self.get_context_bindings()
    }

    /// Get context-aware keybindings for help display.
    ///
    /// Returns a list of (key, description) tuples suitable for display in the help panel.
    /// The bindings are contextual based on the current focus area and active tab.
    pub fn get_help_bindings(&self) -> Vec<(&'static str, &'static str)> {
        if self.branch_picker.is_some() {
            return Self::branch_picker_bindings().to_vec();
        }
        if self.agent_picker.is_some() {
            return Self::agent_picker_bindings().to_vec();
        }
        if self.collection_picker.is_some() {
            return Self::collection_picker_bindings().to_vec();
        }
        if self.tag_input.is_some() {
            return Self::tag_input_bindings().to_vec();
        }
        // A modal dialog only accepts button navigation/activation.
        if self.has_active_dialog() {
            return vec![("←/→", "Select button"), ("Enter", "Activate"), ("Esc", "Cancel")];
        }
        if self.finder.is_some() {
            return self.finder_help_bindings();
        }

        let mut bindings = vec![
            ("q", "Quit"),
            ("?", "Keybindings"),
            (",", "Settings"),
            ("Tab", "Cycle focus"),
            ("Esc", "Back/Cancel"),
            ("s", "Focus search"),
            ("f", "New bookmark (find a file)"),
            ("/", "Filter list / search preview"),
            ("[", "Previous tab"),
            ("]", "Next tab"),
        ];
        // Mirrors `focus_column`: two columns (landscape), and neither the search bar nor
        // the filter input, whose arrows move the text cursor, nor a collection's steps,
        // which the arrows page through.
        let arrows_page_steps = self.arrows_page_steps();
        if !self.is_portrait()
            && !arrows_page_steps
            && !matches!(self.focus, FocusArea::Search | FocusArea::Filter)
        {
            bindings.push(("←/→", "Switch column"));
        }

        match self.focus {
            FocusArea::Search => {
                bindings.push(("Enter", "Search"));
                bindings.push(("Esc", "Clear"));
                // The FTS/semantic toggle only exists in semantic builds.
                #[cfg(feature = "semantic")]
                bindings.push(("Ctrl+S", "FTS / Sem"));
            }
            FocusArea::ContextPanel => {
                // Enter/Space act on whatever the active Context tab lists. The
                // Auth tab is read-only, so it advertises neither.
                match ContextTab::from_index(self.left_pane.context_panel.tabs.selected_index()) {
                    Some(ContextTab::Repos) => {
                        bindings.push(("Enter", "Select repo"));
                        bindings.push(("Space", "Toggle repo"));
                        bindings.push(("o", "Open repo"));
                    }
                    Some(ContextTab::Owners) => {
                        bindings.push(("Enter", "Toggle owner"));
                        bindings.push(("Space", "Toggle owner"));
                    }
                    Some(ContextTab::Auth) | None => {}
                }
                bindings.push(("+", "Increase pane"));
                bindings.push(("_", "Decrease pane"));
            }
            FocusArea::FiltersPanel => {
                bindings.push(("Enter", "Toggle filter"));
                bindings.push(("Space", "Toggle filter"));
                if self.tags_tab_focused() {
                    bindings.push(("n", "New tag"));
                    bindings.push(("R", "Rename tag (onto an existing one merges)"));
                    bindings.push(("d", "Delete tag"));
                }
                bindings.push(("+", "Increase pane"));
                bindings.push(("_", "Decrease pane"));
            }
            FocusArea::ContentPanel => {
                bindings.push(("+", "Increase pane"));
                bindings.push(("_", "Decrease pane"));
                match self.active_content_tab() {
                    Some(ContentTab::Tours) => {
                        bindings.push(("Enter", "Open tour"));
                        bindings.push(("p", "Pull tour"));
                        bindings.push(("P", "Push tour"));
                        bindings.push(("H", "Heal all"));
                    }
                    Some(ContentTab::Collections) => {
                        bindings.push(("Enter", "Open collection"));
                        // Pushing requires sync credentials, so only advertise it
                        // when authenticated.
                        if self.logged_in {
                            bindings.push(("P", "Push collection"));
                        }
                        bindings.push(("c", "Copy to branch"));
                        bindings.push(("m", "Move to branch"));
                        bindings.push(("d", "Delete collection"));
                        bindings.push(("H", "Heal all"));
                        bindings.push(("S", "Sort"));
                        bindings.push(("Ctrl+O", "Copy ID"));
                    }
                    Some(ContentTab::Bookmarks) => {
                        bindings.push(("Enter", "Preview bookmark"));
                        bindings.push(("o", "Open in editor"));
                        bindings.push(("g", "Go to collection"));
                        bindings.push(("d", "Delete bookmark"));
                        bindings.push(("H", "Heal"));
                        bindings.push(("S", "Sort"));
                        bindings.push(("Ctrl+O", "Copy ID"));
                    }
                    None => {}
                }
            }
            FocusArea::Main => {
                // On a collection/tour overview Enter enters the bookmarks flow;
                // in a code preview it toggles the column cursor; otherwise it
                // goes to the step or opens a focused link.
                if let Some(enter) = self.main_enter_description() {
                    bindings.push(("Enter", enter));
                }
                bindings.push(("o", "Open in editor"));
                if self.can_go_to_collection() {
                    bindings.push(("g", "Go to collection"));
                }
                if self.code_preview_focused() {
                    bindings.push(("c", "Comment on code / selection"));
                    bindings.push(("v", "Select a range to comment on"));
                    bindings.push(("w/b/e 0/^/$", "Move by word / line (with v or Enter)"));
                    bindings.push(("r", "Reply to comment"));
                    bindings.push(("E", "Edit your comment"));
                    bindings.push(("d", "Delete comment thread"));
                    if self.right_pane_size.effective(self.is_portrait()).details_beside() {
                        bindings.push(("z", "Fold thread replies"));
                        bindings.push(("Z", "Fold all thread replies"));
                    } else {
                        bindings.push(("z", "Fold comment / line"));
                        bindings.push(("Z", "Fold all comments"));
                    }
                    if self.right_pane.search_active() {
                        bindings.push(("}/{", "Next / previous comment"));
                    } else {
                        bindings.push(("n/N }/{", "Next / previous comment"));
                    }
                }
                if self.right_pane.search_active() {
                    bindings.push(("n/N", "Next / previous search match"));
                    bindings.push(("Esc", "Clear search"));
                }
                if self.right_pane.rail_has_focus() {
                    if self.right_pane.search_active() {
                        bindings.push(("j/k }/{", "Next / previous comment"));
                    } else {
                        bindings.push(("j/k n/N }/{", "Next / previous comment"));
                    }
                    bindings.push(("r", "Reply to comment"));
                    bindings.push(("E", "Edit your comment"));
                    bindings.push(("d", "Delete comment thread"));
                    bindings.push(("z", "Fold thread replies"));
                    bindings.push(("Z", "Fold all thread replies"));
                }
                // Links only exist in markdown panels, not the code preview.
                if self.right_pane.link_navigation_available() {
                    if self.right_pane.search_active() {
                        bindings.push(("}/{", "Cycle links"));
                    } else {
                        bindings.push(("n/N }/{", "Cycle links"));
                    }
                }
                if self.arrows_page_steps() {
                    bindings.push(("←/h", "Previous step"));
                    bindings.push(("→/l", "Next step"));
                } else {
                    bindings.push(("h", "Previous step"));
                    bindings.push(("l", "Next step"));
                }
                bindings.push(("H", "Heal"));
                bindings.push(("↑", "Focus steps"));
                bindings.push(("↓", "Focus details"));
                bindings.push(("+/-", "Cycle layout"));
                // Only show Ctrl+O binding when Info tab is selected
                if self.right_pane.steps.tabs.selected_index() == INFO_TAB_INDEX {
                    bindings.push(("Ctrl+O", "Copy markdown"));
                }
            }
            FocusArea::Filter => {}
        }

        // Navigation keys (always available)
        bindings.push(("j/↓", "Move down"));
        bindings.push(("k/↑", "Move up"));
        // J/K scroll the preview from any pane, but in Search focus those keys
        // type into the query box instead (the handler guards on the same
        // condition), so only advertise them when they're actually live.
        if self.focus != FocusArea::Search && self.missing_grammar_language().is_some() {
            bindings.push(("I", "Install grammar"));
        }
        if self.focus != FocusArea::Search {
            bindings.push(("J/K", "Scroll preview"));
        }

        bindings
    }

    /// What Enter does with the right pane focused. Mirrors the key's routing:
    /// the overview enters the collection (or opens a focused link), a code
    /// preview toggles its column cursor, and a markdown tab opens a link.
    /// `None` while the side comment list has focus, which ignores Enter.
    fn main_enter_description(&self) -> Option<&'static str> {
        if self.right_pane.overview_active {
            return Some("Open collection / Open link");
        }
        if self.right_pane.rail_has_focus() {
            return None;
        }
        Some(match self.right_pane.focused_preview_selection_mode() {
            Some(false) => "Column cursor (finer selection)",
            Some(true) => "Back to line selection",
            None => "Go to step / Open link",
        })
    }

    /// Get context-aware bindings as KeyBinding structs.
    ///
    /// Bindings carry a relevance priority so the status bar can drop the least
    /// relevant ones when space is tight. The `?` Help binding is pinned so it
    /// is always shown — it's how users reach the exhaustive help popup.
    ///
    /// Priority bands (higher = more relevant, shown first):
    /// - 255 (`pinned`): always shown, never dropped (e.g. `?` Help)
    /// - 90..255: primary context action (the thing you most likely want here)
    /// - 70..90: secondary context actions
    /// - 50..70: common global actions (Filter, Quit)
    /// - 1..50: low-value extras (Resize, Copy ID)
    /// - 0: hidden from the bar entirely (e.g. Enter, which is universal)
    fn get_context_bindings(&self) -> Vec<KeyBinding> {
        if self.branch_picker.is_some() {
            return Self::branch_picker_bindings()
                .into_iter()
                .map(|(k, d)| KeyBinding::new(k, d))
                .collect();
        }
        if self.agent_picker.is_some() {
            return Self::agent_picker_bindings()
                .into_iter()
                .map(|(k, d)| KeyBinding::new(k, d))
                .collect();
        }
        if self.collection_picker.is_some() {
            return Self::collection_picker_bindings()
                .into_iter()
                .map(|(k, d)| KeyBinding::new(k, d))
                .collect();
        }
        if self.tag_input.is_some() {
            return Self::tag_input_bindings()
                .into_iter()
                .map(|(k, d)| KeyBinding::new(k, d))
                .collect();
        }
        // A modal dialog only accepts button navigation/activation.
        if self.has_active_dialog() {
            return vec![
                KeyBinding::new("←/→", "Select"),
                KeyBinding::new("Enter", "Activate"),
                KeyBinding::new("Esc", "Cancel"),
            ];
        }
        if self.finder.is_some() {
            return self.finder_context_bindings();
        }

        // Context-specific bindings first (most relevant), then globals.
        let mut bindings: Vec<KeyBinding> = Vec::new();

        match self.focus {
            FocusArea::Search => {
                // Enter is universal; hidden from the bar but kept for the help popup.
                bindings.push(
                    KeyBinding::new("Enter", "Search").with_priority(HIDDEN_BINDING_PRIORITY),
                );
                // Esc clears the query and restores the full list, but there is
                // no on-screen affordance for it, so advertise it as the primary
                // context action while the search bar holds focus.
                bindings.push(KeyBinding::new("Esc", "Clear").with_priority(95));
                // The FTS/semantic toggle only exists in semantic builds.
                #[cfg(feature = "semantic")]
                bindings.push(KeyBinding::new("Ctrl+S", "FTS / Sem").with_priority(90));
            }
            FocusArea::ContextPanel => {
                // Repos / Owners / Auth. Enter is hidden from the bar but kept for
                // the help popup; the Auth tab is read-only so it advertises none.
                match ContextTab::from_index(self.left_pane.context_panel.tabs.selected_index()) {
                    Some(ContextTab::Repos) => {
                        bindings.push(
                            KeyBinding::new("Enter", "Select")
                                .with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        bindings.push(KeyBinding::new("o", "Open").with_priority(85));
                    }
                    Some(ContextTab::Owners) => {
                        // Enter is universal (hidden from the bar); Space is the
                        // discoverable toggle affordance, so advertise it as the
                        // primary action here.
                        bindings.push(
                            KeyBinding::new("Enter", "Toggle owner")
                                .with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        bindings.push(KeyBinding::new("Space", "Toggle owner").with_priority(85));
                    }
                    Some(ContextTab::Auth) | None => {}
                }
                bindings.push(KeyBinding::new("+/-", "Resize").with_priority(20));
            }
            FocusArea::FiltersPanel => {
                // Tags / Branches
                bindings.push(
                    KeyBinding::new("Enter", "Filter").with_priority(HIDDEN_BINDING_PRIORITY),
                );
                if self.tags_tab_focused() {
                    bindings.push(KeyBinding::new("n", "New").with_priority(90));
                    bindings.push(KeyBinding::new("R", "Rename").with_priority(85));
                    bindings.push(KeyBinding::new("d", "Delete").with_priority(80));
                }
                bindings.push(KeyBinding::new("+/-", "Resize").with_priority(20));
            }
            FocusArea::ContentPanel => {
                // Tours / Collections / Bookmarks
                match self.active_content_tab() {
                    Some(ContentTab::Tours) => {
                        bindings.push(KeyBinding::new("p", "Pull").with_priority(90));
                        bindings.push(KeyBinding::new("P", "Push").with_priority(85));
                        bindings.push(
                            KeyBinding::new("H", "Heal all").with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        bindings.push(KeyBinding::new("+/-", "Resize").with_priority(20));
                    }
                    Some(ContentTab::Collections) => {
                        bindings.push(
                            KeyBinding::new("Enter", "Open").with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        // Pushing requires sync credentials, so only advertise it
                        // when authenticated.
                        if self.logged_in {
                            bindings.push(KeyBinding::new("P", "Push").with_priority(85));
                        }
                        bindings.push(KeyBinding::new("m", "Move").with_priority(80));
                        bindings.push(KeyBinding::new("c", "Copy").with_priority(78));
                        bindings.push(KeyBinding::new("d", "Delete").with_priority(75));
                        bindings.push(
                            KeyBinding::new("H", "Heal all").with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        bindings.push(KeyBinding::new("S", "Sort").with_priority(35));
                        bindings.push(KeyBinding::new("Ctrl+O", "Copy ID").with_priority(30));
                        bindings.push(KeyBinding::new("+/-", "Resize").with_priority(20));
                    }
                    Some(ContentTab::Bookmarks) => {
                        bindings.push(
                            KeyBinding::new("Enter", "Preview")
                                .with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        bindings.push(KeyBinding::new("o", "Open").with_priority(85));
                        bindings.push(KeyBinding::new("g", "Collection").with_priority(78));
                        bindings.push(KeyBinding::new("d", "Delete").with_priority(75));
                        bindings.push(
                            KeyBinding::new("H", "Heal").with_priority(HIDDEN_BINDING_PRIORITY),
                        );
                        bindings.push(KeyBinding::new("S", "Sort").with_priority(35));
                        bindings.push(KeyBinding::new("Ctrl+O", "Copy ID").with_priority(30));
                        bindings.push(KeyBinding::new("+/-", "Resize").with_priority(20));
                    }
                    None => {
                        bindings.push(KeyBinding::new("+/-", "Resize").with_priority(20));
                    }
                }
            }
            FocusArea::Main => {
                if let Some(enter) = self.main_enter_description() {
                    bindings.push(
                        KeyBinding::new("Enter", enter).with_priority(HIDDEN_BINDING_PRIORITY),
                    );
                }
                bindings.push(KeyBinding::new("o", "Open File").with_priority(85));
                if self.can_go_to_collection() {
                    bindings.push(KeyBinding::new("g", "Collection").with_priority(50));
                }
                if self.code_preview_focused() {
                    bindings.push(KeyBinding::new("c", "Comment").with_priority(60));
                }
                if self.right_pane.rail_has_focus() {
                    bindings.push(KeyBinding::new("j/k", "Comments").with_priority(62));
                }
                // The picked thread beside the code: its keys live here and on
                // the side panel's border, not on the bubble.
                if let Some(has_replies) = self.right_pane.side_thread_picked() {
                    bindings.push(KeyBinding::new("r", "Reply").with_priority(61));
                    let keys = if self.right_pane.search_active() { "}/{" } else { "n/N" };
                    bindings.push(KeyBinding::new(keys, "Next comment").with_priority(59));
                    if has_replies {
                        bindings.push(KeyBinding::new("z", "Fold replies").with_priority(58));
                    }
                }
                // Links only exist in markdown panels, not the code preview.
                if self.right_pane.link_navigation_available() {
                    let keys = if self.right_pane.search_active() { "}/{" } else { "n/N" };
                    bindings.push(KeyBinding::new(keys, "Links").with_priority(40));
                }
                if self.right_pane.search_active() {
                    bindings.push(KeyBinding::new("n/N", "Next match").with_priority(64));
                }
                bindings.push(KeyBinding::new("H", "Heal").with_priority(HIDDEN_BINDING_PRIORITY));
                bindings.push(KeyBinding::new("Esc", "Back to Tours").with_priority(72));
                if self.right_pane.steps.tabs.selected_index() == INFO_TAB_INDEX {
                    bindings.push(KeyBinding::new("Ctrl+O", "Copy markdown").with_priority(30));
                }
                bindings.push(KeyBinding::new("+/-", "Cycle layout").with_priority(25));
            }
            FocusArea::Filter => {}
        }

        // The previewed bookmark can't be read without a grammar: offer the
        // install right where the user meets the problem. Ranked above the
        // pane's own actions — it is the only thing that unblocks this view.
        if self.focus != FocusArea::Search && self.missing_grammar_language().is_some() {
            bindings.push(KeyBinding::new("I", "Install grammar").with_priority(96));
        }

        // Global bindings, always appended. `?` Help and `,` Settings are
        // pinned so the two overlays stay discoverable even on a narrow bar.
        // `s` Search is omitted while the bar is focused, where the key types.
        if self.focus != FocusArea::Search {
            bindings.push(KeyBinding::new("s", "Search").with_priority(58));
            bindings.push(KeyBinding::new("f", "New bookmark").with_priority(57));
        }
        let slash = if self.focus == FocusArea::Main { "Find" } else { "Filter" };
        bindings.push(KeyBinding::new("/", slash).with_priority(60));
        bindings.push(KeyBinding::new("q", "Quit").with_priority(55));
        bindings.push(KeyBinding::new("?", "Help").pinned());
        bindings.push(KeyBinding::new(",", "Settings").pinned());

        bindings
    }
}
