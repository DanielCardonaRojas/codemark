//! Event handling for the TUI.
//!
//! This module provides types and utilities for handling terminal events
//! including keyboard input, mouse events, and terminal resize events.

use codemark_core::engine::bookmark::{Bookmark, Collection};
use ratatui::crossterm::event::{Event as CrosstermEvent, KeyEvent, MouseEvent};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// A bookmark search hit tagged with the repo it came from.
///
/// Search fans out across every checked repo (`RepoWorkspace::dbs()`); tagging
/// each hit with its repo (display name + root) lets the UI render the repo on
/// the row and route selection/preview/health back to the owning db. In
/// single-repo mode every hit carries the one focused repo, so behavior is
/// identical to the pre-fan-out payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkHit {
    /// Display name of the owning repo (last path component of `repo_root`).
    pub repo_name: String,
    /// Root of the owning repo (as carried on `PanelItem::repo_root()`), used to
    /// resolve the db and key live health via `(repo_root, id)`.
    pub repo_root: String,
    /// The matched bookmark.
    pub bookmark: Bookmark,
}

/// A collection search hit tagged with the repo it came from, carrying the
/// collection's bookmark count. See [`BookmarkHit`] for the tagging rationale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionHit {
    /// Display name of the owning repo (last path component of `repo_root`).
    pub repo_name: String,
    /// Root of the owning repo (as carried on `PanelItem::repo_root()`).
    pub repo_root: String,
    /// The matched collection.
    pub collection: Collection,
    /// Number of bookmarks in the collection (rendered as the step count).
    pub count: usize,
}

