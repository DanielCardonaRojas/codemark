//! Process entry point for the TUI, shared by the standalone `codemark-tui`
//! binary and the bundled `codemark tui` subcommand.
//!
//! The whole run loop lives here (rather than in `main.rs`) so it can be linked
//! as a library and driven in-process: when `codemark-cli` is built with its
//! `bundled-tui` feature, `codemark tui` calls [`run`] directly instead of
//! `exec`ing a separate `codemark-tui` binary. The standalone binary's `main`
//! is a thin wrapper over the same function.

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::io;
use std::time::{Duration, Instant};

use crate::{
    browser::BrowserLayout,
    event::{Event, EventHandlerConfig},
    state::{AppMode, AppState},
    ui::{self, NotificationType},
};

/// Run the TUI to completion.
///
/// Returns `Ok(None)` for a normal exit and `Ok(Some(code))` when the process
/// should terminate with a specific exit code (e.g. after handing the terminal
/// to an external editor). Callers own the decision to `std::process::exit`.
///
/// Reads `std::env::args` directly so it behaves identically whether invoked as
/// the standalone `codemark-tui` binary or as `codemark tui ...` (the extra
/// leading `codemark`/`tui` arguments are harmless; only flags are inspected).
pub async fn run() -> Result<Option<i32>> {
    // `--list-themes` prints every known theme name (one per line) and exits,
    // without entering the alternate screen; `--list-schemes` prints only the
    // base16/base24 schemes (which re-theme the whole TUI chrome). Used by the
    // screenshot tooling to drive a per-theme capture loop, and handy for
    // discovering theme names.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--list-themes" || a == "--list-schemes") {
        let registry = crate::theme::ThemeRegistry::new();
        let names = if args.iter().any(|a| a == "--list-schemes") {
            registry.scheme_names()
        } else {
            registry.available()
        };
        for name in names {
            println!("{name}");
        }
        return Ok(None);
    }

    // `--collection`/`--layout` shape the initial dashboard; `--help` prints
    // usage. Parsed before the alternate screen so errors stay readable.
    let startup = match crate::startup::StartupOptions::parse(args.iter().skip(1)) {
        Ok(opts) if opts.help => {
            print!("{}", crate::startup::StartupOptions::usage());
            return Ok(None);
        }
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("codemark: tui: {err}\n\nRun with --help for usage.");
            return Ok(Some(2));
        }
    };

    // Initialize file-based logging before anything else
    let _log_guard = crate::logging::init_logging();

    // Write the shipped templates, refreshing any that are out of date.
    //
    // The dashboard's preview panes render through the same on-disk templates
    // as the CLI, but neither TUI path goes through `codemark-cli`'s `main`
    // (the bundled subcommand returns before that check, and the standalone
    // binary never runs it). Without this, someone who only ever launches the
    // TUI keeps an old template forever and is never told why a new section is
    // missing. Runs before the alternate screen is entered so the warning is
    // actually readable, and before any template is loaded or cached.
    for stale in codemark_core::templates::ensure_default_template_exists() {
        tracing::warn!(
            target: "codemark::ui",
            template = %stale.name,
            path = %stale.path.display(),
            "customized template predates this release"
        );
        eprintln!(
            "codemark: {} is customized and predates this release, so sections added \
             since will not render.\n  Delete {} to take the current default.",
            stale.name,
            stale.path.display()
        );
    }

    // Install a panic hook that restores the terminal before delegating to the
    // hook it replaced, and reinstate that hook when the dashboard exits. The
    // guard's Drop runs on both a normal return and a caught unwind, so a host
    // embedding the TUI in-process (e.g. `codemark tui` bundled into the CLI)
    // keeps its own panic handling once `run` returns.
    let _panic_guard = PanicHookGuard::install();

    // Create and run the app
    let result = run_app(startup).await;

    // Ensure terminal is restored
    restore_terminal();

    result
}

/// The boxed panic hook type returned by [`std::panic::take_hook`].
type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// RAII guard that installs a terminal-restoring panic hook and reinstates the
/// hook it replaced on drop.
///
/// The installed hook first restores the terminal, then calls the previous hook
/// so the host's (or default) panic reporting still runs. This is the standard
/// save/restore pattern for terminal apps (as used by ratatui and color-eyre).
///
/// On a **normal** drop the original hook is reinstated. On drop **during a
/// panic unwind** the restore is skipped: `std::panic::set_hook` aborts the
/// process when called from a panicking thread ("panic in a destructor during
/// cleanup"), so restoring there would turn a host's recoverable
/// `catch_unwind(run)` into a hard abort. In that case the installed hook simply
/// stays — and because it chains to the previous hook, the host's reporting is
/// still invoked (just after a harmless extra terminal restore).
struct PanicHookGuard {
    // Wrapped in `Arc` so both the installed hook and the Drop-time restore can
    // share ownership of the previous hook (a `Box<dyn Fn>` is not `Clone`).
    prev: std::sync::Arc<PanicHook>,
}