/// Events that can be handled by the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A key press event.
    Key(KeyEvent),
    /// A mouse event.
    Mouse(MouseEvent),
    /// A terminal resize event.
    Resize(u16, u16),
    /// A tick event (used for periodic updates).
    Tick,
    /// A focus gained event.
    FocusGained,
    /// A focus lost event.
    FocusLost,
    /// A paste event (clipboard content).
    Paste(String),
    /// Search results returned from background task. Each hit is tagged with the
    /// repo it came from so multi-repo (fan-out) results resolve/preview/health
    /// per repo; single-repo results all carry the one focused repo.
    SearchResults { request_id: u64, hits: Vec<BookmarkHit> },
    /// Collection search results returned from background task. Each hit carries
    /// its owning repo and the collection's bookmark count.
    CollectionSearchResults { request_id: u64, hits: Vec<CollectionHit> },
    /// Search failed with an error message.
    SearchError { request_id: u64, msg: String },
    /// Heal operation completed with a notification message.
    HealComplete(String, bool), // (message, success)
    /// Sync operation (push/pull) completed with a notification message.
    SyncComplete(String, bool), // (message, success)
    /// A collection copy/move plan finished on a background task.
    TransferPlanned(Box<crate::browser::TransferPlanned>),
    /// Search embeddings were rebuilt after a tag edit, so an active
    /// semantic search should run again against the new vectors.
    EmbeddingsRefreshed,
    /// A remote tour pull task finished (success or failure), carrying the tour
    /// id so the in-flight guard can release it. Decoupled from the global
    /// spinner sweep so overlapping pulls of *different* tours each release
    /// independently.
    TourPullFinished(String),
    /// The grammar registry index finished loading for the settings
    /// overlay's Languages tab. `Err` carries a displayable message: there was
    /// no index at all, not even a cached one.
    RegistryIndexLoaded(Result<codemark_core::grammar::registry_source::RegistryIndex, String>),
    /// A grammar install requested from the Languages tab finished. `name` is
    /// the registry name that was requested; `Err` carries a displayable message.
    GrammarInstalled { name: String, result: Result<(), String> },
    /// Remote tours listing completed (tours, repos scope used for the request —
    /// the comma-joined `owner/name` set, for discarding stale responses).
    RemoteToursLoaded(Vec<codemark_core::sync::RemoteTourSummary>, Option<String>),
    /// Remote tours listing failed.
    RemoteToursFetchError(String),
    /// Background live health resolution results for bookmark list dots.
    /// Each entry is (bookmark_id, health). `generation` is the health epoch
    /// the task was spawned in; a batch from a stale epoch (e.g. computed before a
    /// grammar refresh on `FocusGained`) is dropped rather than applied.
    /// `repo_root` tags the batch with the repo it was computed for, so the
    /// handler keys the cache by `(repo_root, id)` and two checked repos holding
    /// the same id don't cross-contaminate each other's dot.
    ///
    /// Carries the resolved [`HealthStatus`] rather than a
    /// `LiveUIStatus` so a failure that never ran the query (no grammar
    /// installed) stays distinguishable from a genuinely broken bookmark;
    /// `LiveUIStatus` has no variant for it, and collapsing to `Broken` here
    /// let this batch overwrite a preview's "No grammar" with red "Unmatched".
    ///
    /// Each entry also records the [`Checkout`] the worker read the bookmark
    /// from, so the handler only mirrors a dot into an open step read from
    /// the same checkout. Recomputing it on the UI thread could disagree with
    /// the worker's fresh worktree list.
    ///
    /// [`HealthStatus`]: crate::component::HealthStatus
    /// [`Checkout`]: codemark_core::git::checkout::Checkout
    LiveHealthBatch {
        generation: u64,
        repo_root: Option<String>,
        batch:
            Vec<(String, crate::component::HealthStatus, codemark_core::git::checkout::Checkout)>,
    },
    /// Background worst-case live health for a batch of collections, so
    /// collection dots and the overview label reflect the worst bookmark status
    /// rather than the stale persisted snapshot. Each entry is (collection_id,
    /// worst live status across the collection's non-archived bookmarks, or
    /// `NotCheckedOut` when no step resolves because the files are only on a
    /// branch no worktree has checked out; when some steps do resolve, the
    /// missing ones count as `Broken`).
    /// `None` means the collection has no live bookmarks (empty or all-archived):
    /// the handler clears any cached value and shows Unknown so a previously
    /// cached status doesn't linger. `generation` is the health epoch; a batch
    /// from a stale epoch (e.g. computed before a grammar refresh on
    /// `FocusGained`) is dropped rather than applied. `repo_root` tags the batch
    /// with the repo it was computed for, so the handler keys the cache by
    /// `(repo_root, id)` and two checked repos holding the same collection id
    /// don't cross-contaminate each other's dot.
    CollectionHealthBatch {
        generation: u64,
        repo_root: Option<String>,
        batch: Vec<(String, Option<crate::component::HealthStatus>)>,
    },
    /// A bookmark preview finished resolving on a background task.
    /// `request_id` guards against applying stale results after the selection moved.
    PreviewReady {
        /// Monotonic id of the preview request this result answers.
        request_id: u64,
        /// The previewed bookmark's owning repo tag (None → focused repo), so the
        /// right pane records the right db as active — a later refresh/action then
        /// resolves against the correct repo under multi-select.
        repo_root: Option<String>,
        /// Fully-computed preview, boxed to keep the enum small.
        payload: Box<crate::browser::PreviewPayload>,
    },
    /// A bookmark preview failed to resolve live (broken/missing); the UI falls
    /// back to the persisted resolution on the main thread.
    PreviewFailed {
        /// Monotonic id of the preview request this result answers.
        request_id: u64,
        /// Bookmark that failed to resolve.
        bookmark_id: String,
        /// The failed bookmark's owning repo tag (None → focused repo), so the
        /// persisted-snapshot fallback loads from the right db under multi-select.
        repo_root: Option<String>,
        /// Health to show for the failure, classified by
        /// [`HealthStatus::from_resolution_error`]. Carried as the health rather
        /// than a bool because a missing grammar is a third case ("No grammar")
        /// that neither Unmatched nor Error describes.
        ///
        /// [`HealthStatus::from_resolution_error`]: crate::component::HealthStatus::from_resolution_error
        health: crate::component::HealthStatus,
    },
    /// The Info/Details/Comments markdown for a collection step finished
    /// rendering on a background task. The code pane is updated inline on
    /// navigation; this carries only the expensive markdown so paging never
    /// blocks on git-ancestry projection + handlebars rendering.
    StepPreviewReady {
        /// Monotonic id of the render this result answers. Applied only if it
        /// still matches the right pane's current step-preview request, so an
        /// older render for the same bookmark can't overwrite a newer one after
        /// a reload or rapid re-navigation.
        request_id: u64,
        /// Bookmark the markdown was rendered for. A cheap secondary guard so a
        /// result for a step the user has already paged past is dropped.
        bookmark_id: String,
        /// Rendered Info/Details/Comments markdown, boxed to keep the enum small.
        markdown: Box<crate::browser::StepPreviewMarkdown>,
    },
    /// Live resolution for an open collection's steps finished (or partially
    /// finished) on a background task. Entering a collection renders its steps
    /// immediately from cheap persisted data; these updates then correct each
    /// step's location + health by index. `generation` is matched against the
    /// right pane's current collection generation so a batch from a
    /// previously-open collection is dropped.
    CollectionStepsResolved {
        /// Generation of the collection load this batch answers.
        generation: u64,
        /// Per-step location + health updates, keyed by index into `steps_data`.
        updates: Vec<crate::browser::StepLiveUpdate>,
    },
    /// Bookmark creation mode finished listing the checked repos' tracked
    /// files. `generation` is matched against the finder's, so a listing for
    /// an earlier set of checked repos (or an earlier visit) is dropped.
    FinderIndexed {
        /// Generation of the listing this result answers.
        generation: u64,
        /// Every tracked file, across the checked repos.
        rows: Vec<crate::browser::FinderRow>,
    },
    /// A file picked in bookmark creation mode was read for the preview.
    /// `request_id` drops a read the selection has since moved past.
    FilePreviewReady {
        /// Id of the preview request this result answers.
        request_id: u64,
        /// What was read, boxed to keep the enum small.
        file: Box<crate::browser::FinderFile>,
    },
}

impl Event {
    /// Check if this event should trigger a quit.
    pub fn is_quit(&self) -> bool {
        matches!(
            self,
            Event::Key(key) if key.code == ratatui::crossterm::event::KeyCode::Char('q')
                || key.code == ratatui::crossterm::event::KeyCode::Char('c')
                    && key.modifiers.contains(ratatui::crossterm::event::KeyModifiers::CONTROL)
        )
    }

    /// Check if this is a navigation event (up/down/left/right).
    pub fn is_navigation(&self) -> bool {
        matches!(
            self,
            Event::Key(key) if matches!(
                key.code,
                ratatui::crossterm::event::KeyCode::Up
                    | ratatui::crossterm::event::KeyCode::Down
                    | ratatui::crossterm::event::KeyCode::Left
                    | ratatui::crossterm::event::KeyCode::Right
                    | ratatui::crossterm::event::KeyCode::Char('j')
                    | ratatui::crossterm::event::KeyCode::Char('k')
                    | ratatui::crossterm::event::KeyCode::Char('h')
                    | ratatui::crossterm::event::KeyCode::Char('l')
            )
        )
    }

    /// Convert a crossterm event to our Event type.
    fn from_crossterm(event: CrosstermEvent) -> Option<Self> {
        match event {
            CrosstermEvent::Key(key) => Some(Event::Key(key)),
            CrosstermEvent::Mouse(mouse) => Some(Event::Mouse(mouse)),
            CrosstermEvent::Resize(width, height) => Some(Event::Resize(width, height)),
            CrosstermEvent::FocusGained => Some(Event::FocusGained),
            CrosstermEvent::FocusLost => Some(Event::FocusLost),
            CrosstermEvent::Paste(s) => Some(Event::Paste(s)),
        }
    }
}