impl PanicHookGuard {
    fn install() -> Self {
        let prev = std::sync::Arc::new(std::panic::take_hook());
        let chained = std::sync::Arc::clone(&prev);
        std::panic::set_hook(Box::new(move |panic_info| {
            restore_terminal();
            chained(panic_info);
        }));
        Self { prev }
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        // Never call `set_hook` while unwinding — it aborts the process. The
        // chained hook stays installed instead, keeping host reporting intact.
        if std::thread::panicking() {
            return;
        }
        let prev = std::sync::Arc::clone(&self.prev);
        std::panic::set_hook(Box::new(move |panic_info| prev(panic_info)));
    }
}

/// Run the main application.
///
/// Returns `Ok(None)` for normal exit, `Ok(Some(code))` when the process
/// should terminate with a specific exit code.
async fn run_app(startup: crate::startup::StartupOptions) -> Result<Option<i32>> {
    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // EnableFocusChange lets the terminal report FocusGained/FocusLost so the
    // browser can re-check login state (Tours-tab visibility) when the user
    // returns after an external `codemark auth login`/`logout`.
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableFocusChange)?;
    // Wrapped so an unchanged frame writes nothing: see `quiet_backend` for why
    // an idle TUI must stay silent.
    let backend = crate::quiet_backend::QuietBackend::new(CrosstermBackend::new(stdout));
    let mut terminal = Terminal::new(backend)?;

    // Create app state
    let mut state = AppState::new();

    // Initialize Codemark Core Database
    use codemark_core::storage::Workspace;
    let db = Workspace::open_primary(None)?;

    // Setup event receiver
    let (mut event_rx, event_handler) = crate::event::EventHandler::with_receiver(
        EventHandlerConfig::default().tick_rate(Duration::from_millis(100)),
    )?;

    // Apply the configured TUI theme to code previews before any are created.
    // Theme is a user preference resolved from the layered config (global +
    // per-repo override) using the primary database's `.codemark` directory.
    crate::theme::ensure_default_themes_exist();
    let config = match db.path().parent() {
        Some(codemark_dir) => codemark_core::config::Config::load_layered(codemark_dir),
        None => codemark_core::config::Config::default(),
    };
    // Theme precedence: the CODEMARK_TUI_THEME env var (used by the screenshot
    // tooling and for ad-hoc previewing) overrides the layered config value.
    let theme_name = std::env::var("CODEMARK_TUI_THEME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| config.tui.theme.clone());
    if let Some(theme_name) = theme_name.as_deref() {
        // Resolve the preview theme and the chrome palette from one source so the
        // whole TUI is cohesive (base16 schemes drive both from a single palette).
        let registry = crate::theme::ThemeRegistry::new();
        let (theme, palette) = registry.resolve_full(theme_name);
        crate::theme::set_palette(palette);
        crate::component::code_preview::set_default_theme(theme);
    }

    // The grammar registry client for the settings overlay's Languages tab.
    // Built once from the layered config; each background task gets a clone.
    let registry_client =
        codemark_core::grammar::registry_source::RegistryClient::from_config(&config.grammars)
            .map_err(|e| e.to_string());

    // Paused while a terminal editor owns the terminal.
    let input_gate = event_handler.input_gate();
    // Turned back on after the editor exits (it may switch it off).
    let bracketed_paste = event_handler.bracketed_paste();

    // Create the browser layout
    let mut layout = BrowserLayout::new(db, event_handler);

    // Notification state (message, type, when it was shown)
    let mut notification: Option<(String, NotificationType, Instant)> = None;
    let notification_duration = Duration::from_secs(2);

    // Apply startup options: open the requested collection first (it moves
    // focus to the preview), then arrange the panes so the layout wins.
    if let Some(name) = startup.collection.as_deref()
        && let Err(err) = layout.open_collection(name)
    {
        tracing::warn!(target: "codemark::ui", collection = %name, %err, "startup collection");
        notification = Some((err, NotificationType::Error, Instant::now()));
    }
    if let Some(startup_layout) = startup.layout {
        layout.apply_layout(startup_layout);
    }

    // Main loop. Two independent modal overlays, both painted on top of the
    // main UI: the contextual keybindings cheat sheet (`?`) and the global
    // settings overlay (`,`). They are mutually exclusive — opening one closes
    // the other.
    let mut show_keys = false;
    // Baseline the settings theme selector on the theme actually applied above
    // (env var or layered config), not just the persisted global config.
    let mut settings = crate::settings::SettingsOverlay::new(theme_name);

    // Mouse drag selection (copy on release). Mouse capture disables the
    // terminal's own selection, so it is rebuilt on top of the rendered frame:
    // `last_frame` is the previous frame *without* the selection highlight,
    // which the selector reads bounds and text from.
    let mut mouse_selector = crate::selection::MouseSelector::new();
    let mut last_frame = ratatui::buffer::Buffer::default();

    while state.is_running() {
        // Draw the UI
        terminal.draw(|f| {
            let size = f.area();
            // Panes re-register their selectable content as they draw.
            crate::selection::begin_frame();

            // The main layout + status bar are always drawn; an overlay (when
            // visible) is painted on top as a modal popup.
            let chunks = ratatui::layout::Layout::default()
                .direction(ratatui::layout::Direction::Vertical)
                .constraints([
                    ratatui::layout::Constraint::Min(0),
                    ratatui::layout::Constraint::Length(1),
                ])
                .split(size);

            // The help and settings overlays hold focus while open, so the
            // panes under them draw released.
            crate::browser::tabs::render_behind_popup(show_keys || settings.is_visible(), || {
                layout.render(chunks[0], f.buffer_mut())
            });

            // `/` on the right pane searches its preview, vim-style: the
            // prompt is `/` and the typed query is followed by its count, the
            // one place a `[0/0]` shows (no match, no line to sit on).
            let searching_preview = state.get_string("filter_target") == Some("main");
            let query = state.get_string("filter_buffer").map(|query| {
                match layout.preview_search_counter().filter(|_| searching_preview) {
                    Some(counter) => format!("{query}  {counter}"),
                    None => query.to_string(),
                }
            });
            ui::render_status_bar(
                chunks[1],
                f.buffer_mut(),
                state.mode(),
                &layout.get_status_bindings(),
                Some(layout.get_status_metadata()),
                query.as_deref(),
                if searching_preview { "/" } else { "Filter: " },
            );

            if show_keys {
                // Contextual keybindings cheat sheet: a simple centered list.
                let bindings = layout.get_help_bindings();
                let help_width = 50.min(size.width.saturating_sub(4));
                let help_height = (bindings.len() as u16 + 4).min(size.height.saturating_sub(4));
                let help_area = ratatui::layout::Rect {
                    x: (size.width.saturating_sub(help_width)) / 2,
                    y: (size.height.saturating_sub(help_height)) / 2,
                    width: help_width,
                    height: help_height,
                };
                ui::render_help_panel(help_area, f.buffer_mut(), &bindings);
            } else if settings.is_visible() {
                let config = layout.config_info();
                settings.render(size, f.buffer_mut(), &config, layout.is_portrait());
            }

            // Draw notification if present
            if let Some((msg, notification_type, _)) = &notification {
                let notif_area = ratatui::layout::Rect {
                    x: 0,
                    y: size.height.saturating_sub(1),
                    width: size.width,
                    height: 1,
                };
                ui::render_notification(notif_area, f.buffer_mut(), msg, *notification_type);
            }

            // Snapshot the frame before painting the selection over it, so the
            // selector always reads the real content.
            last_frame.clone_from(f.buffer_mut());
            if let Some(selection) = mouse_selector.selection() {
                crate::selection::apply_highlight(f.buffer_mut(), &selection);
            }
        })?;

        // Handle events (blocking wait for next event)
        if let Some(event) = event_rx.recv().await {
            let mut events = vec![event];

            // Drain any other pending events to process them all before next draw
            while let Ok(ev) = event_rx.try_recv() {
                events.push(ev);
            }

            // Ctrl+C anywhere in the batch wins over everything queued ahead of
            // it. Otherwise a backlog (say, several focus changes from flipping
            // tabs, each reloading the panels) would run first and the escape
            // hatch would feel dead.
            if events.iter().any(is_ctrl_c) {
                tracing::debug!(target: "codemark::ui", "Ctrl+C received, quitting");
                state.quit();
                break;
            }

            // Repeated focus changes in one batch (several tab switches while
            // the UI was busy) collapse to a single reload: each `FocusGained`
            // re-scans grammars and rebuilds every panel, and the result of
            // the last one supersedes the others.
            coalesce_focus_events(&mut events);

            // Drag selection sees mouse input first: a press is held until it
            // proves to be a click, a drag is swallowed and its release copies,
            // and keys or resizes clear the painted selection.
            let events = mouse_selector.route(events, &last_frame, |text| {
                layout.copy_and_notify(text, None);
            });
            if let Some(copied) = layout.take_pending_notification() {
                notification = Some((
                    copied.message,
                    if copied.success { NotificationType::Info } else { NotificationType::Error },
                    Instant::now(),
                ));
            }

            for event in events {
                let mut handled = false;
                let mode_before = state.mode();

                match &event {
                    Event::Key(key) => {
                        // Ctrl+C quits from any mode or overlay, mirroring lazygit:
                        // it's the universal "get me out" escape hatch. Raw mode
                        // (enabled in `run_app`) suppresses the terminal's
                        // Ctrl+C→SIGINT translation, so it arrives here as an
                        // ordinary key event rather than a signal — hence a key
                        // binding, not a signal handler. This precedes the
                        // per-mode dispatch below so it also fires behind modal
                        // overlays (keybindings, settings) and in input modes,
                        // where `q` is intentionally suppressed.
                        if key.code == event::KeyCode::Char('c')
                            && key.modifiers.contains(event::KeyModifiers::CONTROL)
                        {
                            tracing::debug!(target: "codemark::ui", "Ctrl+C received, quitting");
                            state.quit();
                            break;
                        }
                        match state.mode() {
                            AppMode::Normal if show_keys => {
                                // The keybindings cheat sheet is modal: it
                                // swallows every key; Esc or `?` closes it.
                                // `q` still quits (global escape hatch) so the
                                // overlay doesn't trap the user.
                                if key.code == event::KeyCode::Char('q') {
                                    state.quit();
                                } else if matches!(
                                    key.code,
                                    event::KeyCode::Esc | event::KeyCode::Char('?')
                                ) {
                                    show_keys = false;
                                }
                                handled = true;
                            }
                            AppMode::Normal if settings.is_visible() => {
                                // The settings overlay is modal, but `q` still
                                // quits (global escape hatch) so it doesn't trap
                                // the user; every other key is swallowed (tab
                                // switching, Esc/`,` to close).
                                if key.code == event::KeyCode::Char('q') {
                                    state.quit();
                                } else {
                                    let (config, open_config) = layout.config_info_with_open();
                                    let action =
                                        settings.handle_key(key.code, &config, &open_config);
                                    // An explicit refresh (`r` on Languages) covers
                                    // what is installed too: re-scan the grammar
                                    // cache — another process may have changed it
                                    // while we kept focus — then let the tab
                                    // re-read it. Same reload as FocusGained.
                                    if action
                                        == (crate::settings::SettingsAction::FetchRegistry {
                                            refresh: true,
                                        })
                                    {
                                        layout.reload_grammars();
                                        settings.languages_mut().on_grammars_changed();
                                    }
                                    run_settings_action(
                                        action,
                                        &mut layout,
                                        &mut notification,
                                        &registry_client,
                                    );
                                }
                                handled = true;
                            }
                            AppMode::Normal => {
                                // Handle global key bindings (disabled when Search is focused).
                                // A modal dialog also suppresses them so all keys route to the
                                // dialog via layout.handle_event below.
                                let search_focused =
                                    layout.focus() == crate::browser::FocusArea::Search;
                                let dialog_active = layout.has_active_dialog();
                                match key.code {
                                    event::KeyCode::Char('q')
                                        if !search_focused && !dialog_active =>
                                    {
                                        state.quit();
                                        handled = true;
                                    }
                                    event::KeyCode::Char('?')
                                        if !search_focused && !dialog_active =>
                                    {
                                        // Open the contextual keybindings cheat
                                        // sheet (closing settings if it was up).
                                        show_keys = true;
                                        settings.hide();
                                        handled = true;
                                    }
                                    event::KeyCode::Char('I')
                                        if !search_focused && !dialog_active =>
                                    {
                                        // Install a grammar: open Settings on the
                                        // Languages tab, with the previewed
                                        // bookmark's language selected when it
                                        // shows "No grammar".
                                        let language = layout.missing_grammar_language();
                                        tracing::debug!(
                                            target: "codemark::ui",
                                            language = ?language,
                                            "opening the Languages tab"
                                        );
                                        show_keys = false;
                                        let action = settings.open_languages(language.as_deref());
                                        run_settings_action(
                                            action,
                                            &mut layout,
                                            &mut notification,
                                            &registry_client,
                                        );
                                        handled = true;
                                    }
                                    event::KeyCode::Char(',')
                                        if !search_focused && !dialog_active =>
                                    {
                                        // Open the global settings overlay.
                                        match settings.toggle() {
                                            crate::settings::SettingsAction::ThemeChanged => {
                                                layout.refresh_all_panels();
                                            }
                                            action => run_settings_action(
                                                action,
                                                &mut layout,
                                                &mut notification,
                                                &registry_client,
                                            ),
                                        }
                                        handled = true;
                                    }
                                    event::KeyCode::Char('/') if !dialog_active => {
                                        // Set the filter target based on current focus before entering filter mode
                                        let filter_target = match layout.focus() {
                                            crate::browser::FocusArea::ContextPanel => "panel1",
                                            crate::browser::FocusArea::FiltersPanel => "panel2",
                                            crate::browser::FocusArea::ContentPanel => "panel3",
                                            crate::browser::FocusArea::Main => "main",
                                            crate::browser::FocusArea::Search => "panel1", // Search filters ContextPanel
                                            crate::browser::FocusArea::Filter => "panel3",
                                        };
                                        state.set_string("filter_target", filter_target);
                                    }
                                    // A code preview in visual or cursor mode
                                    // leaves that mode first (the layout
                                    // handles it); the next Esc clears the
                                    // search.
                                    event::KeyCode::Esc
                                        if !dialog_active && !layout.preview_wants_esc() =>
                                    {
                                        if notification.is_some() {
                                            notification = None;
                                            handled = true;
                                        } else {
                                            // Clear the active filter for the focused panel
                                            let filter_key = match layout.focus() {
                                                crate::browser::FocusArea::ContextPanel => {
                                                    "active_filter_panel1"
                                                }
                                                crate::browser::FocusArea::FiltersPanel => {
                                                    "active_filter_panel2"
                                                }
                                                crate::browser::FocusArea::ContentPanel => {
                                                    "active_filter_panel3"
                                                }
                                                crate::browser::FocusArea::Main => {
                                                    "active_filter_main"
                                                }
                                                crate::browser::FocusArea::Search => {
                                                    "active_filter_panel1"
                                                }
                                                crate::browser::FocusArea::Filter => {
                                                    "active_filter_panel3"
                                                }
                                            };
                                            if state
                                                .get_string(filter_key)
                                                .is_some_and(|q| !q.is_empty())
                                            {
                                                state.set_string(filter_key, "");
                                                handled = true;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                    Event::Mouse(mouse) if settings.is_visible() => {
                        // The settings overlay is modal: route clicks to it (so
                        // tabs are clickable) and swallow the event.
                        let action = settings.handle_mouse(*mouse);
                        run_settings_action(
                            action,
                            &mut layout,
                            &mut notification,
                            &registry_client,
                        );
                        handled = true;
                    }
                    Event::RegistryIndexLoaded(result) => {
                        settings.languages_mut().on_index_loaded(result.clone());
                        handled = true;
                    }
                    Event::GrammarInstalled { name, result } => {
                        match result {
                            Ok(()) => {
                                // Refresh the global grammar registry *before*
                                // the tab recomputes its rows, so the grammar
                                // moves to Installed; this also re-resolves
                                // bookmarks that showed "No grammar".
                                layout.reload_grammars();
                                notification = Some((
                                    format!("Installed the {name} grammar"),
                                    NotificationType::Success,
                                    Instant::now(),
                                ));
                            }
                            Err(e) => {
                                notification = Some((
                                    format!("Installing {name} failed: {e}"),
                                    NotificationType::Error,
                                    Instant::now(),
                                ));
                            }
                        }
                        settings.languages_mut().on_installed(name, result.clone());
                        handled = true;
                    }
                    Event::Resize(width, height) => {
                        state.set_size(*width, *height);
                    }
                    Event::Tick => {
                        if let Some((_, _, shown_at)) = &notification
                            && shown_at.elapsed() >= notification_duration
                        {
                            notification = None;
                        }
                    }
                    _ => {}
                }

                // Either overlay is modal: while one is open, all input is
                // routed to it (above) and withheld from the layout/state.
                let overlay_open = show_keys || settings.is_visible();

                // If not handled by global keys, pass to layout (includes mouse events)
                // Skip when an overlay is shown to keep it modal
                // In input modes (Search/Insert), only pass mouse events to layout
                // so that Esc can be handled by state to exit the mode
                let is_input_mode = matches!(state.mode(), AppMode::Search | AppMode::Insert);
                let is_mouse_event = matches!(event, Event::Mouse(_));
                // Only *user input* is withheld from the layout behind an overlay or
                // in an input mode. Everything else — focus changes and the results
                // of background work (live health, previews, search) — must always
                // reach it: dropping a focus change loses the refresh after an
                // external `codemark auth login`, and dropping a health batch
                // (e.g. the re-check after installing a grammar from Settings)
                // leaves rows showing a stale "No grammar" once the overlay closes.
                let is_user_input = matches!(
                    event,
                    Event::Key(_)
                        | Event::Mouse(_)
                        | Event::Paste(_)
                        | Event::Resize(..)
                        | Event::Tick
                );
                if !handled
                    && (!is_user_input || (!overlay_open && (!is_input_mode || is_mouse_event)))
                {
                    handled = layout.handle_event(&event);
                }
                // On FocusGained the layout re-scanned the grammar cache (above);
                // let the Languages tab pick up an add/remove done from the CLI.
                if matches!(event, Event::FocusGained) {
                    settings.languages_mut().on_grammars_changed();
                }

                // Let state handle the event too (captures keys for Search mode)
                // Skip when an overlay is shown to keep it modal
                // Skip if layout already handled the event (prevents keybinding conflicts)
                if !overlay_open && !handled {
                    state.handle_event(&event);
                }

                // Track mode transitions to manage focus
                let mode_after = state.mode();
                if mode_before != mode_after {
                    match (mode_before, mode_after) {
                        (AppMode::Normal, AppMode::Search) | (AppMode::Normal, AppMode::Insert) => {
                            // Entering filter/input mode
                            layout.enter_filter_mode();
                        }
                        (AppMode::Search, AppMode::Normal) | (AppMode::Insert, AppMode::Normal) => {
                            // A cancelled (or emptied) `/` search must leave the
                            // previews, wherever focus returns.
                            if state.get_string("active_filter_main").unwrap_or("").is_empty() {
                                layout.clear_preview_search();
                            }
                            // Exiting filter/input mode
                            layout.exit_filter_mode();
                        }
                        _ => {}
                    }
                }

                // A tab switch clears that pane's stored filter so it doesn't
                // carry over to the newly active tab (filters are pane-scoped
                // and applied to whichever tab is active).
                for target in layout.take_filter_targets_to_clear() {
                    state.set_string(format!("active_filter_{target}"), "");
                    state.set_string(format!("filter_buffer_{target}"), "");
                    if state.get_string("filter_target") == Some(target) {
                        state.set_string("filter_buffer", "");
                    }
                }

                // Update filter based on the focused panel's active_filter (live updated on each keystroke)
                // When in Search mode, use the filter_target to determine which panel's filter to apply.
                // Otherwise, use the current layout focus.
                let filter_key = if state.mode() == AppMode::Search {
                    // In Search mode, use the filter_target set when entering filter mode
                    let target = state.get_string("filter_target").unwrap_or("panel3");
                    format!("active_filter_{}", target)
                } else {
                    // In Normal mode, use the current layout focus
                    match layout.focus() {
                        crate::browser::FocusArea::ContextPanel => {
                            "active_filter_panel1".to_string()
                        }
                        crate::browser::FocusArea::FiltersPanel => {
                            "active_filter_panel2".to_string()
                        }
                        crate::browser::FocusArea::ContentPanel => {
                            "active_filter_panel3".to_string()
                        }
                        crate::browser::FocusArea::Main => "active_filter_main".to_string(),
                        crate::browser::FocusArea::Search => "active_filter_panel1".to_string(),
                        crate::browser::FocusArea::Filter => "active_filter_panel3".to_string(),
                    }
                };
                let query = state.get_string(&filter_key).unwrap_or("");
                layout.apply_filter(query);

                // Handle external commands (e.g. Open in Editor)
                if let Some(cmd) = layout.take_pending_command() {
                    tracing::info!(
                        target: "codemark::shell",
                        program = %cmd.program,
                        args = ?cmd.args,
                        cwd = ?cmd.cwd,
                        wait = cmd.should_wait,
                        "spawning external command"
                    );

                    if cmd.should_wait {
                        // Terminal editor: lend it the terminal, then come
                        // back to the dashboard where the user left it.
                        match run_terminal_program(
                            &cmd,
                            &mut terminal,
                            &input_gate,
                            bracketed_paste,
                        )
                        .await?
                        {
                            Ok(status) if status.success() => {}
                            Ok(status) => {
                                let code = status
                                    .code()
                                    .map_or_else(|| status.to_string(), |c| c.to_string());
                                tracing::warn!(target: "codemark::shell", %code, "editor exited with non-zero status");
                                notification = Some((
                                    format!("Editor exited with status {code}"),
                                    NotificationType::Error,
                                    Instant::now(),
                                ));
                            }
                            Err(e) => {
                                tracing::error!(target: "codemark::shell", error = %e, "failed to run editor");
                                notification = Some((
                                    format!("Failed to run editor: {e}"),
                                    NotificationType::Error,
                                    Instant::now(),
                                ));
                            }
                        }
                        // The file may have been edited: reload like a return
                        // to the terminal does, so the preview and the
                        // bookmarks' locations reflect what's on disk now.
                        let _ = layout.event_sender().send(Event::FocusGained);
                    } else {
                        // GUI editor: spawn in background
                        // Detach stdio: the TUI owns the terminal, so anything the
                        // program prints would be drawn over the dashboard.
                        let status = external_command(&cmd)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn();

                        if let Err(e) = status {
                            tracing::error!(target: "codemark::shell", error = %e, "failed to spawn editor");
                            notification = Some((
                                format!("Failed to spawn editor: {}", e),
                                NotificationType::Error,
                                Instant::now(),
                            ));
                        }
                    }
                }

                // Handle heal notifications
                if let Some(heal_notif) = layout.take_pending_notification() {
                    notification = Some((
                        heal_notif.message,
                        if heal_notif.success {
                            NotificationType::Info
                        } else {
                            NotificationType::Error
                        },
                        Instant::now(),
                    ));
                }
            }
        } else {
            // Event channel closed, quit the app
            state.quit();
        }
    }

    Ok(None)
}

/// A [`std::process::Command`] for `cmd`: its program, args, and working dir.
fn external_command(cmd: &crate::browser::ExternalCommand) -> std::process::Command {
    let mut command = std::process::Command::new(&cmd.program);
    command.args(&cmd.args);
    if let Some(cwd) = &cmd.cwd {
        command.current_dir(cwd);
    }
    command
}

/// Run `cmd` (a terminal editor) in the foreground and take the terminal back
/// when it exits.
///
/// The TUI steps aside for the program: the terminal reader is paused so it
/// doesn't steal the program's keystrokes, the terminal leaves raw mode and
/// the alternate screen, and SIGINT/SIGQUIT are caught (as `system(3)` does)
/// so a Ctrl+C meant for the program can't kill the dashboard. Afterwards the
/// screen is set up again and fully repainted.
///
/// The outer `Result` is a failure to restore the terminal (fatal); the inner
/// one is the program's outcome.
async fn run_terminal_program(
    cmd: &crate::browser::ExternalCommand,
    terminal: &mut Terminal<crate::quiet_backend::QuietBackend<CrosstermBackend<io::Stdout>>>,
    input_gate: &std::sync::Arc<crate::event::InputGate>,
    bracketed_paste: bool,
) -> Result<io::Result<std::process::ExitStatus>> {
    let paused = input_gate.pause();
    restore_terminal();

    // Catching a signal (unlike ignoring it) is reset by exec, so the program
    // still gets the default handling. Tokio keeps the handler installed once
    // registered; outside this window the terminal is in raw mode, where
    // Ctrl+C is a key press rather than a signal.
    #[cfg(unix)]
    let _signals = {
        use tokio::signal::unix::{SignalKind, signal};
        (signal(SignalKind::interrupt()), signal(SignalKind::quit()))
    };
    #[cfg(windows)]
    let _signals = tokio::signal::windows::ctrl_c();

    let status = tokio::process::Command::from(external_command(cmd)).status().await;
    tracing::info!(target: "codemark::shell", program = %cmd.program, status = ?status, "terminal program exited");

    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, EnableFocusChange)?;
    // `restore_terminal` switched bracketed paste off (and the program may have
    // too): without it pastes arrive as key presses and trigger shortcuts.
    if bracketed_paste {
        execute!(io::stdout(), EnableBracketedPaste)?;
    }
    // The program moved and showed the cursor behind the backend's back, and
    // the screen no longer matches the last frame: forget both so the next
    // draw repaints everything.
    terminal.backend_mut().inner_mut();
    terminal.hide_cursor()?;
    terminal.clear()?;
    drop(paused);
    Ok(status)
}

/// Carry out what the settings overlay asked for.
///
/// Registry work runs on a blocking-pool thread (the install does synchronous
/// file I/O and compiles the grammar to validate it) and reports back through
/// an [`Event`], so the UI never stalls on the network.
fn run_settings_action(
    action: crate::settings::SettingsAction,
    layout: &mut BrowserLayout,
    notification: &mut Option<(String, NotificationType, Instant)>,
    registry_client: &Result<codemark_core::grammar::registry_source::RegistryClient, String>,
) {
    use crate::settings::SettingsAction;
    match action {
        SettingsAction::ThemeChanged => {
            // Re-highlight existing previews with the newly applied theme (the
            // chrome updates automatically on the next render).
            layout.reapply_preview_theme();
        }
        SettingsAction::Notify(msg) => {
            *notification = Some((msg, NotificationType::Error, Instant::now()));
        }
        SettingsAction::FetchRegistry { refresh } => {
            let events = layout.event_sender();
            let client = registry_client.clone();
            tracing::debug!(target: "codemark::http", refresh, "fetching grammar registry index for the Languages tab");
            tokio::task::spawn_blocking(move || {
                let result = match client {
                    Ok(client) => tokio::runtime::Handle::current()
                        .block_on(client.fetch_index(refresh))
                        .map_err(|e| e.to_string()),
                    Err(e) => Err(e),
                };
                let _ = events.send(Event::RegistryIndexLoaded(result));
            });
        }
        SettingsAction::InstallGrammar(name) => {
            let events = layout.event_sender();
            let client = registry_client.clone();
            tracing::info!(target: "codemark::languages", language = %name, "installing grammar from the Languages tab");
            tokio::task::spawn_blocking(move || {
                let result = match client {
                    Ok(client) => tokio::runtime::Handle::current()
                        .block_on(codemark_core::grammar::install_from_registry_download(
                            &name,
                            codemark_core::grammar::InstallOverrides::default(),
                            &client,
                            false,
                        ))
                        .map_err(|e| e.to_string())
                        .and_then(|outcome| {
                            // Files written but unusable: don't report it as installed.
                            if outcome.runtime_enabled {
                                Ok(())
                            } else {
                                Err("saved, but this build of codemark can't load WASM grammars \
                                     (built without the `wasm` feature)"
                                    .to_string())
                            }
                        }),
                    Err(e) => Err(e),
                };
                if let Err(e) = &result {
                    tracing::warn!(target: "codemark::languages", language = %name, error = %e, "grammar install failed");
                }
                let _ = events.send(Event::GrammarInstalled { name, result });
            });
        }
        SettingsAction::OpenExternal(cmd) => {
            layout.set_pending_command(cmd);
        }
        SettingsAction::Handled | SettingsAction::Unhandled => {}
    }
}

/// Restore terminal state.
fn restore_terminal() {
    let _ = disable_raw_mode();
    // Bracketed paste goes too: a program run afterwards (a shell, an editor)
    // that doesn't expect it would see the paste markers as stray input.
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste
    );
}

/// Whether `event` is the Ctrl+C key press (the universal quit).
fn is_ctrl_c(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.code == event::KeyCode::Char('c')
                && key.modifiers.contains(event::KeyModifiers::CONTROL)
    )
}

/// Drop focus changes that a later focus change supersedes.
///
/// Flipping tabs while the UI is busy queues a `FocusLost`/`FocusGained` pair
/// per switch. Within a run of focus changes only the last one matters: a
/// trailing `FocusGained` reloads once, and a trailing `FocusLost` means the
/// user is away again, so the reload waits for the next return.
///
/// User input ends a run. A `FocusGained` followed by a key press is kept, so
/// its reload (which prunes rows deleted while unfocused) runs before the key
/// acts on those rows.
fn coalesce_focus_events(events: &mut Vec<Event>) {
    let is_focus = |e: &Event| matches!(e, Event::FocusGained | Event::FocusLost);
    let is_input = |e: &Event| matches!(e, Event::Key(_) | Event::Mouse(_) | Event::Paste(_));
    // Walk backwards: a focus change is superseded when another one follows it
    // with no user input in between.
    let mut superseded = vec![false; events.len()];
    let mut later_focus = false;
    for (i, event) in events.iter().enumerate().rev() {
        if is_focus(event) {
            superseded[i] = later_focus;
            later_focus = true;
        } else if is_input(event) {
            later_focus = false;
        }
    }
    let mut index = 0;
    events.retain(|_| {
        let keep = !superseded[index];
        index += 1;
        keep
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn names(events: &[Event]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match e {
                Event::FocusGained => "gained",
                Event::FocusLost => "lost",
                Event::Tick => "tick",
                Event::Key(_) => "key",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn repeated_tab_switches_collapse_to_the_final_focus_state() {
        let mut events = vec![
            Event::FocusLost,
            Event::FocusGained,
            Event::Tick,
            Event::FocusLost,
            key(KeyCode::Char('j'), KeyModifiers::NONE),
            Event::FocusGained,
        ];
        coalesce_focus_events(&mut events);
        // The key press splits the runs: [lost, gained, tick, lost] → lost,
        // then [gained] → gained.
        assert_eq!(names(&events), ["tick", "lost", "key", "gained"]);

        let mut flips = vec![
            Event::FocusLost,
            Event::FocusGained,
            Event::Tick,
            Event::FocusLost,
            Event::FocusGained,
        ];
        coalesce_focus_events(&mut flips);
        assert_eq!(names(&flips), ["tick", "gained"]);

        // A reload followed by input keeps its reload, so the key sees fresh rows.
        let mut acted =
            vec![Event::FocusGained, key(KeyCode::Enter, KeyModifiers::NONE), Event::FocusLost];
        coalesce_focus_events(&mut acted);
        assert_eq!(names(&acted), ["gained", "key", "lost"]);

        let mut away = vec![Event::FocusGained, Event::Tick, Event::FocusLost];
        coalesce_focus_events(&mut away);
        assert_eq!(names(&away), ["tick", "lost"]);

        let mut none = vec![Event::Tick];
        coalesce_focus_events(&mut none);
        assert_eq!(names(&none), ["tick"]);
    }

    #[test]
    fn ctrl_c_is_recognised_but_plain_c_is_not() {
        assert!(is_ctrl_c(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!is_ctrl_c(&key(KeyCode::Char('c'), KeyModifiers::NONE)));
        assert!(!is_ctrl_c(&Event::FocusGained));
    }

    #[test]
    fn open_external_settings_action_queues_pending_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let codemark_dir = dir.path().join(".codemark");
        std::fs::create_dir_all(&codemark_dir).expect("create .codemark");
        let db = codemark_core::storage::db::Database::open(&codemark_dir.join("codemark.db"))
            .expect("open db");
        let handler =
            crate::event::EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        let mut layout = BrowserLayout::new(db, handler);
        let mut notification = None;
        let client: Result<codemark_core::grammar::registry_source::RegistryClient, String> =
            Err("unused".to_string());

        let expected = crate::browser::ExternalCommand {
            program: "nvim".to_string(),
            args: vec!["/tmp/config.toml".to_string()],
            should_wait: true,
            cwd: None,
        };
        run_settings_action(
            crate::settings::SettingsAction::OpenExternal(expected.clone()),
            &mut layout,
            &mut notification,
            &client,
        );

        assert_eq!(layout.take_pending_command(), Some(expected));
        assert!(notification.is_none());
    }
}