/// Configuration for the event handler.
#[derive(Debug, Clone)]
pub struct EventHandlerConfig {
    /// The tick rate for generating Tick events.
    pub tick_rate: Duration,
    /// Whether to enable mouse events.
    pub enable_mouse: bool,
    /// Whether to enable paste events.
    pub enable_paste: bool,
    /// The channel capacity for events.
    pub channel_capacity: usize,
}

impl Default for EventHandlerConfig {
    fn default() -> Self {
        Self {
            tick_rate: Duration::from_millis(250),
            enable_mouse: true,
            enable_paste: true,
            channel_capacity: 1000,
        }
    }
}

impl EventHandlerConfig {
    /// Create a new event handler config.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the tick rate.
    pub fn tick_rate(mut self, tick_rate: Duration) -> Self {
        self.tick_rate = tick_rate;
        self
    }

    /// Enable or disable mouse events.
    pub fn enable_mouse(mut self, enable: bool) -> Self {
        self.enable_mouse = enable;
        self
    }

    /// Enable or disable paste events.
    pub fn enable_paste(mut self, enable: bool) -> Self {
        self.enable_paste = enable;
        self
    }

    /// Set the channel capacity.
    pub fn channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = capacity;
        self
    }
}

/// A handle to the event handler that can be cloned across threads.
#[derive(Debug)]
pub struct EventHandler {
    _tx: Arc<mpsc::UnboundedSender<Event>>,
    /// Lets the UI stop the terminal reader while a child program owns the
    /// terminal (see [`InputGate`]).
    input_gate: Arc<InputGate>,
    /// Whether bracketed paste was turned on, so it can be turned back on
    /// after a child program (which may switch it off) exits.
    bracketed_paste: bool,
    // Optional receiver for EventHandler::new() users
    // Using Arc<Mutex<>> to allow cloning while preserving receiver access
    rx: Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Event>>>>,
}

// Clone implementation - the cloned handle shares the sender but not the receiver
// (only the original EventHandler created via new() can receive events)
impl Clone for EventHandler {
    fn clone(&self) -> Self {
        Self {
            _tx: Arc::clone(&self._tx),
            input_gate: Arc::clone(&self.input_gate),
            bracketed_paste: self.bracketed_paste,
            rx: None, // Clones don't get the receiver
        }
    }
}

impl EventHandler {
    /// Create a new event handler.
    pub fn new(config: EventHandlerConfig) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();

        // Enable mouse events if configured
        if config.enable_mouse {
            crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;
        }

        Ok(Self {
            _tx: Arc::new(tx),
            input_gate: Arc::new(InputGate::default()),
            bracketed_paste: false,
            rx: Some(Arc::new(tokio::sync::Mutex::new(rx))),
        })
    }

    /// Get the next event.
    ///
    /// This method is async and will wait until an event is available.
    /// Note: Only works on the original EventHandler created via new(),
    /// not on clones. For better control, use EventHandler::with_receiver().
    pub async fn next(&self) -> anyhow::Result<Event> {
        if let Some(rx) = &self.rx {
            rx.lock().await.recv().await.ok_or_else(|| anyhow::anyhow!("Event channel closed"))
        } else {
            Err(anyhow::anyhow!(
                "Cannot receive events on cloned EventHandler. Use EventHandler::with_receiver() instead."
            ))
        }
    }

    /// Create a new event handler and return a receiver.
    pub fn with_receiver(
        config: EventHandlerConfig,
    ) -> anyhow::Result<(mpsc::Receiver<Event>, Self)> {
        let (tx, rx) = mpsc::channel(config.channel_capacity);

        // Enable mouse events if configured
        if config.enable_mouse {
            crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;
        }

        // Enable paste events if configured
        if config.enable_paste {
            crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste)?;
        }

        // Create an unbounded channel for custom events that we can send from anywhere
        let (unbounded_tx, mut unbounded_rx) = mpsc::unbounded_channel();

        // Spawn the event loop task. Terminal input goes through the unbounded
        // channel so the reader never waits for room (see `event_loop_with_sender`);
        // only ticks go straight to the bounded channel, and are dropped when full.
        let input_gate = Arc::new(InputGate::default());
        tokio::spawn(event_loop_with_sender(
            config.tick_rate,
            tx.clone(),
            unbounded_tx.clone(),
            Arc::clone(&input_gate),
        ));

        // Forward unbounded events to the main channel
        let tx_clone = tx.clone();
        tokio::spawn(async move {
            while let Some(event) = unbounded_rx.recv().await {
                if tx_clone.send(event).await.is_err() {
                    break;
                }
            }
        });

        let handler = Self {
            _tx: Arc::new(unbounded_tx),
            input_gate,
            bracketed_paste: config.enable_paste,
            rx: None,
        };

        Ok((rx, handler))
    }

    /// The gate that pauses the terminal reader (see [`InputGate`]).
    pub fn input_gate(&self) -> Arc<InputGate> {
        Arc::clone(&self.input_gate)
    }

    /// Whether this handler turned on bracketed paste.
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// Send a custom event.
    pub fn send(&self, event: Event) -> anyhow::Result<()> {
        self._tx.send(event).map_err(|e| anyhow::anyhow!("Failed to send event: {}", e))
    }
}

/// How long a paused reader sleeps between checks of the gate.
const PAUSED_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Stops the terminal reader while a child program (a terminal editor) owns
/// the terminal.
///
/// The reader polls stdin every tick. Left running while the editor runs, it
/// would race the editor for keystrokes and swallow some of them.
/// [`InputGate::pause`] returns once no read is in flight, and the reader
/// stays off the terminal until the returned guard is dropped.
#[derive(Debug, Default)]
pub struct InputGate {
    paused: AtomicBool,
    /// Held by the reader for each poll/read.
    reading: Mutex<()>,
}

impl InputGate {
    /// Stop reading the terminal until the guard is dropped.
    ///
    /// Blocks for at most one reader poll (one tick).
    pub fn pause(self: &Arc<Self>) -> InputPaused {
        self.paused.store(true, Ordering::SeqCst);
        // Any read that started before the flag was set finishes before this
        // lock is granted; every later one sees the flag and backs off.
        drop(self.reading.lock().unwrap_or_else(|e| e.into_inner()));
        tracing::debug!(target: "codemark::shell", "terminal reader paused");
        InputPaused { gate: Arc::clone(self) }
    }

    /// Whether the reader is paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

/// Resumes the terminal reader when dropped (see [`InputGate::pause`]).
#[derive(Debug)]
#[must_use = "the reader resumes as soon as this guard is dropped"]
pub struct InputPaused {
    gate: Arc<InputGate>,
}

impl Drop for InputPaused {
    fn drop(&mut self) {
        self.gate.paused.store(false, Ordering::SeqCst);
        tracing::debug!(target: "codemark::shell", "terminal reader resumed");
    }
}

/// Event loop that reads the terminal and sends to the UI.
///
/// Input events go to `input_tx`, which is unbounded, so this loop keeps
/// reading the terminal however far behind the UI falls. If it waited for room
/// in the bounded channel instead, a UI stalled on a terminal that stopped
/// reading our output (a hidden tab) would stop us reading its input too, and
/// once the terminal blocked writing that input neither side could move again.
/// The backlog stays small: it is only what the user actually typed or moved.
/// Ticks carry no data and go to the bounded `tx`, dropped when it is full.
async fn event_loop_with_sender(
    tick_rate: Duration,
    tx: mpsc::Sender<Event>,
    input_tx: mpsc::UnboundedSender<Event>,
    input_gate: Arc<InputGate>,
) {
    // Move blocking crossterm operations to a dedicated thread using spawn_blocking
    // This prevents blocking the async executor threads with terminal I/O
    let tx = std::sync::Arc::new(tx);
    let mut last_tick = std::time::Instant::now();

    loop {
        let timeout =
            tick_rate.checked_sub(last_tick.elapsed()).unwrap_or_else(|| Duration::from_secs(0));

        // Run the blocking crossterm poll/read in a separate thread
        let gate = Arc::clone(&input_gate);
        let poll_result = tokio::task::spawn_blocking(move || {
            // Held across the poll/read so `InputGate::pause` can wait out a
            // read already in flight.
            let _reading = gate.reading.lock().unwrap_or_else(|e| e.into_inner());
            if gate.paused.load(Ordering::SeqCst) {
                // A child program owns the terminal: leave its input alone.
                drop(_reading);
                std::thread::sleep(timeout.max(PAUSED_POLL_INTERVAL));
                return None;
            }
            // crossterm::event::poll and crossterm::event::read are blocking calls
            if crossterm::event::poll(timeout).unwrap_or(false) {
                match crossterm::event::read().ok() {
                    // Windows reports Press and Release for every key; act on Press only.
                    Some(crossterm::event::Event::Key(key))
                        if key.kind != crossterm::event::KeyEventKind::Press =>
                    {
                        None
                    }
                    other => other,
                }
            } else {
                None
            }
        })
        .await;

        match poll_result {
            Ok(Some(crossterm_event)) => {
                if let Some(event) = Event::from_crossterm(crossterm_event)
                    && input_tx.send(event).is_err()
                {
                    // Channel closed, exit the loop
                    return;
                }
                // Also send tick if the tick interval has elapsed, even when
                // input events are arriving (e.g. mouse events from mouse capture
                // can starve tick generation otherwise).
                if last_tick.elapsed() >= tick_rate {
                    if !send_tick(&tx) {
                        return;
                    }
                    last_tick = std::time::Instant::now();
                }
            }
            Ok(None) => {
                // Timeout occurred, send tick event if needed
                if last_tick.elapsed() >= tick_rate {
                    if !send_tick(&tx) {
                        // Channel closed, exit the loop
                        return;
                    }
                    last_tick = std::time::Instant::now();
                }
            }
            Err(_) => {
                // Spawn blocking task failed or was cancelled
                if !send_tick(&tx) {
                    return;
                }
                last_tick = std::time::Instant::now();
            }
        }
    }
}

/// Queue a tick without waiting for room. Returns `false` once the channel is
/// closed.
///
/// A tick carries no data, so when the UI loop is stalled (e.g. blocked writing
/// to a terminal that stopped reading) and the channel is full, the tick is
/// dropped. Waiting instead would park the reader, so it stopped reading the
/// terminal.
fn send_tick(tx: &mpsc::Sender<Event>) -> bool {
    match tx.try_send(Event::Tick) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::trace!(target: "codemark::ui", "event channel full; dropping tick");
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// A helper struct for event handling that provides common patterns.
#[derive(Debug)]
pub struct EventStream {
    receiver: mpsc::Receiver<Event>,
}

impl EventStream {
    /// Create a new event stream.
    pub fn new(config: EventHandlerConfig) -> anyhow::Result<Self> {
        let (receiver, _) = EventHandler::with_receiver(config)?;
        Ok(Self { receiver })
    }

    /// Create a new event stream and return the receiver directly.
    pub fn receiver(config: EventHandlerConfig) -> anyhow::Result<mpsc::Receiver<Event>> {
        let (receiver, _) = EventHandler::with_receiver(config)?;
        Ok(receiver)
    }

    /// Get the next event.
    pub async fn next(&mut self) -> Option<Event> {
        self.receiver.recv().await
    }

    /// Try to get the next event without blocking.
    pub fn try_next(&mut self) -> Option<Event> {
        self.receiver.try_recv().ok()
    }
}

/// Key bindings for common actions.
#[derive(Debug, Clone)]
pub struct KeyBindings {
    /// Quit key (default: 'q')
    pub quit: Vec<KeyCode>,
    /// Navigate up key (default: 'k' or Up)
    pub up: Vec<KeyCode>,
    /// Navigate down key (default: 'j' or Down)
    pub down: Vec<KeyCode>,
    /// Navigate left key (default: 'h' or Left)
    pub left: Vec<KeyCode>,
    /// Navigate right key (default: 'l' or Right)
    pub right: Vec<KeyCode>,
    /// Confirm/Select key (default: Enter)
    pub confirm: Vec<KeyCode>,
    /// Cancel key (default: Esc)
    pub cancel: Vec<KeyCode>,
}

// Re-export for convenience
pub use ratatui::crossterm::event::KeyCode;

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            quit: vec![KeyCode::Char('q')],
            up: vec![KeyCode::Char('k'), KeyCode::Up],
            down: vec![KeyCode::Char('j'), KeyCode::Down],
            left: vec![KeyCode::Char('h'), KeyCode::Left],
            right: vec![KeyCode::Char('l'), KeyCode::Right],
            confirm: vec![KeyCode::Enter],
            cancel: vec![KeyCode::Esc],
        }
    }
}

impl KeyBindings {
    /// Create new key bindings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Check if a key event matches a specific action.
    pub fn matches(&self, key: &KeyEvent, action: KeyAction) -> bool {
        let codes = match action {
            KeyAction::Quit => &self.quit,
            KeyAction::Up => &self.up,
            KeyAction::Down => &self.down,
            KeyAction::Left => &self.left,
            KeyAction::Right => &self.right,
            KeyAction::Confirm => &self.confirm,
            KeyAction::Cancel => &self.cancel,
        };

        codes.contains(&key.code)
    }
}

/// An action that can be triggered by a key binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Quit,
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_is_quit() {
        let q_event = Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert!(q_event.is_quit());

        let c_event = Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            ratatui::crossterm::event::KeyModifiers::CONTROL,
        ));
        assert!(c_event.is_quit());
    }

    #[test]
    fn test_event_is_navigation() {
        let up_event =
            Event::Key(KeyEvent::new(KeyCode::Up, ratatui::crossterm::event::KeyModifiers::NONE));
        assert!(up_event.is_navigation());

        let k_event = Event::Key(KeyEvent::new(
            KeyCode::Char('k'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert!(k_event.is_navigation());

        let q_event = Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert!(!q_event.is_navigation());
    }

    #[test]
    fn test_key_bindings_default() {
        let bindings = KeyBindings::default();

        let up_key = KeyEvent::new(KeyCode::Up, ratatui::crossterm::event::KeyModifiers::NONE);
        let k_key =
            KeyEvent::new(KeyCode::Char('k'), ratatui::crossterm::event::KeyModifiers::NONE);

        assert!(bindings.matches(&up_key, KeyAction::Up));
        assert!(bindings.matches(&k_key, KeyAction::Up));
    }

    #[test]
    fn test_event_handler_config() {
        let config = EventHandlerConfig::new()
            .tick_rate(Duration::from_millis(100))
            .enable_mouse(false)
            .channel_capacity(500);

        assert_eq!(config.tick_rate, Duration::from_millis(100));
        assert!(!config.enable_mouse);
        assert_eq!(config.channel_capacity, 500);
    }

    #[test]
    fn pausing_waits_for_a_read_in_flight() {
        let gate = Arc::new(InputGate::default());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let reader = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let _reading = gate.reading.lock().unwrap();
                started_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                std::time::Instant::now()
            })
        };
        started_rx.recv().unwrap();
        let paused = gate.pause();
        let paused_at = std::time::Instant::now();
        let read_done_at = reader.join().unwrap();
        assert!(paused_at >= read_done_at, "pause returned while a read was in flight");
        assert!(gate.is_paused());
        drop(paused);
        assert!(!gate.is_paused());
    }

    #[test]
    fn handler_clones_share_one_gate() {
        let handler = EventHandler::new(EventHandlerConfig::default()).unwrap();
        let clone = handler.clone();
        let _paused = handler.input_gate().pause();
        assert!(clone.input_gate().is_paused());
    }
}
