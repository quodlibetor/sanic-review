//! `serve --ui tui`: a read-only summary of tracked PRs, recent activity and
//! the log.
//!
//! It runs on its own thread with its own read-only store connection, and
//! rereads the store on an interval. Its only actions are asking `serve`
//! to rerun a review, to archive or unarchive a PR, to sync with GitHub
//! now and to save the panes' layout, editing the config (its `skip_titles` and manual reviews, or
//! anything in it with the config editor), and opening the dashboard in a
//! browser; nothing in it edits drafts.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use ratatui::{
    DefaultTerminal, Frame, Terminal,
    backend::CrosstermBackend,
    crossterm::{
        event::{
            self, DisableFocusChange, EnableFocusChange, Event, KeyCode, KeyEvent, KeyEventKind,
            KeyModifiers,
        },
        execute,
        terminal::{EnterAlternateScreen, enable_raw_mode},
    },
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph},
};
use sanic_core::{
    clock::{Clock, window_start},
    config::{CheckoutResolver, Keys, Unloadable},
    hold::{ClaudeHold, HeadCheck, Shown},
    label::{clean_title, visible_text},
    manual::ManualReviews,
    pr::PrKey,
    reviewers::REQUEST_CLEARED_LEAD,
    skip::{PrFacts, Skip, SkipRules},
    start::{Coming, ReviewNow, Why},
    state::{PrState, Urgency},
};
use sanic_runner::outputs::{Going, Outputs, Stage};
use sanic_store::{
    Activity, ActivityKind, CallOnRecord, MyPr, OwedReview, QueueEntry, RunCounts, Store,
};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::warn;

pub use self::config::field::guessed_keys;
pub(crate) use self::config::standalone;
pub use self::layout::Sizes;
use self::{
    config::{ConfigEditor, counts::Counter, host::Host},
    ignore::{IgnoreEditor, Outcome},
    layout::Size,
};
use crate::{
    chat, config_edit, front::Front, logging::LogLines, poll::Progress, schedule::DueTimes,
    sync::Syncs,
};

mod calls;
mod config;
mod ignore;
mod layout;
mod queue;

/// How often the store is reread.
const REFRESH: Duration = Duration::from_secs(1);
/// How long to wait for a key before redrawing.
pub(crate) const TICK: Duration = Duration::from_millis(100);
const ACTIVITY_ROWS: u32 = 200;

/// The running UI. Dropping it stops the UI and restores the terminal.
pub struct Tui {
    stop: Arc<AtomicBool>,
    done: oneshot::Receiver<Result<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Tui {
    /// Takes over the terminal. `db` must already be migrated.
    pub fn start(db: &Path, shared: Shared) -> Result<Self> {
        let store = Store::open_read_only(db)?;
        let mut terminal = init_terminal().wrap_err("starting the terminal UI")?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, done) = oneshot::channel();
        let thread = std::thread::Builder::new().name("tui".into()).spawn({
            let stop = Arc::clone(&stop);
            move || {
                let mut app = App::new();
                app.set_sizes(load_layout(&store));
                // In front as it starts: a terminal says nothing of its
                // focus until it changes.
                shared.syncs.tui_active();
                let result = run(&mut terminal, &mut app, &store, &shared, &stop);
                shared.syncs.tui_gone();
                restore();
                let _ = tx.send(result);
            }
        });
        match thread {
            Ok(thread) => Ok(Self {
                stop,
                done,
                thread: Some(thread),
            }),
            Err(err) => {
                restore();
                Err(err).wrap_err("starting the terminal UI thread")
            }
        }
    }

    /// Resolves when the user quits or the UI fails.
    pub async fn closed(&mut self) -> Result<()> {
        (&mut self.done)
            .await
            .unwrap_or_else(|_| Err(eyre!("the terminal UI stopped unexpectedly")))
    }
}

/// Like [`ratatui::try_init`], but a panic on a runtime worker thread
/// leaves the terminal alone: the worker records a panicking review as
/// crashed and `serve` carries on.
pub(crate) fn init_terminal() -> std::io::Result<DefaultTerminal> {
    // Once, however often the terminal is taken: a first run's config
    // editor, then the TUI.
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if matches!(std::thread::current().name(), Some("main" | "tui")) {
                restore();
                previous(info);
            } else {
                // Printing it would corrupt the screen; the log pane shows
                // it, under the span of whatever panicked.
                tracing::error!("{info}");
            }
        }));
    });
    let started = enable_raw_mode()
        .and_then(|()| execute!(std::io::stdout(), EnterAlternateScreen, EnableFocusChange))
        .and_then(|()| Terminal::new(CrosstermBackend::new(std::io::stdout())));
    if started.is_err() {
        restore();
    }
    started
}

/// Gives the terminal back as [`init_terminal`] found it: no focus
/// reports, as [`ratatui::try_restore`] leaves them.
pub(crate) fn restore() {
    // A terminal that never reported focus ignores this too.
    let _ = execute!(std::io::stdout(), DisableFocusChange);
    // Nor `ratatui::restore`, which panics if the terminal is gone.
    let _ = ratatui::try_restore();
}

/// The key pressed within a tick, if any, telling `syncs` what it says of
/// the UI being in front.
fn next_key(syncs: &Syncs) -> Result<Option<KeyEvent>> {
    if !event::poll(TICK).wrap_err("reading terminal input")? {
        return Ok(None);
    }
    let event = event::read().wrap_err("reading terminal input")?;
    Ok(presence_of(syncs, &event))
}

/// Tells `syncs` what `event` says of the UI being in front: a focus
/// report says so, and a key says it is. Returns the key, if it's one.
fn presence_of(syncs: &Syncs, event: &Event) -> Option<KeyEvent> {
    if let Some(focused) = focus_of(event) {
        syncs.tui_report(focused);
    }
    match event {
        Event::Key(key) => {
            syncs.tui_active();
            Some(*key)
        }
        _ => None,
    }
}

/// Whether `event` says the terminal gained focus (`true`) or lost it.
/// A terminal that doesn't report focus never says, and the UI counts as
/// unfocused.
fn focus_of(event: &Event) -> Option<bool> {
    match event {
        Event::FocusGained => Some(true),
        Event::FocusLost => Some(false),
        _ => None,
    }
}

/// Hands the terminal to a chat with `key`'s latest session, and takes it
/// back when the chat ends. `serve` keeps running meanwhile. Returns what
/// to tell you about it.
fn chat(terminal: &mut DefaultTerminal, shared: &Shared, key: &PrKey) -> Result<String> {
    let paths = chat::Paths {
        config: shared.config_path.clone(),
        data_dir: shared.data_dir.clone(),
    };
    shared.front.take();
    // The chat, not the UI, is in front until it ends.
    shared.syncs.tui_gone();
    restore();
    let outcome = shared.runtime.block_on(async {
        let ended = shared.front.ended();
        tokio::pin!(ended);
        let chat = chat::Chat::prepare(
            &paths,
            &chat::Target::Pr(key.clone()),
            chat::Kind::default(),
            ended.as_mut(),
        )
        .await?;
        chat.run(ended).await
    });
    shared.front.give_back();
    enable_raw_mode()
        .and_then(|()| execute!(std::io::stdout(), EnterAlternateScreen, EnableFocusChange))
        .and_then(|()| terminal.clear())
        .wrap_err("taking the terminal back after the chat")?;
    // Back in front, as the key that ended the chat was pressed there.
    shared.syncs.tui_active();
    Ok(match outcome {
        Ok(()) => format!("chat about {} ended", key.url()),
        Err(err) => {
            warn!(url = %key.url(), "chat failed: {err:?}");
            format!("chat about {} failed: {err}", key.url())
        }
    })
}

/// Saves the panes' layout for the next start; `serve` does it, since the
/// UI's connection is read-only.
pub fn save_layout(store: &Store, sizes: Sizes) -> Result<()> {
    layout::save(store, sizes)
}

/// The layout [`save_layout`] saved last, or every pane fitting its
/// content.
pub fn load_layout(store: &Store) -> Sizes {
    layout::load(store)
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the rest of `serve` shares with the UI, besides the store.
pub struct Shared {
    /// The GitHub login everything is judged relative to.
    pub me: String,
    /// `runner.manual_reviews` and the profiles that override it, as the
    /// config last loaded.
    pub manual_reviews: watch::Receiver<ManualReviews>,
    /// `tui.keys`, as the config last loaded, for the ignore editor.
    pub keys: watch::Receiver<Option<Keys>>,
    /// `github.ignore_authors`, as the config last loaded: whose reviews and
    /// comments on your PRs aren't feedback.
    pub ignore_authors: watch::Receiver<Vec<String>>,
    /// The keys text fields take where the config doesn't say, guessed
    /// once as `serve` starts.
    pub guessed_keys: Keys,
    pub logs: LogLines,
    /// When the scheduler will queue each debounced review.
    pub due: watch::Receiver<DueTimes>,
    /// Which PRs aren't reviewed automatically; follows config reloads.
    pub skips: watch::Receiver<SkipRules>,
    /// `poll.updated_within_days`: PRs quiet for longer are left out.
    pub window: watch::Receiver<Option<u32>>,
    /// The poller's refresh batch under way, if any.
    pub progress: watch::Receiver<Option<Progress>>,
    /// The PRs whose comments a page or a run asked for and still waits
    /// on.
    pub detailing: watch::Receiver<HashSet<PrKey>>,
    /// Until when a rate limit pauses polling; the config editor's counts
    /// wait for it too.
    pub paused: watch::Receiver<Option<tokio::time::Instant>>,
    /// What the config editor counts with.
    pub github: Arc<sanic_github::Client>,
    pub clock: Arc<dyn Clock>,
    /// What you ask `serve` to do.
    pub requests: mpsc::UnboundedSender<Request>,
    /// The ignore editor adds `skip_titles` here, and `m` switches manual
    /// reviews; `serve` reloads it.
    pub config_path: PathBuf,
    /// Resolves its checkouts, so `m` loads it as `serve` does.
    pub resolver: Arc<dyn CheckoutResolver + Send + Sync>,
    /// Where `c`'s chats check worktrees out.
    pub data_dir: PathBuf,
    /// Runs `c`'s chats from the UI thread.
    pub runtime: tokio::runtime::Handle,
    /// Told while a chat has the terminal, so `serve` leaves Ctrl-C to it.
    pub front: Front,
    /// The dashboard index's URL, which `Enter` opens pages under.
    pub dashboard: String,
    /// What `Enter` and `o` open pages with.
    pub opener: Arc<dyn Opener>,
    /// Told when the terminal gains or loses focus, and asked by `F` for
    /// Refresh now.
    pub syncs: Syncs,
}

/// A page to open: `Enter` opens the dashboard's, `o` GitHub's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    Index,
    Pr(PrKey),
    Queue,
    ToolOutputs,
    /// The PR on github.com.
    GitHub(PrKey),
}

impl Page {
    /// Its URL, given the dashboard index's.
    fn url(&self, index: &str) -> String {
        match self {
            Self::Index => index.to_owned(),
            Self::Pr(key) => format!("{}{}", index.trim_end_matches('/'), sanic_web::pr_href(key)),
            Self::Queue => format!("{}/queue", index.trim_end_matches('/')),
            Self::ToolOutputs => format!("{}/tool-outputs", index.trim_end_matches('/')),
            Self::GitHub(key) => key.url(),
        }
    }
}

/// Opens a URL in a browser.
pub trait Opener: Send + Sync {
    fn open(&self, url: &str) -> Result<()>;
}

/// Your default browser.
pub struct SystemBrowser;

impl Opener for SystemBrowser {
    fn open(&self, url: &str) -> Result<()> {
        // A graphical browser is spawned with stdin, stdout and stderr
        // null, so it can't write over the UI. A text browser named by
        // `$BROWSER` still runs in the terminal, as `webbrowser` runs those.
        let mut options = webbrowser::BrowserOptions::new();
        options.with_suppress_output(true);
        webbrowser::open_browser_with_options(webbrowser::Browser::Default, url, &options)
            .wrap_err_with(|| format!("opening {url} in a browser"))
    }
}

/// Opens pages off the UI thread, since a browser can take a while to
/// start, and hands back what went wrong to show.
struct Launcher {
    opener: Arc<dyn Opener>,
    failures_tx: std_mpsc::Sender<String>,
    failures: std_mpsc::Receiver<String>,
}

impl Launcher {
    fn new(opener: Arc<dyn Opener>) -> Self {
        let (failures_tx, failures) = std_mpsc::channel();
        Self {
            opener,
            failures_tx,
            failures,
        }
    }

    /// Starts opening `page`, and says so.
    fn open(&self, page: &Page, index: &str) -> String {
        let url = page.url(index);
        let opener = Arc::clone(&self.opener);
        let failures = self.failures_tx.clone();
        let spawned = std::thread::Builder::new().name("browser".into()).spawn({
            let url = url.clone();
            let page = page.clone();
            move || {
                if let Err(err) = opener.open(&url) {
                    let failure = open_failed(&page, &url, &err);
                    // Only fails once the UI has stopped.
                    let _ = failures.send(failure);
                }
            }
        });
        match spawned {
            Ok(_) => format!("opening {url}"),
            Err(err) => open_failed(page, &url, &eyre!(err)),
        }
    }

    /// The newest failure since the last call, if any.
    fn failure(&self) -> Option<String> {
        self.failures.try_iter().last()
    }
}

/// Logs a failure to open `page` at `url`, and says what to show.
fn open_failed(page: &Page, url: &str, err: &color_eyre::eyre::Report) -> String {
    match page {
        Page::Pr(key) => {
            warn!(url = %key.url(), dashboard = url, "opening the dashboard failed: {err:?}");
        }
        Page::Index | Page::Queue | Page::ToolOutputs => {
            warn!(dashboard = url, "opening the dashboard failed: {err:?}");
        }
        Page::GitHub(key) => warn!(url = %key.url(), "opening the PR on GitHub failed: {err:?}"),
    }
    format!("couldn't open {url}: {err}")
}

fn run(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    store: &Store,
    shared: &Shared,
    stop: &AtomicBool,
) -> Result<()> {
    let mut loaded_at: Option<Instant> = None;
    let mut load_failed = false;
    let launcher = Launcher::new(Arc::clone(&shared.opener));
    // Check, save and count the config editor's edits while it's open.
    let mut editing: Option<Host> = None;
    // Counts for the config editor. It outlives each opening, so what it
    // knows, its budget and a rate limit GitHub set it carry over.
    let mut counter: Option<Counter> = None;
    // What data tools say comes faster than the store is reread.
    let outputs = Outputs::in_data_dir(&shared.data_dir);
    let mut said = outputs.changes();
    while !stop.load(Ordering::Relaxed) {
        if let Some(failure) = launcher.failure() {
            app.set_notice(failure);
        }
        match (&editing, &counter, app.editor_mut()) {
            (Some(editing), counter, Some(editor)) => {
                editor.set_serve_window(*shared.window.borrow());
                editing.tend(editor, counter.as_ref(), shared.clock.now());
            }
            // Closed: its checks stop with it, and counting stops until
            // it opens again.
            (Some(_), _, None) => {
                editing = None;
                if let Some(counter) = &counter {
                    counter.want(Vec::new());
                    counter.counted();
                }
            }
            _ => {}
        }
        if loaded_at.is_none_or(|at| at.elapsed() >= REFRESH) {
            loaded_at = Some(Instant::now());
            // A failed read keeps the last data; warn once per failure spell
            // rather than every refresh.
            match Overview::load(store, shared) {
                Ok(overview) => {
                    app.set_overview(overview);
                    load_failed = false;
                }
                Err(err) if !load_failed => {
                    warn!("reading the store for the terminal UI failed: {err:?}");
                    load_failed = true;
                }
                Err(_) => {}
            }
        }
        show_outputs(app, &outputs, &mut said, store);
        let (lines, dropped) = shared.logs.snapshot();
        app.set_logs(lines, dropped);
        terminal
            .draw(|frame| render(frame, app))
            .wrap_err("drawing the terminal UI")?;
        if let Some(key) = next_key(&shared.syncs)? {
            match app.handle_key(key) {
                Flow::Continue => {}
                Flow::Quit => break,
                // Only fails once `serve` is stopping.
                Flow::Request(request) => {
                    let _ = shared.requests.send(request);
                }
                Flow::Chat(key) => {
                    let notice = chat(terminal, shared, &key)?;
                    app.set_notice(notice);
                }
                Flow::Open(page) => app.set_notice(launcher.open(&page, &shared.dashboard)),
                Flow::RefreshNow => app.set_notice(shared.syncs.ask(true).words()),
                Flow::AddSkipTitle { pattern, profile } => {
                    app.set_notice(add_skip_title(
                        &shared.config_path,
                        &pattern,
                        profile.as_deref(),
                    ));
                }
                Flow::SwitchManualReviews => {
                    let config: ConfigFile = (&shared.config_path, &*shared.resolver);
                    if let Some(notice) = switch_manual_reviews(app, config, store) {
                        app.set_notice(notice);
                    }
                }
                Flow::EditConfig => {
                    editing = open_editor(app, shared);
                    if editing.is_some() && counter.is_none() {
                        counter = Some(Counter::start(
                            &shared.runtime,
                            Arc::clone(&shared.github),
                            shared.paused.clone(),
                        ));
                    }
                }
                flow @ (Flow::CheckConfig { .. }
                | Flow::SaveConfig { .. }
                | Flow::FindForConfig(_)) => {
                    if let Some(editing) = &editing {
                        act_for_editor(editing, flow, app, shared, store);
                    }
                }
                Flow::TurnOffManualReviews(told) => {
                    let config: ConfigFile = (&shared.config_path, &*shared.resolver);
                    if let Some(notice) = turn_off_manual_reviews(app, config, store, told) {
                        app.set_notice(notice);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Has `app` show the calls of data tools as they are, by what `said` tells of
/// them, and what the one that's open says.
fn show_outputs(app: &mut App, outputs: &Outputs, said: &mut watch::Receiver<u64>, store: &Store) {
    let new = said.has_changed().unwrap_or(false);
    if new {
        said.mark_unchanged();
        let going = outputs.going();
        // How one that's over ended is on record by the time it isn't going. A
        // failed read shows with the overview's, which comes soon.
        if let Ok(calls) = store.data_calls(None, 0, calls::MAX_CALLS) {
            app.loaded.calls = calls;
        }
        app.set_going(going);
    }
    if let Some(Overlay::Calls(view)) = &mut app.overlay {
        view.read(outputs, new);
    }
}

/// `e`: opens the config editor, or says why it can't.
fn open_editor(app: &mut App, shared: &Shared) -> Option<Host> {
    match Host::open(
        &shared.config_path,
        Arc::clone(&shared.resolver),
        shared.guessed_keys,
    ) {
        Ok((editor, host)) => {
            app.overlay = Some(Overlay::Config(Box::new(editor)));
            Some(host)
        }
        Err(notice) => {
            app.set_notice(notice);
            None
        }
    }
}

/// Does what the config editor asked of the loop.
fn act_for_editor(host: &Host, flow: Flow, app: &mut App, shared: &Shared, store: &Store) {
    match flow {
        Flow::CheckConfig { generation, text } => host.check(generation, text),
        Flow::SaveConfig { told } => save_config(app, host, shared, store, told),
        Flow::FindForConfig(find) => host.find(find),
        _ => {}
    }
}

/// Starts writing the config editor's edits, off the UI thread since it
/// loads them first, asking first when they stop manual reviews holding
/// more reviews than it was `told` of: `runner.manual_reviews`, or a
/// profile's own, turned off.
fn save_config(app: &mut App, host: &Host, shared: &Shared, store: &Store, told: u32) {
    let before = shared.manual_reviews.borrow().clone();
    let Some(editor) = app.editor_mut() else {
        return;
    };
    let after = editor
        .manual_reviews()
        .with_members(Arc::clone(&before.members));
    if before.releases_any(&after) {
        match count_held(store, |profile, author| {
            before.releases(&after, profile, author)
        }) {
            Ok(held) if held > told => return editor.ask_held(held),
            Ok(_) => {}
            Err(err) => {
                warn!("saving the config failed: {err:?}");
                return editor.saved(Err(err));
            }
        }
    }
    host.save(editor);
}

/// Adds `pattern` to the config file's `skip_titles`, and says how that
/// went.
fn add_skip_title(config: &Path, pattern: &str, profile: Option<&str>) -> String {
    let place = profile.map_or_else(
        || "[review_requests]".to_owned(),
        |p| format!("[profile.{p}]"),
    );
    match config_edit::add_skip_title_to_file(config, profile, pattern) {
        Ok(true) => format!("added `{pattern}` to skip_titles in {place}"),
        Ok(false) => format!("`{pattern}` is already in {place} skip_titles"),
        Err(err) => {
            warn!("adding a skip_titles pattern failed: {err:?}");
            format!("couldn't add `{pattern}`: {err}")
        }
    }
}

/// The config file, and what resolves its checkouts so it's loaded as
/// `serve` loads it.
type ConfigFile<'a> = (&'a Path, &'a dyn CheckoutResolver);

/// `m`: switches manual reviews from what the config file says now, not
/// what was last loaded, which lags a write by the reload and the next
/// reread; so a second press right after the first undoes it, and an edit
/// from the dashboard counts. It reads the file as `serve` would load it,
/// so a file `serve` wouldn't load is left alone. What to tell you, if
/// anything yet.
fn switch_manual_reviews(app: &mut App, config: ConfigFile, store: &Store) -> Option<String> {
    let (path, resolver) = config;
    let manual = match config_edit::manual_reviews_in_file(path, resolver) {
        Ok(manual) => manual.with_members(Arc::clone(&app.overview.manual_reviews.members)),
        Err(why) => return Some(unloadable(&why)),
    };
    let held = if manual.runner {
        count_released(store, &manual)
    } else {
        Ok(0)
    };
    match held {
        Ok(held) => app
            .switch_manual_reviews(manual.runner, held)
            .map(|on| set_manual_reviews(config, on)),
        Err(err) => {
            warn!("switching manual reviews failed: {err:?}");
            Some(format!("couldn't switch manual reviews: {err}"))
        }
    }
}

/// `y` to turning manual reviews off, told `told` held reviews start: they
/// are counted in the store again, as `m` counts them, since the panes lag
/// it. What to tell you, if anything yet.
fn turn_off_manual_reviews(
    app: &mut App,
    config: ConfigFile,
    store: &Store,
    told: u32,
) -> Option<String> {
    let (path, resolver) = config;
    let manual = match config_edit::manual_reviews_in_file(path, resolver) {
        Ok(manual) => manual.with_members(Arc::clone(&app.overview.manual_reviews.members)),
        Err(why) => return Some(unloadable(&why)),
    };
    match count_released(store, &manual) {
        Ok(held) => app
            .turn_off_manual_reviews(held, told)
            .then(|| set_manual_reviews(config, false)),
        Err(err) => {
            warn!("turning manual reviews off failed: {err:?}");
            Some(format!("couldn't turn manual reviews off: {err}"))
        }
    }
}

/// The queued reviews of profiles `counted`: the held reviews a switch
/// starts.
fn count_held(store: &Store, counted: impl Fn(&str, &str) -> bool) -> Result<u32> {
    store
        .queued_review_count(counted)
        .wrap_err("counting the held reviews")
}

/// The reviews turning `runner.manual_reviews` off starts: those of the
/// profiles that follow it in `manual`, which the config file says, since
/// that's what the switch writes to.
fn count_released(store: &Store, manual: &ManualReviews) -> Result<u32> {
    count_held(store, |profile, author| {
        manual.follows_runner(profile) && !manual.auto_reviews(profile, author)
    })
}

/// Turns manual reviews on or off in the config file, and says how that
/// went.
fn set_manual_reviews(config: ConfigFile, on: bool) -> String {
    let (path, resolver) = config;
    match config_edit::set_manual_reviews_in_file(path, on, resolver) {
        Ok(Ok(_)) if on => {
            "manual reviews on: queued reviews are held until you start them (r)".into()
        }
        Ok(Ok(_)) => {
            "manual reviews off: the held reviews start as serve reloads the config".into()
        }
        Ok(Err(why)) => unloadable(&why),
        Err(err) => {
            warn!("switching manual reviews failed: {err:?}");
            format!("couldn't switch manual reviews: {err}")
        }
    }
}

/// Why manual reviews weren't switched in a config file that doesn't load.
/// `serve` has already warned of it, as it failed to reload.
fn unloadable(why: &Unloadable) -> String {
    format!("couldn't switch manual reviews: the config doesn't load, so it's left as it is: {why}")
}

/// Everything the panes show from the store.
#[derive(Debug, Default, Clone)]
pub struct Overview {
    pub owed: Vec<OwedReview>,
    pub mine: Vec<MyPr>,
    /// Newest first.
    pub activity: Vec<Activity>,
    pub counts: RunCounts,
    /// Where syncing stands, in words, for the help.
    pub sync: String,
    /// What the status line says of it while syncing is held back or
    /// failing ([`SyncStatus::beside`]), and whether it failed.
    pub sync_beside: Option<(String, bool)>,
    /// The poller's refresh batch under way, if any.
    pub refreshing: Option<Progress>,
    /// A page or a run waits on a PR's comments from GitHub.
    pub fetching_comments: bool,
    /// PRs with a review running, which quitting cancels.
    pub running: Vec<PrKey>,
    /// How long until each debounced review is queued.
    pub waiting: HashMap<PrKey, Duration>,
    /// Owed reviews that aren't reviewed automatically, and why.
    pub skipped: HashMap<PrKey, Skip>,
    /// The config's profiles, in file order.
    pub profiles: Vec<String>,
    /// `runner.manual_reviews` and the profiles that override it: queued
    /// reviews they hold wait until you start them, not their turn.
    pub manual_reviews: ManualReviews,
    /// The keys the ignore editor's pattern takes.
    pub keys: Keys,
    /// Queued and running runs, in the order they'll run.
    pub queue: Vec<QueueEntry>,
    /// Agents' calls of data tools, newest first, and those that aren't over.
    pub calls: Vec<CallOnRecord>,
    pub going: Vec<Going>,
}

impl Overview {
    fn load(store: &Store, shared: &Shared) -> Result<Self> {
        let now = Instant::now();
        let waiting = shared
            .due
            .borrow()
            .iter()
            .map(|(key, due)| (key.clone(), due.saturating_duration_since(now)))
            .collect();
        let since = window_start(shared.clock.now(), *shared.window.borrow());
        let mut owed = store.owed_reviews(&shared.me, since.as_deref())?;
        let skips = shared.skips.borrow();
        owed.retain(|pr| !skips.unlisted(&pr.profile, &pr.author));
        let skipped = owed
            .iter()
            .filter_map(|pr| {
                let facts = PrFacts {
                    profile: &pr.profile,
                    title: &pr.title,
                    author: &pr.author,
                    is_draft: pr.is_draft,
                    archived: pr.archived,
                    head_sha: &pr.head_sha,
                    head_reviewers: &pr.head_reviewers,
                    me: &shared.me,
                    approved_by_me: pr.approved_by_me,
                    review_requested: pr.review_requested,
                };
                Some((pr.key.clone(), skips.decide(&facts)?))
            })
            .collect();
        let profiles = skips.profile_names().to_vec();
        // Not held through the queries below: it blocks a config reload.
        drop(skips);
        let manual_reviews = shared.manual_reviews.borrow().clone();
        let sync = shared.syncs.status();
        // Before the calls: how one ended is on record once it isn't going.
        let going = Outputs::in_data_dir(&shared.data_dir).going();
        Ok(Self {
            counts: store.run_counts(|profile, author| manual_reviews.holds(profile, author))?,
            sync: sync.words(shared.clock.now()),
            sync_beside: sync.beside().map(|words| (words, sync.is_failure())),
            manual_reviews,
            keys: shared.keys.borrow().unwrap_or(shared.guessed_keys),
            owed,
            skipped,
            profiles,
            mine: store.my_prs(
                &shared.me,
                &shared.ignore_authors.borrow().clone(),
                since.as_deref(),
            )?,
            activity: store.recent_activity(ACTIVITY_ROWS)?,
            refreshing: *shared.progress.borrow(),
            fetching_comments: !shared.detailing.borrow().is_empty(),
            running: store.running_reviews()?,
            queue: store.run_queue()?,
            calls: store.data_calls(None, 0, calls::MAX_CALLS)?,
            going,
            waiting,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Owed,
    Mine,
    Activity,
    Log,
}

impl Pane {
    const ALL: [Self; 4] = [Self::Owed, Self::Mine, Self::Activity, Self::Log];

    fn index(self) -> usize {
        self as usize
    }

    fn step(self, forward: bool) -> Self {
        let n = Self::ALL.len();
        let i = if forward {
            self.index() + 1
        } else {
            self.index() + n - 1
        };
        Self::ALL[i % n]
    }

    /// Its name, split around the letter that jumps to it.
    fn name(self) -> (&'static str, char, &'static str) {
        match self {
            Self::Owed => ("Revie", 'w', "s you owe"),
            Self::Mine => ("Your ", 'P', "Rs"),
            Self::Activity => ("", 'A', "ctivity"),
            Self::Log => ("", 'L', "og"),
        }
    }

    fn label(self) -> String {
        let (before, letter, after) = self.name();
        format!("{before}{letter}{after}")
    }

    /// The key that jumps to it.
    fn key(self) -> char {
        self.name().1.to_ascii_lowercase()
    }

    fn with_key(key: char) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.key() == key)
    }

    /// Its name and `suffix` for a title or a tab, the jump letter
    /// highlighted.
    fn title(self, suffix: &str, style: Style) -> Vec<Span<'static>> {
        let (before, letter, after) = self.name();
        vec![
            Span::styled(format!(" {before}"), style),
            Span::styled(letter.to_string(), style.patch(JUMP_LETTER)),
            Span::styled(format!("{after}{suffix} "), style),
        ]
    }
}

/// Keys that act on the focused pane's rows, which a collapsed pane
/// doesn't show.
fn acts_on_rows(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Char('j' | 'k' | 'g' | 'G' | 'r' | 'x' | 'i' | 'c' | 'o')
            | KeyCode::Down
            | KeyCode::Up
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Enter
    )
}

/// How a pane's jump letter stands out in its title and its tab.
const JUMP_LETTER: Style = Style::new()
    .fg(Color::Yellow)
    .add_modifier(Modifier::UNDERLINED);

pub struct App {
    /// Everything last read from the store.
    loaded: Overview,
    /// What the panes show: `loaded` without archived PRs, unless shown.
    overview: Overview,
    logs: Vec<String>,
    /// Log lines dropped from the front of `logs` so far.
    logs_dropped: u64,
    focus: Pane,
    /// How much room each pane takes; `serve` saves it as it changes.
    sizes: Sizes,
    /// Per pane, by [`Pane::index`].
    lists: [ListState; 4],
    /// The log pane shows the newest lines until you move up in it.
    follow_log: bool,
    show_archived: bool,
    overlay: Option<Overlay>,
    /// The config editor, while quitting from it asks first: a no goes
    /// back to it with its edits.
    behind_quit: Option<Overlay>,
    /// Shown in the status bar until the next key.
    notice: Option<String>,
    /// Whether `r`'s card, as last drawn, had no room for what `y` would start
    /// the review past.
    cramped: bool,
}

/// A popup over the panes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Overlay {
    Help,
    Ignore(Box<IgnoreEditor>),
    /// The config editor, over the whole screen.
    Config(Box<ConfigEditor>),
    /// The run queue, which reorders and cancels through `serve`.
    Queue(Box<queue::QueueView>),
    /// What data tools say.
    Calls(Box<calls::CallsView>),
    /// `r`'s card for this PR: waiting for a yes when it starts a review,
    /// else saying why it doesn't.
    ConfirmRerun {
        key: PrKey,
        now: ReviewNow,
    },
    /// Waiting for a yes before quitting, which cancels these reviews.
    ConfirmQuit(Vec<PrKey>),
    /// Waiting for a yes before turning manual reviews off, which starts
    /// this many held reviews.
    ConfirmAutomatic(u32),
}

/// What the loop does after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum Flow {
    Continue,
    Quit,
    /// Something for `serve` to do.
    Request(Request),
    /// Hand the terminal to a chat with this PR's agent.
    Chat(PrKey),
    /// Open this dashboard page in a browser.
    Open(Page),
    /// Sync with GitHub now: `F`.
    RefreshNow,
    /// Add a `skip_titles` glob to the config file, globally for `None`.
    AddSkipTitle {
        pattern: String,
        profile: Option<String>,
    },
    /// Switch manual reviews from what the config file says now: `m`.
    SwitchManualReviews,
    /// Turn manual reviews off, told this many held reviews start: `y`.
    TurnOffManualReviews(u32),
    /// Open the config editor on the config file: `e`.
    EditConfig,
    /// Check the config editor's edited text.
    CheckConfig {
        generation: u64,
        text: String,
    },
    /// Write the config editor's edits; see [`config::Outcome::Save`].
    SaveConfig {
        told: u32,
    },
    /// Find what the config editor suggests.
    FindForConfig(config::Find),
}

/// What the UI asks `serve` to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// You confirmed a rerun of this PR's review, past what the card warned of.
    Rerun(PrKey, Shown),
    /// Review all left asked for this PR's review: as `Rerun`, but a head
    /// still being checked for `.claude` changes starts once that finds
    /// nothing, and a head whose check found something or failed isn't
    /// started.
    RerunWhenChecked(PrKey),
    Archive {
        key: PrKey,
        archived: bool,
    },
    /// Move a queued run one place earlier (`up`) or later.
    MoveRun {
        run: i64,
        up: bool,
    },
    /// Cancel a queued or running run; a running one's agent is killed.
    Cancel(i64),
    /// Drop the queued reviews of PRs that no longer need one.
    ClearStale,
    /// The panes' layout changed; keep it for the next start.
    SaveLayout(Sizes),
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    #[must_use]
    pub fn new() -> Self {
        Self {
            loaded: Overview::default(),
            overview: Overview::default(),
            logs: Vec::new(),
            logs_dropped: 0,
            focus: Pane::Owed,
            sizes: Sizes::default(),
            lists: Default::default(),
            follow_log: true,
            show_archived: false,
            overlay: None,
            behind_quit: None,
            notice: None,
            cramped: false,
        }
    }

    pub fn set_overview(&mut self, overview: Overview) {
        self.loaded = overview;
        if let Some(Overlay::Queue(view)) = &mut self.overlay {
            view.update(self.loaded.queue.clone());
        }
        self.show_calls();
        self.refilter();
    }

    /// The calls of data tools that aren't over, as they come and go.
    fn set_going(&mut self, going: Vec<Going>) {
        self.overview.going.clone_from(&going);
        self.loaded.going = going;
        self.show_calls();
    }

    fn show_calls(&mut self) {
        if let Some(Overlay::Calls(view)) = &mut self.overlay {
            view.update(self.loaded.calls.clone(), self.loaded.going.clone());
        }
    }

    fn refilter(&mut self) {
        let mut overview = self.loaded.clone();
        if !self.show_archived {
            overview.owed.retain(|pr| !pr.archived);
            overview.mine.retain(|pr| !pr.archived);
        }
        self.overview = overview;
        self.clamp();
    }

    /// `dropped` counts lines gone from the front since startup; a log
    /// you've scrolled up in shifts with them to stay on the same line.
    pub fn set_logs(&mut self, logs: Vec<String>, dropped: u64) {
        let shift =
            usize::try_from(dropped.saturating_sub(self.logs_dropped)).unwrap_or(usize::MAX);
        self.logs = logs;
        self.logs_dropped = dropped;
        let state = &mut self.lists[Pane::Log.index()];
        if !self.follow_log
            && let Some(selected) = state.selected()
        {
            state.select(Some(selected.saturating_sub(shift)));
        }
        self.clamp();
    }

    fn len(&self, pane: Pane) -> usize {
        match pane {
            Pane::Owed => self.overview.owed.len(),
            Pane::Mine => self.overview.mine.len(),
            Pane::Activity => self.overview.activity.len(),
            Pane::Log => self.logs.len(),
        }
    }

    /// Keeps selections in range as lists shrink, and pins a following log
    /// to its newest line.
    fn clamp(&mut self) {
        for pane in Pane::ALL {
            let last = self.len(pane).checked_sub(1);
            let state = &mut self.lists[pane.index()];
            if pane == Pane::Log && self.follow_log {
                state.select(last);
            } else if let (Some(selected), Some(last)) = (state.selected(), last) {
                state.select(Some(selected.min(last)));
            } else if last.is_none() {
                state.select(None);
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Flow {
        if key.kind != KeyEventKind::Press {
            return Flow::Continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.notice = None;
        if let Some(Overlay::Ignore(editor)) = &mut self.overlay {
            return match editor.handle_key(key, &self.overview.profiles) {
                Outcome::Open => Flow::Continue,
                Outcome::Quit => {
                    self.overlay = None;
                    self.quit()
                }
                Outcome::Cancel => {
                    self.overlay = None;
                    Flow::Continue
                }
                Outcome::Save { pattern, profile } => {
                    self.overlay = None;
                    Flow::AddSkipTitle { pattern, profile }
                }
            };
        }
        if let Some(Overlay::Config(editor)) = &mut self.overlay {
            let outcome = editor.handle_key(key);
            return self.config_editor_did(outcome);
        }
        if let Some(Overlay::Queue(view)) = &mut self.overlay {
            let outcome = view.handle_key(key);
            return self.queue_did(outcome);
        }
        if let Some(Overlay::Calls(view)) = &mut self.overlay {
            let outcome = view.handle_key(key);
            return self.calls_did(outcome);
        }
        if let Some(Overlay::ConfirmQuit(_)) = &self.overlay {
            self.overlay = self.behind_quit.take();
            return match key.code {
                // A second Ctrl-C doesn't ask again.
                KeyCode::Char('c') if ctrl => Flow::Quit,
                KeyCode::Char('y') | KeyCode::Enter => Flow::Quit,
                _ => Flow::Continue,
            };
        }
        if let Some(Overlay::ConfirmAutomatic(told)) = self.overlay {
            self.overlay = None;
            return match key.code {
                KeyCode::Char('c') if ctrl => self.quit(),
                KeyCode::Char('y') => Flow::TurnOffManualReviews(told),
                // Anything else is a no, so a stray key can't spend tokens.
                _ => Flow::Continue,
            };
        }
        if let Some(Overlay::ConfirmRerun { key: pr, now }) = &self.overlay {
            let (pr, starts) = (pr.clone(), now.starts());
            self.overlay = None;
            return match key.code {
                KeyCode::Char('c') if ctrl => self.quit(),
                KeyCode::Char('y') if starts => self.rerun(pr),
                // Anything else is a no, so a stray key can't spend tokens.
                _ => Flow::Continue,
            };
        }
        if !ctrl && !self.sizes.shown(self.focus) && acts_on_rows(key.code) {
            self.notice = Some(format!(
                "{} is collapsed · z or {} shows it",
                self.focus.label(),
                self.focus.key()
            ));
            return Flow::Continue;
        }
        match key.code {
            KeyCode::Char('q') => return self.quit(),
            KeyCode::Char('c') if ctrl => return self.quit(),
            KeyCode::Char('r') => self.ask_rerun(),
            KeyCode::Char('x') => return self.toggle_archive(),
            KeyCode::Char('i') => self.open_ignore(),
            KeyCode::Char('m') => return Flow::SwitchManualReviews,
            KeyCode::Char('e') => return Flow::EditConfig,
            KeyCode::Char('c') => return self.open_chat(),
            KeyCode::Enter => return Flow::Open(self.selected_page()),
            KeyCode::Char('o') => return self.open_on_github(),
            KeyCode::Char('F') => return Flow::RefreshNow,
            KeyCode::Char('Q') => self.open_queue(),
            KeyCode::Char('t') => self.open_calls(),
            KeyCode::Char(c) if let Some(pane) = Pane::with_key(c) => return self.jump(pane),
            KeyCode::Char('z') => return self.resize(Sizes::cycle),
            KeyCode::Char('Z') => return self.resize(|sizes, _| *sizes = Sizes::default()),
            KeyCode::Char('X') => self.toggle_archived_shown(),
            KeyCode::Char('?') => {
                self.overlay = (self.overlay != Some(Overlay::Help)).then_some(Overlay::Help);
            }
            KeyCode::Esc => self.overlay = None,
            KeyCode::Tab => return self.step(true),
            KeyCode::BackTab => return self.step(false),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::Char('g') | KeyCode::Home => self.move_to(0),
            KeyCode::Char('G') | KeyCode::End => self.move_to(usize::MAX),
            _ => {}
        }
        Flow::Continue
    }

    /// Takes a saved layout, focusing the first pane it shows so keys don't
    /// start on one that's hidden.
    fn set_sizes(&mut self, sizes: Sizes) {
        self.sizes = sizes;
        if let Some(pane) = Pane::ALL.into_iter().find(|&p| sizes.shown(p)) {
            self.focus = pane;
        }
    }

    /// Focuses `pane` and shows it: a collapsed pane fits again, and one
    /// behind another's full screen takes it over.
    fn jump(&mut self, pane: Pane) -> Flow {
        self.focus = pane;
        self.resize(|sizes, pane| match sizes.full() {
            Some(full) if full != pane => sizes.set(pane, Size::Full),
            _ if sizes.get(pane) == Size::Collapsed => sizes.set(pane, Size::Fit),
            _ => {}
        })
    }

    /// Tab: the next pane that isn't collapsed. Under a full screen, it
    /// takes the full screen over.
    fn step(&mut self, forward: bool) -> Flow {
        let mut next = self.focus.step(forward);
        while next != self.focus && self.sizes.get(next) == Size::Collapsed {
            next = next.step(forward);
        }
        if next == self.focus {
            return Flow::Continue;
        }
        self.jump(next)
    }

    /// Changes the layout with `change(sizes, focus)`, and asks `serve` to
    /// save it if that changed anything.
    fn resize(&mut self, change: impl FnOnce(&mut Sizes, Pane)) -> Flow {
        let before = self.sizes;
        change(&mut self.sizes, self.focus);
        if self.sizes == before {
            Flow::Continue
        } else {
            Flow::Request(Request::SaveLayout(self.sizes))
        }
    }

    /// Asks for the review `r`'s card offered of `key`, past what it warned of:
    /// the card is drawn from the same overview.
    fn rerun(&mut self, key: PrKey) -> Flow {
        if self.cramped {
            self.notice = Some(CRAMPED.into());
            return Flow::Continue;
        }
        let owed = self.overview.owed.iter().find(|owed| owed.key == key);
        let shown = Shown::of(owed.and_then(|owed| owed.claude_hold.as_ref()));
        Flow::Request(Request::Rerun(key, shown))
    }

    /// `r`'s card for the selected PR, of either list: asking to start a
    /// review of one you owe, or saying why it doesn't.
    fn ask_rerun(&mut self) {
        let selected = self.lists[self.focus.index()].selected();
        let picked = match self.focus {
            Pane::Owed => selected
                .and_then(|i| self.overview.owed.get(i))
                .map(|pr| (pr.key.clone(), owed_now(pr, &self.overview))),
            Pane::Mine => selected
                .and_then(|i| self.overview.mine.get(i))
                .map(|pr| (pr.key.clone(), ReviewNow::Yours)),
            Pane::Activity | Pane::Log => None,
        };
        let Some((key, now)) = picked else {
            self.notice = Some(RERUN_HINT.into());
            return;
        };
        self.overlay = Some(Overlay::ConfirmRerun { key, now });
    }

    /// Turns manual reviews on if they're off (`on`), or off: that asks
    /// first while reviews are held (`held`), since they all start. What to
    /// set them to, unless it asked.
    fn switch_manual_reviews(&mut self, on: bool, held: u32) -> Option<bool> {
        if !on {
            return Some(true);
        }
        self.turn_off_manual_reviews(held, 0).then_some(false)
    }

    /// Whether to turn manual reviews off with `held` reviews held, having
    /// told you `told` start. More than that, say after a reconcile, and it
    /// asks again with the count as it is.
    fn turn_off_manual_reviews(&mut self, held: u32, told: u32) -> bool {
        if held > told {
            self.overlay = Some(Overlay::ConfirmAutomatic(held));
            return false;
        }
        true
    }

    /// Quits, unless reviews are running: then it asks first, since
    /// quitting cancels them.
    fn quit(&mut self) -> Flow {
        if self.loaded.running.is_empty() {
            return Flow::Quit;
        }
        self.overlay = Some(Overlay::ConfirmQuit(self.loaded.running.clone()));
        Flow::Continue
    }

    /// Chats with the agent that last reviewed the selected PR, in either
    /// PR pane.
    fn open_chat(&mut self) -> Flow {
        let selected = self.lists[self.focus.index()].selected();
        let target = match self.focus {
            Pane::Owed => selected
                .and_then(|i| self.overview.owed.get(i))
                .map(|pr| (pr.key.clone(), pr.chat_run)),
            Pane::Mine => selected
                .and_then(|i| self.overview.mine.get(i))
                .map(|pr| (pr.key.clone(), pr.chat_run)),
            Pane::Activity | Pane::Log => None,
        };
        match target {
            Some((key, Some(_))) => Flow::Chat(key),
            Some((key, None)) => {
                self.notice = Some(format!("no review of {} to chat with yet", key.url()));
                Flow::Continue
            }
            None => {
                self.notice = Some("c chats with the agent that reviewed the selected PR".into());
                Flow::Continue
            }
        }
    }

    /// The selected row's PR page, in any pane but the log; else the index.
    fn selected_page(&self) -> Page {
        self.selected_pr()
            .map_or(Page::Index, |key| Page::Pr(key.clone()))
    }

    /// Opens the selected row's PR on GitHub, or says that none is selected.
    fn open_on_github(&mut self) -> Flow {
        if let Some(key) = self.selected_pr() {
            return Flow::Open(Page::GitHub(key.clone()));
        }
        self.notice = Some(GITHUB_HINT.into());
        Flow::Continue
    }

    /// The PR the selected row is about, in any pane but the log.
    fn selected_pr(&self) -> Option<&PrKey> {
        let selected = self.lists[self.focus.index()].selected();
        match self.focus {
            Pane::Owed => selected
                .and_then(|i| self.overview.owed.get(i))
                .map(|pr| &pr.key),
            Pane::Mine => selected
                .and_then(|i| self.overview.mine.get(i))
                .map(|pr| &pr.key),
            Pane::Activity => selected
                .and_then(|i| self.overview.activity.get(i))
                .map(|a| &a.key),
            Pane::Log => None,
        }
    }

    /// Opens the ignore editor on the selected review you owe.
    /// Carries out what the queue overlay asked for.
    fn queue_did(&mut self, outcome: queue::Outcome) -> Flow {
        match outcome {
            queue::Outcome::Open => Flow::Continue,
            queue::Outcome::Quit => {
                self.overlay = None;
                self.quit()
            }
            queue::Outcome::Close => {
                self.overlay = None;
                Flow::Continue
            }
            queue::Outcome::Move { run, up } => Flow::Request(Request::MoveRun { run, up }),
            queue::Outcome::Cancel(run) => Flow::Request(Request::Cancel(run)),
            queue::Outcome::ClearStale => Flow::Request(Request::ClearStale),
            queue::Outcome::Dashboard => Flow::Open(Page::Queue),
            queue::Outcome::GitHub(key) => Flow::Open(Page::GitHub(key)),
        }
    }

    /// Carries out what the Tool outputs overlay asked for.
    fn calls_did(&mut self, outcome: calls::Outcome) -> Flow {
        match outcome {
            calls::Outcome::Open => Flow::Continue,
            calls::Outcome::Dashboard => Flow::Open(Page::ToolOutputs),
            calls::Outcome::GitHub(key) => Flow::Open(Page::GitHub(key)),
            calls::Outcome::Close => {
                self.overlay = None;
                Flow::Continue
            }
            calls::Outcome::Quit => {
                self.overlay = None;
                self.quit()
            }
        }
    }

    fn open_calls(&mut self) {
        self.overlay = Some(Overlay::Calls(Box::default()));
        self.show_calls();
    }

    fn toggle_archived_shown(&mut self) {
        self.show_archived = !self.show_archived;
        self.notice = Some(if self.show_archived {
            "showing archived PRs".into()
        } else {
            "hiding archived PRs".into()
        });
        self.refilter();
    }

    /// Opens the queue. Not in `acts_on_rows`: it isn't about the focused
    /// pane's rows, so it opens with every pane collapsed.
    fn open_queue(&mut self) {
        self.overlay = Some(Overlay::Queue(Box::new(queue::QueueView::new(
            self.loaded.queue.clone(),
        ))));
    }

    fn open_ignore(&mut self) {
        let selected = self.lists[Pane::Owed.index()]
            .selected()
            .and_then(|i| self.overview.owed.get(i))
            .filter(|_| self.focus == Pane::Owed);
        match selected {
            Some(pr) => {
                self.overlay = Some(Overlay::Ignore(Box::new(IgnoreEditor::new(
                    pr,
                    self.overview.keys,
                ))));
            }
            None => self.notice = Some("i skips reviews you owe by title".into()),
        }
    }

    /// What the loop does after the config editor took a key.
    fn config_editor_did(&mut self, outcome: config::Outcome) -> Flow {
        match outcome {
            config::Outcome::Open => Flow::Continue,
            config::Outcome::Close => {
                self.overlay = None;
                Flow::Continue
            }
            config::Outcome::Quit => {
                let editor = self.overlay.take();
                let flow = self.quit();
                if self.overlay.is_some() {
                    self.behind_quit = editor;
                }
                flow
            }
            config::Outcome::Check { generation, text } => Flow::CheckConfig { generation, text },
            config::Outcome::Save { told } => Flow::SaveConfig { told },
            config::Outcome::Find(find) => Flow::FindForConfig(find),
        }
    }

    /// The config editor, while it's open.
    fn editor_mut(&mut self) -> Option<&mut ConfigEditor> {
        match &mut self.overlay {
            Some(Overlay::Config(editor)) => Some(editor),
            _ => None,
        }
    }

    /// Shows `notice` in the status bar until the next key.
    pub fn set_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }

    /// Archives the selected PR in either PR pane, or unarchives it.
    fn toggle_archive(&mut self) -> Flow {
        let selected = self.lists[self.focus.index()].selected();
        let target = match self.focus {
            Pane::Owed => selected
                .and_then(|i| self.overview.owed.get(i))
                .map(|pr| (pr.key.clone(), pr.archived)),
            Pane::Mine => selected
                .and_then(|i| self.overview.mine.get(i))
                .map(|pr| (pr.key.clone(), pr.archived)),
            Pane::Activity | Pane::Log => None,
        };
        let Some((key, was)) = target else {
            self.notice = Some("x archives the selected PR".into());
            return Flow::Continue;
        };
        let archived = !was;
        // Shown right away; the next read of the store agrees.
        for pr in self.loaded.owed.iter_mut().filter(|pr| pr.key == key) {
            pr.archived = archived;
        }
        for pr in self.loaded.mine.iter_mut().filter(|pr| pr.key == key) {
            pr.archived = archived;
        }
        self.notice = Some(if archived {
            format!("archived {} · X shows archived PRs", key.url())
        } else {
            format!("unarchived {}", key.url())
        });
        self.refilter();
        Flow::Request(Request::Archive { key, archived })
    }

    fn move_by(&mut self, delta: isize) {
        let current = self.lists[self.focus.index()].selected();
        let target = match current {
            // Nothing selected yet: moving selects the first row.
            None => 0,
            Some(i) => i.saturating_add_signed(delta),
        };
        self.move_to(target);
    }

    fn move_to(&mut self, target: usize) {
        let Some(last) = self.len(self.focus).checked_sub(1) else {
            return;
        };
        let target = target.min(last);
        if self.focus == Pane::Log {
            self.follow_log = target == last;
        }
        self.lists[self.focus.index()].select(Some(target));
    }
}

pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    let [panes, status] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());
    let App {
        overview,
        logs,
        focus,
        sizes,
        lists,
        follow_log,
        show_archived,
        overlay,
        notice,
        loaded,
        cramped,
        ..
    } = app;
    // How many archived PRs a pane is hiding, for its title.
    let counted = |shown: usize, archived: usize| {
        if *show_archived || archived == 0 {
            format!(" ({shown})")
        } else {
            format!(" ({shown} · {archived} archived)")
        }
    };

    let owed: Vec<_> = overview
        .owed
        .iter()
        .map(|pr| owed_row(pr, overview))
        .collect();
    let archived = loaded.owed.iter().filter(|pr| pr.archived).count();
    let owed_title = counted(owed.len(), archived);

    let mine: Vec<_> = overview.mine.iter().map(my_row).collect();
    let archived = loaded.mine.iter().filter(|pr| pr.archived).count();
    let mine_title = counted(mine.len(), archived);

    let events = &overview.activity;
    let activity: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(i, a)| {
            // Newest first: a held review is one nothing newer for its PR
            // has started or finished, so history from runs that went ahead
            // still reads "queued".
            let held = matches!(
                &a.kind,
                ActivityKind::RunQueued { profile, author }
                    if overview.manual_reviews.holds(profile, author)
            ) && !events[..i].iter().any(|newer| {
                newer.key == a.key
                    && matches!(
                        newer.kind,
                        ActivityKind::RunStarted | ActivityKind::RunFinished { .. }
                    )
            });
            activity_row(a, held)
        })
        .collect();

    let log: Vec<_> = logs.iter().map(|l| ListItem::new(l.as_str())).collect();

    let sections = [
        (owed, owed_title, "No reviews requested."),
        (mine, mine_title, "No open PRs of yours."),
        (activity, String::new(), "Nothing yet."),
        (log, String::new(), ""),
    ];
    let content = sections
        .each_ref()
        .map(|(rows, ..)| rows.iter().map(ListItem::height).sum());
    let (areas, bar) = layout::arrange(panes, *sizes, content);
    let mut tabs = Vec::new();
    for ((pane, (rows, title, empty)), area) in Pane::ALL.into_iter().zip(sections).zip(areas) {
        let Some(area) = area else {
            tabs.push((pane, title));
            continue;
        };
        let mut frame_ = pane.frame(*focus, &title);
        // A following log keeps its newest line selected to stay scrolled
        // to the bottom; that isn't a selection worth highlighting.
        frame_.highlight &= !(pane == Pane::Log && *follow_log);
        frame_.render(frame, area, rows, &mut lists[pane.index()], empty);
    }
    if let Some(bar) = bar {
        render_tabs(frame, bar, &tabs, *focus);
    }

    render_status(frame, status, overview, notice.as_deref());
    match overlay {
        Some(Overlay::Help) => render_help(frame, overview),
        Some(Overlay::Ignore(editor)) => editor.render(frame, &loaded.owed, &overview.profiles),
        Some(Overlay::Config(editor)) => editor.render(frame),
        Some(Overlay::Queue(view)) => view.render(frame),
        Some(Overlay::Calls(view)) => view.render(frame),
        Some(Overlay::ConfirmRerun { key, now }) => {
            let owed = overview.owed.iter().find(|pr| &pr.key == key);
            *cramped = !render_confirm(frame, key, now, owed);
        }
        Some(Overlay::ConfirmQuit(running)) => render_confirm_quit(frame, running),
        Some(Overlay::ConfirmAutomatic(held)) => render_confirm_automatic(frame, *held),
        None => {}
    }
}

/// The panes that aren't shown, as tabs to jump to, with their titles'
/// `suffix`es.
fn render_tabs(frame: &mut Frame<'_>, area: Rect, tabs: &[(Pane, String)], focus: Pane) {
    let mut spans = Vec::new();
    for (i, (pane, suffix)) in tabs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("│", Style::new().fg(Color::DarkGray)));
        }
        spans.extend(pane.title(suffix, border_style(*pane == focus)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// A pane's border and whether its selection is highlighted.
struct PaneFrame<'a> {
    block: Block<'a>,
    highlight: bool,
}

/// A focused pane's border and tab stand out.
fn border_style(focused: bool) -> Style {
    if focused {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::DarkGray)
    }
}

impl Pane {
    /// `suffix` follows its name in the title.
    fn frame(self, focus: Pane, suffix: &str) -> PaneFrame<'static> {
        let focused = focus == self;
        let border = border_style(focused);
        PaneFrame {
            block: Block::bordered()
                .border_style(border)
                .title(Line::from(self.title(suffix, border))),
            highlight: focused,
        }
    }
}

impl PaneFrame<'_> {
    fn render(
        self,
        frame: &mut Frame<'_>,
        area: Rect,
        rows: Vec<ListItem<'_>>,
        state: &mut ListState,
        empty: &str,
    ) {
        if rows.is_empty() {
            frame.render_widget(Paragraph::new(empty.dim()).block(self.block), area);
            return;
        }
        // Scrolled down while the pane was shorter, it would leave rows
        // blank at the bottom now; the list still scrolls to the selection.
        let deepest = deepest_offset(&rows, self.block.inner(area).height);
        let offset = state.offset_mut();
        *offset = (*offset).min(deepest);
        let highlight = if self.highlight {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        let list = List::new(rows).block(self.block).highlight_style(highlight);
        frame.render_stateful_widget(list, area, state);
    }
}

/// The furthest a list of `rows` can scroll in `height` rows and still
/// fill them: the first row of the longest tail that fits.
fn deepest_offset(rows: &[ListItem<'_>], height: u16) -> usize {
    let mut room = usize::from(height);
    let mut offset = rows.len();
    for row in rows.iter().rev() {
        match room.checked_sub(row.height()) {
            Some(left) => room = left,
            None => break,
        }
        offset -= 1;
    }
    offset
}

const GITHUB_HINT: &str = "no PR is selected for o to open on GitHub";
const RERUN_HINT: &str = "r reviews the selected PR now, in either PR pane";

/// Width of the status column in both PR panes, including the space that
/// keeps a label as long as the column off what follows it.
const STATUS_WIDTH: usize = 15;

/// Width of the PR state column left of the status in "Reviews you owe".
const OWED_STATE_WIDTH: usize = 10;

/// Width of the PR state column in "Your PRs", where it's the status.
const MY_STATE_WIDTH: usize = 17;

/// `state` in at most `width - 1` characters and a space, coloured by how
/// much it asks of you.
fn state_cell(state: PrState, width: usize) -> Span<'static> {
    let color = match state.urgency() {
        Urgency::Act => Color::Yellow,
        Urgency::Good => Color::Green,
        Urgency::Quiet => Color::DarkGray,
    };
    let text = state.fitted(width - 1);
    let style = Style::new().fg(color);
    let style = if state.urgency() == Urgency::Act {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    };
    Span::styled(format!("{text:<w$} ", w = width - 1), style)
}

fn owed_row<'a>(pr: &'a OwedReview, overview: &Overview) -> ListItem<'a> {
    let latest = pr.latest_run.as_ref();
    let waiting = overview.waiting.get(&pr.key).copied();
    // A skip says why nothing will happen; a review waiting out the quiet
    // period is newer news than the last run.
    let (label, color) = match (waiting, pr.latest_status()) {
        _ if pr.archived => ("archived".into(), Color::DarkGray),
        // A review, yours or a teammate's, cleared its request, but nobody
        // has approved it.
        _ if pr.request_cleared.is_some() => (REQUEST_CLEARED_LEAD.into(), Color::Yellow),
        _ if let Some(skip) = overview.skipped.get(&pr.key) => (skip.status(), Color::DarkGray),
        (Some(left), _) => (format!("waiting {}", countdown(left)), Color::DarkGray),
        // Nothing queued it: no run, or one that was dropped.
        (None, None | Some("superseded")) if pr.listed(&overview.manual_reviews) => {
            ("not queued".into(), Color::DarkGray)
        }
        (None, None) => ("waiting".into(), Color::DarkGray),
        (None, Some("queued")) if pr.held(&overview.manual_reviews) => {
            ("held".into(), Color::Yellow)
        }
        (None, Some("queued")) => ("queued".into(), Color::Yellow),
        (None, Some("running")) => ("running".into(), Color::Cyan),
        (None, Some("succeeded")) if latest.is_some_and(|r| r.no_update) => {
            ("no update".into(), Color::Green)
        }
        (None, Some("succeeded")) => ("drafted".into(), Color::Green),
        (None, Some(status @ ("failed" | "crashed"))) => (status.into(), Color::Red),
        (None, Some(other)) => (other.into(), Color::DarkGray),
    };
    let mut lines = vec![Line::from(vec![
        state_cell(pr.state, OWED_STATE_WIDTH),
        Span::styled(
            format!("{label:<w$} ", w = STATUS_WIDTH - 1),
            Style::new().fg(color),
        ),
        drafts(pr.pending_drafts),
        Span::raw(pr.key.url()),
        Span::raw("  "),
        optional_failing(pr.state),
        Span::raw(clean_title(&pr.title)),
        Span::raw(format!(" ({})", pr.author)).dim(),
    ])];
    // A hold with no review queued, whose head isn't checked yet, has
    // nothing waiting on it to say.
    if let Some(hold) = pr.claude_hold.as_ref().filter(|h| h.warns() || h.waits()) {
        let (text, style) = if hold.warns() {
            (
                format!(
                    "⚠ held for .claude ({}): its skills can run commands as you; reviews \
                     start only with r",
                    hold.paths().join("; ")
                ),
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        } else {
            (
                "checking this head for .claude changes; its review waits".to_owned(),
                Style::new().fg(Color::DarkGray),
            )
        };
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(OWED_STATE_WIDTH + STATUS_WIDTH)),
            Span::styled(text, style),
        ]));
    }
    // Only the latest run's error: an older failure a later run replaced
    // doesn't need attention.
    if let Some(error) = latest.and_then(|run| run.error.as_deref()) {
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(OWED_STATE_WIDTH + STATUS_WIDTH)),
            Span::styled(first_line(error), Style::new().fg(Color::Red)),
        ]));
    }
    dim_if_archived(ListItem::new(lines), pr.archived)
}

/// `m:ss`, or `h:mm:ss` from an hour up.
fn countdown(left: Duration) -> String {
    let secs = left.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

fn my_row(pr: &MyPr) -> ListItem<'_> {
    let state = if pr.archived {
        Span::styled(
            format!("{:<w$} ", "archived", w = MY_STATE_WIDTH - 1),
            Style::new().fg(Color::DarkGray),
        )
    } else {
        state_cell(pr.state, MY_STATE_WIDTH)
    };
    let mut spans = vec![
        state,
        drafts(pr.pending_drafts),
        Span::raw(pr.key.url()),
        Span::raw("  "),
    ];
    if pr.is_draft {
        spans.push("[draft] ".dim());
    }
    spans.push(optional_failing(pr.state));
    spans.push(Span::raw(clean_title(&pr.title)));
    dim_if_archived(ListItem::new(Line::from(spans)), pr.archived)
}

fn dim_if_archived(item: ListItem<'_>, archived: bool) -> ListItem<'_> {
    if archived {
        item.style(Style::new().add_modifier(Modifier::DIM))
    } else {
        item
    }
}

/// Before the title, since the state's column has no room for it: that only
/// checks that aren't required fail.
fn optional_failing(state: PrState) -> Span<'static> {
    let words = if state.optional_failing {
        "[optional ci failing] "
    } else {
        ""
    };
    words.dim()
}

/// A fixed-width pending draft count; blank when there are none.
/// Short, to leave the URL room at 80 columns: `✎3` for three.
fn drafts(n: u32) -> Span<'static> {
    let text = match n {
        0 => String::new(),
        n => format!("✎{n}"),
    };
    Span::styled(format!("{text:<3} "), Style::new().fg(Color::Magenta))
}

/// A `held` queued review (manual reviews) waits until you start it.
fn activity_row(activity: &Activity, held: bool) -> ListItem<'_> {
    let what = match &activity.kind {
        ActivityKind::Trigger(kind) => kind.replace('_', " "),
        ActivityKind::RunQueued { .. } if held => "review held".into(),
        ActivityKind::RunQueued { .. } => "review queued".into(),
        ActivityKind::RunStarted => "review started".into(),
        ActivityKind::RunFinished { status, .. } if status == "succeeded" => {
            "review drafted".into()
        }
        ActivityKind::RunFinished { status, .. } => format!("review {status}"),
    };
    // `at` is RFC 3339 UTC; the log pane's clock is UTC too.
    let time = activity.at.get(11..19).unwrap_or(&activity.at);
    let mut spans = vec![
        Span::raw(format!("{time}  ")).dim(),
        Span::raw(format!("{what:<18}")),
        Span::raw(activity.key.url()),
    ];
    if let ActivityKind::RunFinished {
        error: Some(error), ..
    } = &activity.kind
    {
        spans.push(Span::styled(
            format!("  {}", first_line(error)),
            Style::new().fg(Color::Red),
        ));
    }
    ListItem::new(Line::from(spans))
}

fn render_status(frame: &mut Frame<'_>, area: Rect, overview: &Overview, notice: Option<&str>) {
    let counts = &overview.counts;
    // A notice takes the whole line, so it isn't cut off at 80 columns.
    if let Some(notice) = notice {
        let notice = Span::styled(format!(" {notice}"), Style::new().fg(Color::Yellow));
        frame.render_widget(Paragraph::new(notice), area);
        return;
    }
    // The lists' own, as the panes show them.
    let pending: u32 = overview
        .owed
        .iter()
        .map(|pr| pr.pending_drafts)
        .chain(overview.mine.iter().map(|pr| pr.pending_drafts))
        .sum();
    // Runs move from the queue to running; held ones aren't counted. The
    // help spells them out, beside manual reviews and the sync status.
    let mut right = Vec::new();
    if let Some((words, failed)) = &overview.sync_beside {
        let color = if *failed { Color::Red } else { Color::Yellow };
        right.push(Span::styled(words.clone(), Style::new().fg(color)));
        right.push(Span::raw(" · "));
    }
    right.push(Span::raw(format!(
        "ai {}←{} · drafts {pending} ",
        counts.running, counts.queued
    )));
    let right = Line::from(right);
    let [left_area, right_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(u16::try_from(right.width()).unwrap_or(u16::MAX)),
    ])
    .areas(area);
    // The key hint makes room while a data tool runs, which may have opened a
    // page to log in on, while the poller works through a batch or fetches
    // comments something waits on, and leaves out the keys that open pages where
    // they would be cut off.
    let left = match overview.refreshing {
        _ if let Some(tool) = running_tool(&overview.going) => {
            Span::styled(tool, Style::new().fg(Color::Cyan))
        }
        Some(p) => Span::styled(
            format!(" refreshing {}/{}", p.done, p.total),
            Style::new().fg(Color::Cyan),
        ),
        None if overview.fetching_comments => {
            Span::styled(" fetching comments", Style::new().fg(Color::Cyan))
        }
        None => [
            " ? help · Enter dashboard · o GitHub · q quit",
            " ? help · Enter dashboard · q quit",
            " ? help · q quit",
        ]
        .into_iter()
        .find(|hint| hint.chars().count() < usize::from(left_area.width))
        .unwrap_or(" ? help · q quit")
        .dim(),
    };
    frame.render_widget(Paragraph::new(left), left_area);
    frame.render_widget(Paragraph::new(right), right_area);
}

/// The data tool that's running, after the key that shows what it says, and the
/// PR it's for.
fn running_tool(going: &[Going]) -> Option<String> {
    let running = |going: &&Going| matches!(going.stage, Stage::Running(_));
    let mut running = going.iter().filter(running);
    let one = running.next()?;
    let more = match running.count() {
        0 => String::new(),
        n => format!(" +{n}"),
    };
    Some(format!(" t {}{more} · {}", one.tool, one.key.url()))
}

const HELP: &[(&str, &str)] = &[
    ("q, Ctrl-C", "quit serve"),
    ("Tab, Shift-Tab", "next, previous pane"),
    ("w/p/a/l", "jump to owed, yours, activity, log"),
    ("z", "pane size: fit, full screen, collapsed"),
    ("Z", "every pane back to fit"),
    ("j/k, Down/Up", "move in the pane"),
    ("g/G, Home/End", "first, last row"),
    ("r", "review now"),
    ("x", "archive or unarchive the selected PR"),
    ("X", "show or hide archived PRs"),
    ("i", "skip PRs with titles like the selected one"),
    ("m", "turn manual reviews on or off"),
    ("e", "edit the config"),
    ("c", "chat with the agent that reviewed it"),
    ("Enter", "open it in the dashboard, or the index"),
    ("o", "open it on GitHub"),
    ("F", "refresh now: sync with GitHub"),
    ("Q", "the queue: K/J reorder, c cancel, S stale"),
    ("t", "tool outputs: what your data tools say"),
    ("?, Esc", "close this help"),
];

/// The keys, then what the status line leaves out: manual reviews, where
/// syncing stands, and the runs in words.
fn render_help(frame: &mut Frame<'_>, overview: &Overview) {
    let mut lines: Vec<Line<'_>> = HELP
        .iter()
        .map(|(keys, what)| {
            Line::from(vec![
                Span::raw(format!(" {keys:<16}")).bold(),
                Span::raw(*what),
            ])
        })
        .collect();
    lines.push(Line::raw(format!(" {}", status_details(overview))));
    // A failed sync's gist can be long: on a line of its own, a narrow
    // terminal cuts it rather than the counts.
    if failed_sync(overview) {
        lines.push(Line::raw(format!(" {}", overview.sync)));
    }
    lines.push(Line::raw(" Drafts are edited and submitted in the dashboard.").dim());
    // Wide enough for the details, however many profiles hold theirs.
    let widest = lines.iter().map(Line::width).max().unwrap_or(0) + 2;
    let width = u16::try_from(widest).unwrap_or(u16::MAX).max(62);
    render_popup_wide(frame, " Keys ", lines, width);
}

/// The status line's counts spelled out, after manual reviews while they
/// hold anything and where syncing stands, unless the last sync failed.
fn status_details(overview: &Overview) -> String {
    let counts = &overview.counts;
    let mut details = Vec::new();
    if let Some(badge) = overview.manual_reviews.badge() {
        details.push(badge);
    }
    if !failed_sync(overview) {
        details.push(overview.sync.clone());
    }
    details.push(format!(
        "{} queued · {} running",
        counts.queued, counts.running
    ));
    details.join(" · ")
}

/// Whether the last sync failed, which the help gives a line of its own.
fn failed_sync(overview: &Overview) -> bool {
    overview
        .sync_beside
        .as_ref()
        .is_some_and(|(_, failed)| *failed)
}

/// What `r` offers for a PR you owe, as the dashboard's Review now
/// decides.
fn owed_now(pr: &OwedReview, overview: &Overview) -> ReviewNow {
    pr.review_now(
        overview.skipped.get(&pr.key),
        &overview.manual_reviews,
        overview.waiting.contains_key(&pr.key),
    )
}

/// `r`'s card's line for the PR's `.claude` hold, warning as the
/// dashboard's card does, whatever it offers: an agent would load the PR's
/// own skills and agents. `y` starts one past all of it, so all of it is here,
/// if only as how many paths there are more: `None` if even that doesn't fit in
/// `room`, columns and lines.
fn claude_lines(
    hold: Option<&ClaudeHold>,
    now: &ReviewNow,
    room: (usize, usize),
) -> Option<Vec<Line<'static>>> {
    let Some(hold) = hold else {
        return Some(Vec::new());
    };
    let (columns, most) = room;
    let warn = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
    if !hold.warns() {
        let waits = *now == ReviewNow::Start(Why::Held);
        let first = " Its head must be checked for .claude changes first.";
        return Some(waits.then(|| Line::raw(first)).into_iter().collect());
    }
    if columns < LEAST_COLUMNS {
        return None;
    }
    let mut lines = Vec::new();
    if !hold.findings.is_empty() && !hold.only_beneath() {
        lines.push(" ⚠ It changes .claude: its skills can run commands as you.".to_owned());
    }
    if hold.any_beneath() {
        let base = hold.base.as_deref().unwrap_or("its base branch");
        let base = visible_text(base);
        lines.push(format!(
            " ⚠ {base} changes .claude: its skills can run commands as you. See trusted_bases."
        ));
    }
    if matches!(hold.head, HeadCheck::Failed(_)) {
        lines.push(" ⚠ Checking it for .claude changes failed: there may be more.".to_owned());
    }
    let fold = |line: &str| folded(line, columns);
    let mut lines: Vec<_> = lines.iter().flat_map(|line| fold(line)).collect();
    let all = hold.findings.len();
    // The rest are counted, which takes a line of its own while there are any.
    let rest = |listed: usize| match all - listed {
        0 => Vec::new(),
        1 if listed == 0 => fold("   1 path, which its page lists"),
        left if listed == 0 => fold(&format!("   {left} paths, which its page lists")),
        left => fold(&format!("   and {left} more, which its page lists")),
    };
    let mut paths = Vec::new();
    let mut listed = 0;
    for found in hold.findings.iter().take(MOST_PATHS) {
        let path = fold(&format!("   {}", found.finding));
        let needs = lines.len() + paths.len() + path.len() + rest(listed + 1).len();
        if needs > most {
            break;
        }
        paths.extend(path);
        listed += 1;
    }
    lines.extend(paths);
    lines.extend(rest(listed));
    let fits = lines.len() <= most;
    fits.then(|| lines.into_iter().map(|l| Line::styled(l, warn)).collect())
}

/// The most of a `.claude` hold's paths that `r`'s card lists.
const MOST_PATHS: usize = 5;

/// How wide the inside of `r`'s card must be to warn of a `.claude` hold.
const LEAST_COLUMNS: usize = 40;

/// Why `y` on such a card starts nothing.
const CRAMPED: &str = "not started: the terminal is too small to show what it's held for";

/// `line` in as many as a popup with `columns` inside needs to show the whole of
/// it, since it cuts off what's past its edge. Broken at a space where there's one.
fn folded(line: &str, columns: usize) -> Vec<String> {
    const INDENT: &str = "   ";
    // Where what no longer fits begins.
    let edge = |text: &str| {
        let mut wide = 0;
        let mut chars = text.char_indices();
        chars.find_map(|(at, c)| {
            wide += Span::raw(c.to_string()).width();
            (wide > columns).then_some(at)
        })
    };
    let mut lines = Vec::new();
    let mut rest = line.to_owned();
    while let Some(edge) = edge(&rest) {
        let space = rest[..edge]
            .rfind(' ')
            .filter(|at| !rest[..*at].trim().is_empty());
        let after = rest.split_off(space.unwrap_or(edge));
        lines.push(rest);
        rest = format!("{INDENT}{}", after.trim_start());
    }
    lines.push(rest);
    lines
}

/// What `r`'s card says before and after the PR's URL, for starting a
/// review `why`; `author` is the PR's.
fn start_words(why: &Why, author: &str) -> (String, Vec<String>) {
    match why {
        Why::Skipped(Skip::Reviewed { by, .. }) => (
            format!(" Already reviewed by {by}. Review"),
            vec![" anyway, at its current head? This spends tokens.".to_owned()],
        ),
        Why::Skipped(Skip::Approved) => (
            " Already approved by you. Review".into(),
            vec![" anyway, at its current head? This spends tokens.".into()],
        ),
        Why::Skipped(skip) => (
            format!(" Review this {}-skipped PR anyway,", skip.label()),
            vec![" at its current head? This spends tokens.".into()],
        ),
        Why::Failed => (
            " Rerun the review of".into(),
            vec![" at its current head? This spends tokens.".into()],
        ),
        Why::Cancelled => (
            " You cancelled the last review of".into(),
            vec![" — review it again? This spends tokens.".into()],
        ),
        Why::Held => (
            " Start the held review of".into(),
            vec![" now? This spends tokens.".into()],
        ),
        Why::MovedOn => (
            " Review the new head of".into(),
            vec![" resuming its last review if it can? This spends tokens.".into()],
        ),
        Why::Unreviewed => (
            " Review".into(),
            vec![" now, at its current head? This spends tokens.".into()],
        ),
        Why::Dropped => (
            " Review".into(),
            vec![
                " now, at its current head? No review of it is queued.".into(),
                " This spends tokens.".into(),
            ],
        ),
        Why::NotQueued => (
            " Nothing is queued for".into(),
            vec![
                format!(" {author} isn't in auto_review_authors."),
                " Review it now, at its current head? This spends tokens.".into(),
            ],
        ),
    }
}

/// `r`'s card, worded as the dashboard's Review now card is; `owed` is the
/// PR's entry among the reviews you owe, for the heads it names. `false` if there
/// was no room for what holds it, which it says instead.
fn render_confirm(
    frame: &mut Frame<'_>,
    pr: &PrKey,
    now: &ReviewNow,
    owed: Option<&OwedReview>,
) -> bool {
    let short = |sha: &str| sha.chars().take(8).collect::<String>();
    let head = owed.map_or_default(|o| short(&o.head_sha));
    let author = owed.map_or("its author", |o| o.author.as_str());
    let reviewed = owed
        .and_then(|o| o.latest_run.as_ref())
        .map_or_default(|run| short(&run.head_sha));
    // The popup doesn't wrap: each line fits its width.
    let (first, rest): (String, Vec<String>) = match now {
        ReviewNow::Start(why) => start_words(why, author),
        ReviewNow::Coming(coming) => {
            let sha = if *coming == Coming::Waiting {
                head
            } else {
                reviewed
            };
            let state = if *coming == Coming::Checking {
                // Too long for one line.
                vec![
                    " is already waiting until its head is checked".into(),
                    " for .claude changes. There's nothing to start.".into(),
                ]
            } else {
                vec![
                    format!(" is already {}.", coming.as_str()),
                    " There's nothing to start.".into(),
                ]
            };
            (format!(" A review of {sha} of"), state)
        }
        ReviewNow::Revise if owed.is_some_and(|o| o.head_runs.revisable) => (
            " Review this again?".into(),
            vec![
                format!(" It hasn't changed since the review at {head}."),
                " Revise that review with an instruction on the".into(),
                " dashboard: Agent… on its PR page.".into(),
            ],
        ),
        // As the dashboard's card says.
        ReviewNow::Revise => (
            " Review this again?".into(),
            vec![
                format!(" It hasn't changed since the review at {head}."),
                " That review has no agent session to resume, so".into(),
                " there's nothing to start.".into(),
            ],
        ),
        ReviewNow::Yours => (
            " Nothing to start for".into(),
            vec![
                " It's your own PR: drafting replies to its feedback".into(),
                " isn't built yet.".into(),
            ],
        ),
        ReviewNow::Nothing => (" Nothing to start for".into(), Vec::new()),
    };
    let keys = if now.starts() {
        vec![
            Span::raw(" y").bold(),
            Span::raw(" review now · any other key cancels"),
        ]
    } else {
        vec![Span::raw(" any key closes")]
    };
    let mut lines = vec![Line::raw(first), Line::raw(format!(" {}", pr.url()))];
    lines.extend(rest.into_iter().map(Line::raw));
    let hold = owed.and_then(|o| o.claude_hold.as_ref());
    let inside = |outside: u16| usize::from(outside.saturating_sub(2));
    let (width, height) = (frame.area().width.min(POPUP), frame.area().height);
    // Besides them there's a blank line and the keys.
    let left = inside(height).saturating_sub(lines.len() + 2);
    let claude = claude_lines(hold, now, (inside(width), left));
    let fits = claude.is_some();
    if let Some(claude) = claude {
        lines.extend(claude);
        lines.extend([Line::raw(""), Line::from(keys)]);
    } else {
        lines = vec![
            Line::raw(" Held for .claude. The terminal is"),
            Line::raw(" too small to show what for."),
            Line::raw(" Any key closes."),
        ];
    }
    render_popup(frame, " Review now ", lines);
    fits
}

fn render_confirm_quit(frame: &mut Frame<'_>, running: &[PrKey]) {
    let mut lines = vec![Line::raw(" Exiting will cancel these running tasks:")];
    lines.extend(
        running
            .iter()
            .map(|pr| Line::raw(format!(" · {} — reviewing", pr.url()))),
    );
    lines.push(Line::raw(" They run again on the next start.").dim());
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        Span::raw(" Enter/y").bold(),
        Span::raw(" exit · any other key stays"),
    ]));
    render_popup(frame, " Exit? ", lines);
}

fn render_confirm_automatic(frame: &mut Frame<'_>, held: u32) {
    let reviews = if held == 1 { "review" } else { "reviews" };
    let lines = vec![
        Line::raw(format!(" {held} held {reviews} will start. Continue?")),
        Line::raw(" Turning manual reviews off runs what's queued by itself,"),
        Line::raw(" runner.max_concurrent at a time. This spends tokens."),
        Line::raw(""),
        Line::from(vec![
            Span::raw(" y").bold(),
            Span::raw(" turn them off · any other key cancels"),
        ]),
    ];
    render_popup(frame, " Manual reviews off? ", lines);
}

/// How wide a popup is, its border included.
const POPUP: u16 = 62;

fn render_popup(frame: &mut Frame<'_>, title: &str, lines: Vec<Line<'_>>) {
    render_popup_wide(frame, title, lines, POPUP);
}

/// [`render_popup`] `width` columns wide, borders included.
fn render_popup_wide(frame: &mut Frame<'_>, title: &str, lines: Vec<Line<'_>>, width: u16) {
    let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let area = frame
        .area()
        .centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        area,
    );
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};
    use sanic_core::state::{Approval, Checks, Feedback};
    use sanic_core::{
        hold::{ClaudeFinding, Finding},
        pr::PrKey,
        repo::RepoName,
        reviewers::ClearedBy,
    };
    use sanic_store::LatestRun;

    use super::*;
    use crate::poll::tests::NoCheckouts;

    fn pr(repo: &str, number: u32) -> PrKey {
        PrKey {
            repo: RepoName::parse(repo).unwrap(),
            number,
        }
    }

    fn latest(status: &str, error: Option<&str>) -> LatestRun {
        LatestRun {
            id: 1,
            status: status.into(),
            profile: "default".into(),
            head_sha: "h1".into(),
            kind: sanic_core::run::RunKind::Review,
            error: error.map(Into::into),
            no_update: false,
            start_after_check: false,
        }
    }

    /// An owed review with no runs.
    fn owed(repo: &str, number: u32, title: &str, author: &str) -> OwedReview {
        OwedReview {
            key: pr(repo, number),
            title: title.into(),
            body: format!("{title}, in detail."),
            author: author.into(),
            profile: "default".into(),
            is_draft: false,
            archived: false,
            head_sha: "h1".into(),
            head_reviewers: vec![],
            chat_run: None,
            state: PrState::default(),
            latest_run: None,
            pending_drafts: 0,
            claude_hold: None,
            head_runs: sanic_store::HeadRuns::default(),
            hand_started: false,
            request_cleared: None,
            approved_by_me: false,
            review_requested: false,
            in_open_label: false,
            listed_author: false,
        }
    }

    /// One of your PRs with nothing going on.
    fn my(repo: &str, number: u32, title: &str) -> MyPr {
        MyPr {
            key: pr(repo, number),
            title: title.into(),
            is_draft: false,
            archived: false,
            pending_drafts: 0,
            chat_run: None,
            state: PrState::default(),
        }
    }

    fn overview() -> Overview {
        Overview {
            owed: vec![
                OwedReview {
                    latest_run: Some(latest("succeeded", None)),
                    state: PrState {
                        approval: Approval::Approved(Checks::Pending),
                        ..PrState::default()
                    },
                    pending_drafts: 3,
                    ..owed("org/api", 481, "Retry webhook deliveries", "alice")
                },
                owed("org/api", 490, "build(deps): bump tokio", "dependabot"),
                OwedReview {
                    latest_run: Some(latest("queued", None)),
                    state: PrState {
                        unanswered: 2,
                        ..PrState::default()
                    },
                    ..owed("org/web", 77, "Fix login flake", "bob")
                },
                owed("org/web", 78, "Bump serde", "dana"),
                OwedReview {
                    latest_run: Some(latest(
                        "crashed",
                        Some("index out of bounds\nat src/lib.rs"),
                    )),
                    ..owed("org/web", 79, "Cache avatars", "carol")
                },
            ],
            mine: vec![
                MyPr {
                    state: PrState {
                        approval: Approval::ChangesRequested,
                        unanswered: 1,
                        mine: true,
                        feedback: Feedback::Commented,
                        ..PrState::default()
                    },
                    ..my("org/api", 470, "Speed up search")
                },
                MyPr {
                    is_draft: true,
                    state: PrState {
                        approval: Approval::Mergeable,
                        mine: true,
                        ..PrState::default()
                    },
                    ..my("org/web", 80, "New settings page")
                },
                MyPr {
                    archived: true,
                    ..my("org/web", 60, "Abandoned experiment")
                },
            ],
            activity: vec![
                Activity {
                    at: "2026-09-23T16:36:00.000Z".into(),
                    key: pr("org/web", 79),
                    kind: ActivityKind::RunFinished {
                        status: "crashed".into(),
                        error: Some("index out of bounds\nat src/lib.rs".into()),
                    },
                },
                Activity {
                    at: "2026-09-23T16:35:10.120Z".into(),
                    key: pr("org/api", 481),
                    kind: ActivityKind::RunFinished {
                        status: "succeeded".into(),
                        error: None,
                    },
                },
                Activity {
                    at: "2026-09-23T16:33:02.004Z".into(),
                    key: pr("org/api", 481),
                    kind: ActivityKind::RunStarted,
                },
                Activity {
                    at: "2026-09-23T16:33:01.500Z".into(),
                    key: pr("org/api", 481),
                    kind: ActivityKind::Trigger("review_requested".into()),
                },
            ],
            // The held one is in neither the status line nor the help.
            counts: RunCounts {
                queued: 1,
                held: 2,
                running: 0,
            },
            sync: "synced 3m ago".into(),
            sync_beside: None,
            waiting: HashMap::from([(pr("org/web", 78), Duration::from_secs(100))]),
            profiles: vec!["default".into(), "ring".into()],
            keys: Keys::Emacs,
            skipped: HashMap::from([(
                pr("org/api", 490),
                Skip::Title {
                    pattern: "build(deps)*".into(),
                },
            )]),
            ..Overview::default()
        }
    }

    /// With manual reviews on, "Fix login flake"'s queued review is held.
    fn app(manual_reviews: bool) -> App {
        let mut app = App::new();
        app.set_overview(Overview {
            manual_reviews: ManualReviews::runner(manual_reviews),
            ..overview()
        });
        app.set_logs(
            vec![
                "16:33:00  INFO watching GitHub user=me".into(),
                "16:35:10  INFO refresh{url=https://github.com/org/api/pull/481}: summary".into(),
            ],
            0,
        );
        app
    }

    fn draw(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Presses a key that isn't meant to quit.
    fn press(app: &mut App, code: KeyCode) {
        assert_eq!(app.handle_key(key(code)), Flow::Continue);
    }

    #[test]
    fn renders_at_80_columns() {
        insta::assert_snapshot!(draw(&mut app(false), 80, 34).backend());
    }

    #[test]
    fn manual_reviews_hold_and_help_overlay() {
        let mut app = app(true);
        press(&mut app, KeyCode::Char('?'));
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
    }

    #[test]
    fn empty_panes_say_so() {
        let mut app = App::new();
        insta::assert_snapshot!(draw(&mut app, 80, 16).backend());
    }

    #[test]
    fn keys_move_focus_and_selection_and_quit() {
        let mut app = app(false);
        assert_eq!(app.focus, Pane::Owed);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        // Stops at the last row.
        assert_eq!(app.lists[Pane::Owed.index()].selected(), Some(4));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.lists[Pane::Owed.index()].selected(), Some(3));

        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.focus, Pane::Log);
        assert!(app.follow_log);
        press(&mut app, KeyCode::Up);
        assert!(!app.follow_log);
        assert_eq!(app.lists[Pane::Log.index()].selected(), Some(0));
        // New lines don't move a log you've scrolled up in.
        app.set_logs(vec!["a".into(), "b".into(), "c".into()], 0);
        assert_eq!(app.lists[Pane::Log.index()].selected(), Some(0));
        press(&mut app, KeyCode::Down);
        // Dropping old lines keeps you on the line you were reading.
        app.set_logs(vec!["b".into(), "c".into(), "d".into()], 1);
        assert_eq!(app.lists[Pane::Log.index()].selected(), Some(0));
        press(&mut app, KeyCode::End);
        assert!(app.follow_log);
        app.set_logs(vec!["b".into(), "c".into(), "d".into(), "e".into()], 1);
        assert_eq!(app.lists[Pane::Log.index()].selected(), Some(3));

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Pane::Owed);
        // A shrinking list keeps the selection in range.
        let mut fewer = overview();
        fewer.owed.clear();
        app.set_overview(fewer);
        assert_eq!(app.lists[Pane::Owed.index()].selected(), None);

        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.overlay, Some(Overlay::Help));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.overlay, None);

        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Flow::Quit
        );
        assert_eq!(app.handle_key(key(KeyCode::Char('q'))), Flow::Quit);
    }

    #[test]
    fn r_asks_before_rerunning_a_failed_or_crashed_review() {
        let mut app = app(false);
        let mut revisable = overview();
        revisable.owed[0].head_runs = sanic_store::HeadRuns {
            reviewed: true,
            revisable: true,
        };
        app.set_overview(revisable);
        // The first row's latest run succeeded on its head: revising it
        // takes an instruction, which only the dashboard asks for.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/api", 481),
                now: ReviewNow::Revise,
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(
            screen.contains("Revise that review with an instruction on the"),
            "{screen}"
        );
        // `y` starts nothing; any key closes it.
        assert_eq!(app.handle_key(key(KeyCode::Char('y'))), Flow::Continue);
        assert_eq!(app.overlay, None);
        // Without an agent session there's nothing to revise, as the
        // dashboard says.
        let mut bare = app.overview.clone();
        bare.owed[0].head_runs.revisable = false;
        let mut sessionless = App::new();
        sessionless.set_overview(bare);
        press(&mut sessionless, KeyCode::Char('j'));
        press(&mut sessionless, KeyCode::Char('r'));
        let screen = draw(&mut sessionless, 80, 24).backend().to_string();
        assert!(screen.contains("no agent session to resume"), "{screen}");
        assert!(!screen.contains("Agent…"), "{screen}");

        press(&mut app, KeyCode::End);
        assert_eq!(app.notice, None);
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 79),
                now: ReviewNow::Start(Why::Failed),
            })
        );
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
        // Anything but `y` cancels.
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(app.overlay, None);

        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::Rerun(pr("org/web", 79), Shown::default()))
        );
        assert_eq!(app.overlay, None);

        // On your own PRs it says why there's nothing to start.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        let Some(Overlay::ConfirmRerun { now, .. }) = &app.overlay else {
            panic!("{:?}", app.overlay)
        };
        assert_eq!(*now, ReviewNow::Yours);
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(screen.contains("It's your own PR"), "{screen}");
        assert_eq!(app.handle_key(key(KeyCode::Char('y'))), Flow::Continue);
        // Elsewhere, a hint.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(app.overlay, None);
        assert_eq!(app.notice.as_deref(), Some(RERUN_HINT));
    }

    #[test]
    fn r_asks_before_reviewing_a_head_the_pr_moved_on_to() {
        let mut app = App::new();
        let mut overview = Overview::default();
        overview.owed.push(OwedReview {
            latest_run: Some(LatestRun {
                head_sha: "h0".into(),
                ..latest("succeeded", None)
            }),
            ..owed("org/web", 82, "Moved on", "erin")
        });
        app.set_overview(overview.clone());
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 82),
                now: ReviewNow::Start(Why::MovedOn),
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(screen.contains("Review the new head of"), "{screen}");

        // Not while a review of the new head waits out the quiet period.
        let mut app = App::new();
        overview
            .waiting
            .insert(pr("org/web", 82), Duration::from_secs(30));
        app.set_overview(overview);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 82),
                now: ReviewNow::Coming(Coming::Waiting),
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(screen.contains("A review of h1 of"), "{screen}");
        assert!(
            screen.contains("is already waiting for the PR to go quiet."),
            "{screen}"
        );
        assert_eq!(app.handle_key(key(KeyCode::Char('y'))), Flow::Continue);
    }

    #[test]
    fn skips_outrank_waiting_and_runs() {
        let mut app = App::new();
        let mut overview = Overview::default();
        overview.owed.push(OwedReview {
            is_draft: true,
            latest_run: Some(latest("failed", None)),
            ..owed("org/web", 81, "Try things", "erin")
        });
        overview
            .waiting
            .insert(pr("org/web", 81), Duration::from_secs(30));
        overview.skipped.insert(pr("org/web", 81), Skip::Draft);
        app.set_overview(overview);
        let terminal = draw(&mut app, 80, 12);
        let row: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 1)].symbol().to_owned())
            .collect();
        assert!(row.starts_with("│—         skipped: draft "), "{row}");
    }

    /// What `Overview::load` reads, with no skip rules.
    fn shared(clock: Arc<dyn Clock>, window: watch::Receiver<Option<u32>>) -> Shared {
        Shared {
            me: "me".into(),
            manual_reviews: watch::channel(ManualReviews::default()).1,
            keys: watch::channel(None).1,
            ignore_authors: watch::channel(Vec::new()).1,
            guessed_keys: Keys::Emacs,
            logs: LogLines::default(),
            due: watch::channel(DueTimes::new()).1,
            skips: watch::channel(SkipRules::default()).1,
            window,
            progress: watch::channel(None).1,
            detailing: watch::channel(HashSet::new()).1,
            paused: watch::channel(None).1,
            // Nothing here counts, so it's never called.
            github: Arc::new(
                sanic_github::Client::new(
                    "http://127.0.0.1:1",
                    sanic_github::Token::new("t".into()),
                )
                .unwrap(),
            ),
            clock,
            requests: mpsc::unbounded_channel().0,
            config_path: PathBuf::new(),
            resolver: Arc::new(NoCheckouts),
            data_dir: PathBuf::new(),
            runtime: tokio::runtime::Runtime::new().unwrap().handle().clone(),
            front: crate::front::front().0,
            dashboard: String::new(),
            opener: Arc::new(Opened::default()),
            syncs: Syncs::default_for_tests(),
        }
    }

    #[test]
    fn prs_quiet_for_longer_than_the_window_are_left_out() {
        struct FixedClock;
        impl Clock for FixedClock {
            fn now(&self) -> std::time::SystemTime {
                // 2026-09-23T16:33:51Z.
                std::time::UNIX_EPOCH + Duration::from_secs(1_790_181_231)
            }
        }
        let mut store = Store::open_in_memory().unwrap();
        for (number, updated) in [(1, "2026-09-01T00:00:00Z"), (2, "2026-09-20T00:00:00Z")] {
            let snapshot = sanic_core::pr::PrSnapshot {
                stack: None,
                key: pr("org/repo", number),
                title: "t".into(),
                body: String::new(),
                url: String::new(),
                author: "alice".into(),
                head_sha: "h".into(),
                base_sha: "b".into(),
                is_draft: false,
                review_requested: true,
                requested_teams: vec![],
                request_events: vec![],
                asked_at: None,
                head_ref: None,
                base_ref: None,
                commits: None,
                reviews: vec![],
                threads: vec![],
                files: None,
                updated_at: Some(updated.into()),
                review_decision: None,
                merge_state: None,
                checks: None,
                required_checks: None,
                in_progress: None,
                last_push: None,
                threads_complete: false,
                listed_author: false,
            };
            store.record_whole(&snapshot, "me", "p", &[]).unwrap();
            store
                .record_check(
                    &snapshot.key,
                    &snapshot.base_sha,
                    &snapshot.head_sha,
                    Ok(&[]),
                )
                .unwrap();
        }
        let (window_tx, window) = watch::channel(Some(14));
        let shared = shared(Arc::new(FixedClock), window);
        let owed = |shared: &Shared| -> Vec<u32> {
            let overview = Overview::load(&store, shared).unwrap();
            overview.owed.iter().map(|pr| pr.key.number).collect()
        };
        assert_eq!(owed(&shared), [2]);
        window_tx.send_replace(None);
        assert_eq!(owed(&shared), [1, 2]);

        // The ignore editor's keys: the config's, else the guess.
        let (keys_tx, keys) = watch::channel(None);
        let shared = Shared {
            keys,
            guessed_keys: Keys::Vi,
            ..shared
        };
        let keys = |shared: &Shared| Overview::load(&store, shared).unwrap().keys;
        assert_eq!(keys(&shared), Keys::Vi);
        keys_tx.send_replace(Some(Keys::Emacs));
        assert_eq!(keys(&shared), Keys::Emacs);
    }

    #[test]
    fn prs_by_skipped_authors_are_left_off_the_reviews_you_owe() {
        let mut store = Store::open_in_memory().unwrap();
        for (number, author) in [(1, "dependabot"), (2, "alice")] {
            let snapshot = sanic_core::pr::PrSnapshot {
                stack: None,
                key: pr("org/repo", number),
                title: "t".into(),
                body: String::new(),
                url: String::new(),
                author: author.into(),
                head_sha: "h".into(),
                base_sha: "b".into(),
                is_draft: false,
                review_requested: true,
                requested_teams: vec![],
                request_events: vec![],
                asked_at: None,
                head_ref: None,
                base_ref: None,
                commits: None,
                reviews: vec![],
                threads: vec![],
                files: None,
                updated_at: None,
                review_decision: None,
                merge_state: None,
                checks: None,
                required_checks: None,
                in_progress: None,
                last_push: None,
                threads_complete: false,
                listed_author: false,
            };
            store.record_whole(&snapshot, "me", "p", &[]).unwrap();
            store
                .record_check(
                    &snapshot.key,
                    &snapshot.base_sha,
                    &snapshot.head_sha,
                    Ok(&[]),
                )
                .unwrap();
        }
        let request = store.review_request(&pr("org/repo", 1)).unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        let result = sanic_core::run::ReviewResult {
            summary: "s".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::Comment,
            comments: vec![],
            session_id: None,
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(run.id, &result).unwrap();
        let config = sanic_core::config::Config::parse(
            "[review_requests]\nauthors = [\"*\", \"!dependabot\"]\n\
             [profile.p]\nrepos = [{ github = \"org\" }]\n",
            std::path::Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        let (skips_tx, skips) = watch::channel(config.skip_rules());
        let shared = Shared {
            skips,
            ..shared(
                Arc::new(sanic_core::clock::SystemClock),
                watch::channel(None).1,
            )
        };
        let owed = || -> (Vec<u32>, u32) {
            let overview = Overview::load(&store, &shared).unwrap();
            let pending = overview.owed.iter().map(|pr| pr.pending_drafts).sum();
            let owed = overview.owed.iter().map(|pr| pr.key.number).collect();
            (owed, pending)
        };
        assert_eq!(owed(), (vec![2], 0));
        skips_tx.send_replace(SkipRules::default());
        assert_eq!(owed(), (vec![1, 2], 1));
    }

    #[test]
    fn the_status_bar_counts_a_refresh_batch() {
        let mut app = app(false);
        let mut overview = overview();
        overview.refreshing = Some(Progress {
            done: 37,
            total: 264,
        });
        app.set_overview(overview);
        let terminal = draw(&mut app, 80, 24);
        let row: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 23)].symbol().to_owned())
            .collect();
        assert!(row.starts_with(" refreshing 37/264 "), "{row}");
    }

    #[test]
    fn the_status_bar_says_while_comments_something_waits_on_are_fetched() {
        let mut app = app(false);
        let mut overview = overview();
        overview.fetching_comments = true;
        app.set_overview(overview);
        let terminal = draw(&mut app, 80, 24);
        let row: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 23)].symbol().to_owned())
            .collect();
        assert!(row.starts_with(" fetching comments "), "{row}");
    }

    #[test]
    fn the_status_bar_counts_the_drafts_the_panes_show() {
        let mut app = App::new();
        let mut overview = Overview::default();
        overview.owed.push(OwedReview {
            pending_drafts: 2,
            ..owed("org/web", 82, "Tidy the logs", "erin")
        });
        overview.mine.push(MyPr {
            pending_drafts: 1,
            ..my("org/web", 83, "Speed up search")
        });
        overview.mine.push(MyPr {
            archived: true,
            pending_drafts: 4,
            ..my("org/web", 84, "Abandoned experiment")
        });
        app.set_overview(overview);
        let status = |app: &mut App| -> String {
            let terminal = draw(app, 80, 24);
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, 23)].symbol().to_owned())
                .collect()
        };
        let row = status(&mut app);
        assert!(row.ends_with(" · drafts 3 "), "{row}");
        // The archived one's are counted once X shows it.
        press(&mut app, KeyCode::Char('X'));
        app.notice = None;
        let row = status(&mut app);
        assert!(row.ends_with(" · drafts 7 "), "{row}");
    }

    #[test]
    fn the_status_line_counts_runs_as_ai_and_keeps_a_sync_held_back() {
        let mut app = App::new();
        app.set_overview(Overview {
            counts: RunCounts {
                queued: 2,
                held: 5,
                running: 1,
            },
            sync: "paused for 12m".into(),
            sync_beside: Some(("paused for 12m".into(), false)),
            ..Overview::default()
        });
        let row = |app: &mut App| -> String {
            let terminal = draw(app, 80, 24);
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, 23)].symbol().to_owned())
                .collect()
        };
        let line = row(&mut app);
        assert!(
            line.ends_with(" paused for 12m · ai 1←2 · drafts 0 "),
            "{line}"
        );
        press(&mut app, KeyCode::Char('?'));
        let help = draw(&mut app, 80, 24).backend().to_string();
        assert!(
            help.contains(" paused for 12m · 2 queued · 1 running "),
            "{help}"
        );
        assert!(!help.contains('5'), "held runs aren't counted: {help}");
    }

    /// A failed sync shows in red beside the counts, and its gist in the
    /// help.
    #[test]
    fn a_failed_sync_shows_on_the_status_line_and_its_gist_in_the_help() {
        let status = sanic_web::SyncStatus::Failed {
            why: "searching review requests: connection refused".into(),
            synced: Some(Duration::from_mins(3)),
        };
        let mut app = App::new();
        app.set_overview(Overview {
            sync: status.words(std::time::SystemTime::UNIX_EPOCH),
            sync_beside: status.beside().map(|words| (words, status.is_failure())),
            ..Overview::default()
        });
        let terminal = draw(&mut app, 80, 24);
        let buffer = terminal.backend().buffer();
        let line: String = (0..80)
            .map(|x| buffer[(x, 23)].symbol().to_owned())
            .collect();
        assert!(
            line.ends_with(" sync failed · ai 0←0 · drafts 0 "),
            "{line}"
        );
        let at = line[..line.find("sync failed").unwrap()].chars().count();
        let at = u16::try_from(at).unwrap();
        assert_eq!(buffer[(at, 23)].fg, Color::Red);
        press(&mut app, KeyCode::Char('?'));
        let help = draw(&mut app, 100, 24).backend().to_string();
        assert!(
            help.contains(
                " sync failed: searching review requests: connection refused · synced 3m ago"
            ),
            "{help}"
        );

        // A gist wider than the terminal is cut; the counts aren't.
        let status = sanic_web::SyncStatus::Failed {
            why: "x".repeat(160),
            synced: None,
        };
        app.set_overview(Overview {
            sync: status.words(std::time::SystemTime::UNIX_EPOCH),
            sync_beside: status.beside().map(|words| (words, status.is_failure())),
            ..Overview::default()
        });
        let help = draw(&mut app, 80, 24).backend().to_string();
        assert!(help.contains(" 0 queued · 0 running"), "{help}");
        assert!(help.contains(" sync failed: xxx"), "{help}");
    }

    #[test]
    fn a_profile_holding_its_own_reviews_is_named_and_only_its_prs_read_held() {
        let mut app = App::new();
        let mut overview = Overview {
            manual_reviews: ManualReviews {
                runner: false,
                overrides: vec![("ring".into(), true), ("docs".into(), false)],
                ..ManualReviews::default()
            },
            sync: "synced 3m ago".into(),
            ..Overview::default()
        };
        for (number, profile, title) in [(90, "ring", "Alpha"), (91, "default", "Beta")] {
            overview.owed.push(OwedReview {
                profile: profile.into(),
                latest_run: Some(LatestRun {
                    profile: profile.into(),
                    ..latest("queued", None)
                }),
                ..owed("org/web", number, title, "erin")
            });
            overview.activity.push(Activity {
                at: "2026-09-23T16:36:00.000Z".into(),
                key: pr("org/web", number),
                kind: ActivityKind::RunQueued {
                    profile: profile.into(),
                    author: "alice".into(),
                },
            });
        }
        app.set_overview(overview);
        let terminal = draw(&mut app, 100, 24);
        let screen = terminal.backend().to_string();
        let line = |needle: &str| {
            screen
                .lines()
                .find(|line| line.contains(needle))
                .unwrap_or_default()
                .to_owned()
        };
        // The status line leaves the badge to the help.
        assert!(!line("drafts").contains("manual reviews"), "{screen}");
        assert!(line("Alpha").contains("held"), "{screen}");
        assert!(line("Beta").contains("queued"), "{screen}");
        assert!(line("review held").contains("pull/90"), "{screen}");
        assert!(line("review queued").contains("pull/91"), "{screen}");
        press(&mut app, KeyCode::Char('?'));
        let help = draw(&mut app, 100, 24).backend().to_string();
        assert!(
            help.contains(" manual reviews: ring · synced 3m ago · 0 queued · 0 running"),
            "{help}"
        );
    }

    #[test]
    fn queued_reviews_read_as_held_under_manual_reviews() {
        let queued = |manual: bool| {
            let mut app = App::new();
            let mut overview = Overview {
                manual_reviews: ManualReviews::runner(manual),
                ..Overview::default()
            };
            overview.activity.push(Activity {
                at: "2026-09-23T16:36:00.000Z".into(),
                key: pr("org/web", 79),
                kind: ActivityKind::RunQueued {
                    profile: "default".into(),
                    author: "alice".into(),
                },
            });
            app.set_overview(overview);
            draw(&mut app, 80, 16).backend().to_string()
        };
        assert!(queued(true).contains("review held "), "{}", queued(true));
        assert!(
            queued(false).contains("review queued "),
            "{}",
            queued(false)
        );

        // One that has since started isn't held.
        let mut app = App::new();
        let mut overview = Overview {
            manual_reviews: ManualReviews::runner(true),
            ..Overview::default()
        };
        for (at, kind) in [
            ("2026-09-23T16:37:00.000Z", ActivityKind::RunStarted),
            (
                "2026-09-23T16:36:00.000Z",
                ActivityKind::RunQueued {
                    profile: "default".into(),
                    author: "alice".into(),
                },
            ),
        ] {
            overview.activity.push(Activity {
                at: at.into(),
                key: pr("org/web", 79),
                kind,
            });
        }
        app.set_overview(overview);
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(screen.contains("review queued "), "{screen}");
        assert!(!screen.contains("review held "), "{screen}");
    }

    #[test]
    fn a_reviewed_head_says_who_and_r_still_reviews_it() {
        let mut app = App::new();
        let mut overview = Overview::default();
        overview
            .owed
            .push(owed("org/web", 82, "Tidy the logs", "erin"));
        let reviewed = Skip::Reviewed {
            by: sanic_core::skip::ReviewedBy::new("me", &["alice".into(), "me".into()]).unwrap(),
            head: "h1".into(),
        };
        overview.skipped.insert(pr("org/web", 82), reviewed.clone());
        app.set_overview(overview);
        let screen = draw(&mut app, 80, 16).backend().to_string();
        assert!(screen.contains("reviewed by you, alice"), "{screen}");

        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 82),
                now: ReviewNow::Start(Why::Skipped(reviewed)),
            })
        );
        let screen = draw(&mut app, 80, 16).backend().to_string();
        assert!(
            screen.contains("Already reviewed by you, alice. Review"),
            "{screen}"
        );
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::Rerun(pr("org/web", 82), Shown::default()))
        );
    }

    #[test]
    fn approved_by_you_shows_as_the_skip() {
        let mut app = App::new();
        let mut overview = Overview::default();
        overview
            .owed
            .push(owed("org/web", 82, "Tidy the logs", "erin"));
        overview.skipped.insert(pr("org/web", 82), Skip::Approved);
        app.set_overview(overview);
        let screen = draw(&mut app, 80, 16).backend().to_string();
        assert!(screen.contains("approved by you"), "{screen}");

        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 82),
                now: ReviewNow::Start(Why::Skipped(Skip::Approved)),
            })
        );
        let screen = draw(&mut app, 80, 16).backend().to_string();
        assert!(
            screen.contains("Already approved by you. Review"),
            "{screen}"
        );
    }

    #[test]
    fn countdowns_are_minutes_and_seconds_or_hours() {
        assert_eq!(countdown(Duration::from_secs(100)), "1:40");
        assert_eq!(countdown(Duration::from_secs(5)), "0:05");
        assert_eq!(countdown(Duration::from_secs(3725)), "1:02:05");
    }

    #[test]
    fn x_archives_and_capital_x_shows_archived_prs() {
        let mut app = app(false);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.overview.mine.len(), 2, "the archived one is hidden");
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.handle_key(key(KeyCode::Char('x'))),
            Flow::Request(Request::Archive {
                key: pr("org/api", 470),
                archived: true,
            })
        );
        assert_eq!(app.overview.mine.len(), 1);
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("archived https://")
        );

        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.overview.mine.len(), 3);
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
        press(&mut app, KeyCode::End);
        assert_eq!(
            app.handle_key(key(KeyCode::Char('x'))),
            Flow::Request(Request::Archive {
                key: pr("org/web", 60),
                archived: false,
            })
        );

        // Nothing to archive in the other panes.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.handle_key(key(KeyCode::Char('x'))), Flow::Continue);
        assert_eq!(app.notice.as_deref(), Some("x archives the selected PR"));
    }

    #[test]
    fn r_reviews_a_skipped_pr_anyway() {
        let mut app = app(false);
        // The second row is skipped by title.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/api", 490),
                now: ReviewNow::Start(Why::Skipped(Skip::Title {
                    pattern: "build(deps)*".into(),
                })),
            })
        );
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::Rerun(pr("org/api", 490), Shown::default()))
        );
    }

    #[test]
    fn i_edits_a_title_glob_and_picks_where_it_goes() {
        let mut app = app(false);
        // The skipped dependabot PR.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.overlay, Some(Overlay::Ignore(_))));
        // Edit "build(deps): bump tokio" down to "build(deps)*"; typing
        // `q` or `j` goes into the pattern rather than quitting or moving.
        for _ in 0.."): bump tokio".len() {
            press(&mut app, KeyCode::Backspace);
        }
        press(&mut app, KeyCode::Char(')'));
        press(&mut app, KeyCode::Char('*'));
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));
        insta::assert_snapshot!("ignore_target", draw(&mut app, 80, 24).backend());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Flow::AddSkipTitle {
                pattern: "build(deps)*".into(),
                profile: Some("default".into()),
            }
        );
        assert_eq!(app.overlay, None);

        // An invalid glob can't be saved, and Esc cancels.
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            Flow::Continue
        );
        press(&mut app, KeyCode::Char('['));
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.overlay, Some(Overlay::Ignore(_))));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.overlay, None);
    }

    #[test]
    fn an_unchecked_head_says_it_waits_only_while_a_review_waits() {
        let mut app = App::new();
        let overview = |latest_run, queued| Overview {
            owed: vec![OwedReview {
                latest_run,
                claude_hold: Some(ClaudeHold {
                    base: None,
                    findings: Vec::new(),
                    head: HeadCheck::Pending,
                    queued,
                    outdated: false,
                }),
                ..owed("org/web", 92, "Unchecked", "erin")
            }],
            ..Overview::default()
        };
        let waits = "checking this head for .claude changes";
        // Nothing queued: nothing checks the head, and nothing waits.
        app.set_overview(overview(None, false));
        let screen = draw(&mut app, 160, 16).backend().to_string();
        assert!(screen.contains("Unchecked"), "{screen}");
        assert!(!screen.contains(waits), "{screen}");
        app.set_overview(overview(Some(latest("queued", None)), true));
        let screen = draw(&mut app, 160, 16).backend().to_string();
        assert!(screen.contains(waits), "{screen}");
    }

    /// `y` starts it past everything there is, so all of it is on the card.
    #[test]
    fn the_review_card_says_all_that_it_starts_past() {
        let beneath = Finding::Beneath(Box::new(Finding::Path(".claude/a.md".into())));
        let stacked = ClaudeHold {
            findings: vec![ClaudeFinding {
                finding: beneath,
                source: pr("org/web", 1),
                head_sha: "h1".into(),
            }],
            base: Some("develop".into()),
            head: HeadCheck::Done,
            queued: true,
            outdated: false,
        };
        let said = |hold: &ClaudeHold| {
            let lines = claude_lines(Some(hold), &ReviewNow::Start(Why::Held), (60, 40));
            let lines = lines.unwrap();
            let lines: Vec<_> = lines.iter().map(ToString::to_string).collect();
            lines.join("\n")
        };
        let lines = said(&stacked);
        assert!(lines.contains("develop changes .claude"), "{lines}");
        assert!(!lines.contains("It changes .claude"), "{lines}");
        assert!(
            lines.contains(".claude/a.md, from its base branch"),
            "{lines}"
        );
        // Everything `y` starts it past, however much that is.
        let mut both = stacked.clone();
        both.findings.push(ClaudeFinding {
            finding: Finding::Path("sub/.claude/b.md".into()),
            ..both.findings[0].clone()
        });
        both.head = HeadCheck::Failed("no answer".into());
        let lines = said(&both);
        for part in [
            "It changes .claude",
            "develop changes",
            "failed",
            "a.md",
            "sub/.claude/b.md",
        ] {
            assert!(lines.contains(part), "{part}: {lines}");
        }
        let one = both.findings[0].clone();
        for i in 0..9 {
            let finding = Finding::Path(format!(".claude/{i}"));
            both.findings.push(ClaudeFinding {
                finding,
                ..one.clone()
            });
        }
        assert!(said(&both).contains("and 6 more"));
        // None of it is cut off at the popup's edge.
        let deep = format!("{}SKILL.md", ".claude/skills/a-long-name/".repeat(5));
        let mut long = stacked;
        long.base = Some("a-branch/with-a-name-as-long-as-this-one".into());
        long.findings[0].finding = Finding::Beneath(Box::new(Finding::Path(deep.clone())));
        let lines = said(&long);
        assert!(lines.lines().all(|l| l.chars().count() <= 60), "{lines}");
        let joined: String = lines.lines().map(str::trim_start).collect();
        assert!(joined.contains(&deep), "{lines}");
        assert!(lines.contains("trusted_bases"), "{lines}");
        // What would hide or reorder part of one shows instead.
        long.base = Some("dev\u{202e}elop".into());
        long.findings[0].finding = Finding::Path(".claude/\u{1b}[2Ka\u{200b}.md".into());
        long.findings.push(ClaudeFinding {
            finding: Finding::Beneath(Box::new(Finding::Path(".claude/b.md".into()))),
            ..long.findings[0].clone()
        });
        let lines = said(&long);
        assert!(lines.contains("dev\u{fffd}elop changes"), "{lines}");
        assert!(lines.contains(".claude/\u{fffd}[2Ka\u{fffd}.md"), "{lines}");
        // Nor by characters that take two columns.
        let wide = folded(&format!("   {}", "指輪".repeat(40)), 60);
        assert!(wide.iter().all(|l| Span::raw(l).width() <= 60), "{wide:?}");
        assert_eq!(wide.concat().matches("指輪").count(), 40, "{wide:?}");
    }

    /// However many paths there are and however long, in any terminal: what it
    /// has no room to list it counts, or `y` starts nothing.
    #[test]
    fn the_review_card_starts_nothing_past_what_it_had_no_room_for() {
        let key_ = pr("org/web", 80);
        let mut shown = overview();
        let findings = (0..9).map(|i| ClaudeFinding {
            finding: Finding::Path(format!("{i}/.claude/{}", "a-long-name/".repeat(20))),
            source: key_.clone(),
            head_sha: "h1".into(),
        });
        shown.owed.truncate(1);
        shown.owed[0].key = key_.clone();
        shown.owed[0].claude_hold = Some(ClaudeHold {
            findings: findings.collect(),
            base: None,
            head: HeadCheck::Failed("no answer".into()),
            queued: true,
            outdated: false,
        });
        let mut started = 0;
        for (width, height) in (20..100)
            .step_by(8)
            .flat_map(|w| (4..60).map(move |h| (w, h)))
        {
            let mut app = App::new();
            app.set_overview(shown.clone());
            app.overlay = Some(Overlay::ConfirmRerun {
                key: key_.clone(),
                now: ReviewNow::Start(Why::Held),
            });
            let screen = draw(&mut app, width, height).backend().to_string();
            let starts = app.handle_key(key(KeyCode::Char('y'))) != Flow::Continue;
            assert_eq!(starts, screen.contains("y review now"), "{screen}");
            if starts {
                started += 1;
                assert!(screen.contains("It changes .claude"), "{screen}");
                assert!(screen.contains("failed"), "{screen}");
                assert!(screen.contains("which its page"), "{screen}");
            }
        }
        assert!(started > 0);
    }

    #[test]
    fn a_claude_hold_shows_on_its_row_and_holds_its_queued_review() {
        let held = pr("org/web", 91);
        let mut app = App::new();
        app.set_overview(Overview {
            owed: vec![OwedReview {
                latest_run: Some(latest("queued", None)),
                claude_hold: Some(ClaudeHold {
                    base: None,
                    findings: vec![ClaudeFinding {
                        finding: Finding::Path("tools/.claude/agents/a.md".into()),
                        source: held.clone(),
                        head_sha: "h1".into(),
                    }],
                    head: HeadCheck::Done,
                    queued: true,
                    outdated: false,
                }),
                ..owed("org/web", 91, "Agents", "erin")
            }],
            ..Overview::default()
        });
        let screen = draw(&mut app, 160, 16).backend().to_string();
        let row = screen.lines().find(|l| l.contains("Agents")).unwrap();
        assert!(row.contains("held"), "manual reviews are off: {row}");
        assert!(
            screen.contains("⚠ held for .claude (tools/.claude/agents/a.md)"),
            "{screen}"
        );
        // `r`'s card warns too.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: held.clone(),
                now: ReviewNow::Start(Why::Held),
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(
            screen.contains("⚠ It changes .claude: its skills can run commands as you."),
            "{screen}"
        );
        // It starts past that, and nothing else.
        let shown = Shown {
            found: [("tools/.claude/agents/a.md".into(), String::new())].into(),
            failed: false,
            unchecked: false,
        };
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::Rerun(held.clone(), shown))
        );
        press(&mut app, KeyCode::Char('r'));

        press(&mut app, KeyCode::Esc);
        // Only waiting for its head's check, it's on its way by itself.
        let mut overview = app.loaded.clone();
        overview.owed[0].claude_hold = Some(ClaudeHold {
            base: None,
            findings: Vec::new(),
            head: HeadCheck::Pending,
            queued: true,
            outdated: false,
        });
        app.set_overview(overview);
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: held,
                now: ReviewNow::Coming(Coming::Checking),
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(
            screen.contains("is already waiting until its head is checked"),
            "{screen}"
        );
        assert_eq!(app.handle_key(key(KeyCode::Char('y'))), Flow::Continue);
    }

    #[test]
    fn a_cleared_request_shows_not_approved() {
        let mut app = App::new();
        app.set_overview(Overview {
            owed: vec![
                OwedReview {
                    request_cleared: Some(ClearedBy::You),
                    latest_run: Some(latest("succeeded", None)),
                    ..owed("org/api", 902, "Score by exploitability", "quodlibetor")
                },
                owed("org/api", 903, "Quiet PR", "alice"),
            ],
            ..Overview::default()
        });
        insta::assert_snapshot!(draw(&mut app, 80, 16).backend());
    }

    #[test]
    fn a_request_a_teammate_cleared_shows_not_approved_over_its_skip() {
        let cleared = OwedReview {
            request_cleared: Some(ClearedBy::Teammate),
            ..owed("org/loops", 7, "Collect rings", "tails")
        };
        let mut app = App::new();
        app.set_overview(Overview {
            skipped: HashMap::from([(cleared.key.clone(), Skip::Draft)]),
            owed: vec![cleared],
            ..Overview::default()
        });
        let screen = draw(&mut app, 80, 16).backend().to_string();
        assert!(screen.contains(REQUEST_CLEARED_LEAD), "{screen}");
        assert!(!screen.contains("skipped"), "{screen}");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert!(
            matches!(
                app.overlay,
                Some(Overlay::ConfirmRerun {
                    now: ReviewNow::Start(_),
                    ..
                })
            ),
            "{:?}",
            app.overlay
        );
    }

    #[test]
    fn list_only_prs_show_not_queued_and_r_says_why() {
        let manual = ManualReviews {
            other_authors: sanic_core::manual::OtherAuthors::List,
            ..ManualReviews::runner(true)
        };
        let mut app = App::new();
        app.set_overview(Overview {
            manual_reviews: manual,
            owed: vec![OwedReview {
                profile: "default".into(),
                ..owed("org/web", 90, "Listed", "erin")
            }],
            ..Overview::default()
        });
        let screen = draw(&mut app, 80, 24).backend().to_string();
        let row = screen
            .lines()
            .find(|line| line.contains("Listed"))
            .unwrap_or_default();
        assert!(row.contains("not queued"), "{row}");
        assert!(!row.contains("waiting"), "{row}");

        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 90),
                now: ReviewNow::Start(Why::NotQueued),
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(screen.contains("Nothing is queued for"), "{screen}");
        assert!(
            screen.contains("erin isn't in auto_review_authors."),
            "{screen}"
        );
        // A review you started by hand makes it an ordinary PR again.
        let mut overview = app.loaded.clone();
        overview.owed[0].hand_started = true;
        app.set_overview(overview);
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(!screen.contains("not queued"), "{screen}");
    }

    /// A PR you owe whose queued review was dropped before it ran has a
    /// review to start on `r`, not nothing.
    #[test]
    fn r_on_a_dropped_review_offers_to_start_one() {
        let mut app = App::new();
        app.set_overview(Overview {
            owed: vec![OwedReview {
                latest_run: Some(latest("superseded", None)),
                ..owed("org/web", 91, "Dropped", "erin")
            }],
            ..Overview::default()
        });
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 91),
                now: ReviewNow::Start(Why::Dropped),
            })
        );
        let screen = draw(&mut app, 80, 24).backend().to_string();
        assert!(screen.contains("No review of it is queued."), "{screen}");
        assert!(screen.contains("This spends tokens."), "{screen}");
        assert!(!screen.contains("Nothing to start"), "{screen}");
    }

    #[test]
    fn held_goes_by_the_profile_the_run_was_queued_under_not_the_prs() {
        // `ring` holds its own; the runner's is off.
        let manual = ManualReviews {
            runner: false,
            overrides: vec![("ring".into(), true)],
            ..ManualReviews::default()
        };
        let one = |pr_profile: &str, run_profile: &str| {
            let mut app = App::new();
            app.set_overview(Overview {
                manual_reviews: manual.clone(),
                owed: vec![OwedReview {
                    profile: pr_profile.into(),
                    latest_run: Some(LatestRun {
                        profile: run_profile.into(),
                        ..latest("queued", None)
                    }),
                    ..owed("org/web", 90, "Moved", "erin")
                }],
                ..Overview::default()
            });
            let screen = draw(&mut app, 80, 16).backend().to_string();
            let row = screen
                .lines()
                .find(|line| line.contains("Moved"))
                .unwrap_or_default()
                .to_owned();
            // Its only row, selected.
            press(&mut app, KeyCode::Char('j'));
            press(&mut app, KeyCode::Char('r'));
            (row, app.overlay)
        };
        // Its repo moved into `ring` after the run was queued, which the
        // worker runs by itself: queued, with nothing to start.
        let (row, overlay) = one("ring", "default");
        assert!(row.contains("queued"), "{row}");
        assert_eq!(
            overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 90),
                now: ReviewNow::Coming(Coming::Queued),
            })
        );
        // Moved out of `ring`: its run is still held, and `r` starts it.
        let (row, overlay) = one("default", "ring");
        assert!(row.contains("held"), "{row}");
        assert_eq!(
            overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 90),
                now: ReviewNow::Start(Why::Held),
            })
        );
    }

    #[test]
    fn r_starts_a_held_review_under_manual_reviews() {
        let mut manual = app(true);
        // The queued "Fix login flake".
        for _ in 0..3 {
            press(&mut manual, KeyCode::Char('j'));
        }
        press(&mut manual, KeyCode::Char('r'));
        assert_eq!(
            manual.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 77),
                now: ReviewNow::Start(Why::Held),
            })
        );
        insta::assert_snapshot!(draw(&mut manual, 80, 24).backend());
        assert_eq!(
            manual.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::Rerun(pr("org/web", 77), Shown::default()))
        );
        // A queued revision isn't held: it's started by hand.
        let mut revision = manual.loaded.clone();
        let pr77 = revision
            .owed
            .iter_mut()
            .find(|o| o.key == pr("org/web", 77))
            .unwrap();
        pr77.latest_run.as_mut().unwrap().kind = sanic_core::run::RunKind::Regenerate;
        manual.set_overview(revision);
        press(&mut manual, KeyCode::Char('r'));
        assert_eq!(
            manual.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 77),
                now: ReviewNow::Coming(Coming::Queued),
            })
        );
        assert_eq!(manual.handle_key(key(KeyCode::Char('y'))), Flow::Continue);

        // Without the flag, a queued review runs on its own.
        let mut auto = app(false);
        for _ in 0..3 {
            press(&mut auto, KeyCode::Char('j'));
        }
        press(&mut auto, KeyCode::Char('r'));
        assert_eq!(
            auto.overlay,
            Some(Overlay::ConfirmRerun {
                key: pr("org/web", 77),
                now: ReviewNow::Coming(Coming::Queued),
            })
        );
        assert_eq!(auto.handle_key(key(KeyCode::Char('y'))), Flow::Continue);
    }

    #[test]
    fn e_opens_the_config_editor_which_takes_keys_until_it_closes() {
        let mut app = app(false);
        assert_eq!(app.handle_key(key(KeyCode::Char('e'))), Flow::EditConfig);
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let (mut editor, _host) = Host::open(&path, Arc::new(NoCheckouts), Keys::Emacs)
            .expect("a missing file opens as a new one");
        let config::Outcome::Check { generation, .. } = editor.check_now() else {
            panic!("no check");
        };
        app.overlay = Some(Overlay::Config(Box::new(editor)));
        app.editor_mut()
            .unwrap()
            .checked(generation, Ok(config::counts::Watched::default()));
        // Its keys are its own: `x` doesn't archive, `q` closes it.
        press(&mut app, KeyCode::Char('x'));
        assert!(app.editor_mut().is_some());
        // Ctrl-C asks first while reviews run, and a no goes back to it.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut busy = overview();
        busy.running = vec![pr("org/api", 481)];
        app.set_overview(busy);
        assert_eq!(app.handle_key(ctrl_c), Flow::Continue);
        assert!(matches!(app.overlay, Some(Overlay::ConfirmQuit(_))));
        press(&mut app, KeyCode::Char('n'));
        assert!(app.editor_mut().is_some());
        press(&mut app, KeyCode::Char('q'));
        assert!(app.editor_mut().is_none());

        std::fs::write(&path, "[runner").unwrap();
        let Err(notice) = Host::open(&path, Arc::new(NoCheckouts), Keys::Emacs) else {
            panic!("opened a file that isn't TOML");
        };
        assert!(notice.contains("isn't valid TOML"), "{notice}");
    }

    #[test]
    fn m_switches_manual_reviews_asking_first_when_held_ones_would_start() {
        // `m` leaves it to the config file, as it is when pressed.
        let mut auto = app(false);
        assert_eq!(
            auto.handle_key(key(KeyCode::Char('m'))),
            Flow::SwitchManualReviews
        );
        // Off, it turns them on without asking.
        assert_eq!(auto.switch_manual_reviews(false, 0), Some(true));

        // On with a review held, it asks, saying how many start, and only
        // `y` goes ahead.
        let mut manual = app(true);
        assert_eq!(manual.switch_manual_reviews(true, 1), None);
        assert_eq!(manual.overlay, Some(Overlay::ConfirmAutomatic(1)));
        insta::assert_snapshot!(draw(&mut manual, 80, 24).backend());
        press(&mut manual, KeyCode::Char('n'));
        assert_eq!(manual.overlay, None);
        let _ = manual.switch_manual_reviews(true, 1);
        assert_eq!(
            manual.handle_key(key(KeyCode::Char('y'))),
            Flow::TurnOffManualReviews(1)
        );
        assert!(manual.turn_off_manual_reviews(1, 1));

        // More held by the time you say yes: it asks again with the count.
        assert!(!manual.turn_off_manual_reviews(2, 1));
        assert_eq!(manual.overlay, Some(Overlay::ConfirmAutomatic(2)));
        assert_eq!(
            manual.handle_key(key(KeyCode::Char('y'))),
            Flow::TurnOffManualReviews(2)
        );

        // With nothing held, there's nothing to ask about.
        assert_eq!(App::new().switch_manual_reviews(true, 0), Some(false));
    }

    #[test]
    fn m_counts_only_the_held_reviews_turning_it_off_starts() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[runner]\nmanual_reviews = true\n\
             [profile.p]\nrepos = [{ github = \"org\" }]\n\
             [profile.q]\nmanual_reviews = true\nrepos = [{ github = \"else\" }]\n",
        )
        .unwrap();
        let mut store = Store::open_in_memory().unwrap();
        // `q`'s own keeps holding its review once the runner's is off.
        for (number, profile) in [(77, "p"), (78, "q")] {
            let queued = pr("org/web", number);
            let snapshot = crate::poll::tests::snapshot(&queued, "alice", &[]);
            store.record_whole(&snapshot, "me", profile, &[]).unwrap();
            store
                .record_check(
                    &snapshot.key,
                    &snapshot.base_sha,
                    &snapshot.head_sha,
                    Ok(&[]),
                )
                .unwrap();
            let request = store.review_request(&queued).unwrap().unwrap();
            store.queue_review(&request).unwrap().unwrap();
        }
        let mut app = App::new();
        assert_eq!(
            app.handle_key(key(KeyCode::Char('m'))),
            Flow::SwitchManualReviews
        );
        assert_eq!(
            switch_manual_reviews(&mut app, (&path, &NoCheckouts), &store),
            None
        );
        assert_eq!(app.overlay, Some(Overlay::ConfirmAutomatic(1)));
    }

    #[test]
    fn a_quick_second_m_undoes_the_first_though_the_ui_hasnt_caught_up() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[profile.p]\nrepos = [{ github = \"org\" }]\n").unwrap();
        let mut store = Store::open_in_memory().unwrap();
        // What the panes last read: on, with nothing held. No key is
        // reread before the next.
        let mut app = App::new();
        app.set_overview(Overview {
            manual_reviews: ManualReviews::runner(true),
            ..Overview::default()
        });
        let press_m = |app: &mut App, store: &Store| {
            assert_eq!(
                app.handle_key(key(KeyCode::Char('m'))),
                Flow::SwitchManualReviews
            );
            switch_manual_reviews(app, (&path, &NoCheckouts), store)
        };
        let press_y = |app: &mut App, store: &Store| {
            let Flow::TurnOffManualReviews(told) = app.handle_key(key(KeyCode::Char('y'))) else {
                panic!("`y` didn't turn manual reviews off");
            };
            turn_off_manual_reviews(app, (&path, &NoCheckouts), store, told)
        };
        let manual = || config_edit::manual_reviews_in_file(&path, &NoCheckouts).unwrap();
        let off = press_m(&mut app, &store).unwrap();
        assert!(off.starts_with("manual reviews off"), "{off}");
        assert!(!manual().runner);
        let on = press_m(&mut app, &store).unwrap();
        assert!(on.starts_with("manual reviews on"), "{on}");
        assert!(manual().runner);

        // Held reviews the panes haven't counted yet still get asked about,
        // at `m` and again at `y`.
        let hold = |store: &mut Store, number| {
            let queued = pr("org/web", number);
            let snapshot = crate::poll::tests::snapshot(&queued, "alice", &[]);
            store.record_whole(&snapshot, "me", "p", &[]).unwrap();
            store
                .record_check(
                    &snapshot.key,
                    &snapshot.base_sha,
                    &snapshot.head_sha,
                    Ok(&[]),
                )
                .unwrap();
            let request = store.review_request(&queued).unwrap().unwrap();
            store.queue_review(&request).unwrap().unwrap();
        };
        hold(&mut store, 77);
        assert_eq!(press_m(&mut app, &store), None);
        assert_eq!(app.overlay, Some(Overlay::ConfirmAutomatic(1)));
        hold(&mut store, 78);
        assert_eq!(press_y(&mut app, &store), None);
        assert_eq!(app.overlay, Some(Overlay::ConfirmAutomatic(2)));
        assert!(manual().runner);
        let off = press_y(&mut app, &store).unwrap();
        assert!(off.starts_with("manual reviews off"), "{off}");
        assert!(!manual().runner);
    }

    #[test]
    fn m_leaves_a_config_that_doesnt_load_alone_and_says_why() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let config: ConfigFile = (&path, &NoCheckouts);
        let good = "[profile.p]\nrepos = [{ github = \"org\" }]\n";
        let mut store = Store::open_in_memory().unwrap();
        let held = pr("org/web", 77);
        let snapshot = crate::poll::tests::snapshot(&held, "alice", &[]);
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        store
            .record_check(
                &snapshot.key,
                &snapshot.base_sha,
                &snapshot.head_sha,
                Ok(&[]),
            )
            .unwrap();
        let request = store.review_request(&held).unwrap().unwrap();
        store.queue_review(&request).unwrap().unwrap();
        for (broken, why) in [
            // Read raw, "no" isn't a bool, so it would look unset: on.
            ("[runner]\nmanual_reviews = \"no\"\n", "manual_reviews"),
            ("[poll]\nreconcile_secs = 0\n", "reconcile_secs"),
        ] {
            let broken = format!("{broken}{good}");
            std::fs::write(&path, &broken).unwrap();
            let mut app = App::new();
            assert_eq!(
                app.handle_key(key(KeyCode::Char('m'))),
                Flow::SwitchManualReviews
            );
            let notice = switch_manual_reviews(&mut app, config, &store).unwrap();
            assert!(notice.contains("doesn't load"), "{notice}");
            assert!(notice.contains(why), "{notice}");
            // The status bar is one line.
            assert!(!notice.contains('\n'), "{notice}");
            assert_eq!(app.overlay, None);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);

            // Broken between `m` and `y`, `y` leaves it alone too.
            std::fs::write(&path, good).unwrap();
            assert_eq!(switch_manual_reviews(&mut app, config, &store), None);
            assert_eq!(app.overlay, Some(Overlay::ConfirmAutomatic(1)));
            std::fs::write(&path, &broken).unwrap();
            let notice = turn_off_manual_reviews(&mut app, config, &store, 1).unwrap();
            assert!(notice.contains(why), "{notice}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }
    }

    #[test]
    fn switching_manual_reviews_edits_the_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[profile.p] # mine\nrepos = [{ github = \"org\" }]\n",
        )
        .unwrap();
        let notice = set_manual_reviews((&path, &NoCheckouts), false);
        assert!(notice.starts_with("manual reviews off"), "{notice}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[profile.p] # mine\nrepos = [{ github = \"org\" }]\n\n[runner]\nmanual_reviews = false\n"
        );
        let notice = set_manual_reviews((&dir.path().join("missing.toml"), &NoCheckouts), true);
        assert!(notice.starts_with("couldn't switch"), "{notice}");
    }

    #[test]
    fn quitting_while_reviews_run_asks_first() {
        let mut app = app(false);
        let mut busy = overview();
        busy.running = vec![pr("org/api", 481)];
        app.set_overview(busy);

        press(&mut app, KeyCode::Char('q'));
        assert_eq!(
            app.overlay,
            Some(Overlay::ConfirmQuit(vec![pr("org/api", 481)]))
        );
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
        // Anything else stays.
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.overlay, None);
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), Flow::Quit);
        // Ctrl-C asks too, and a second one doesn't.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.handle_key(ctrl_c), Flow::Continue);
        assert_eq!(app.handle_key(ctrl_c), Flow::Quit);
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(app.handle_key(key(KeyCode::Char('y'))), Flow::Quit);

        // So does Ctrl-C from another overlay.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.overlay, Some(Overlay::Ignore(_))));
        assert_eq!(app.handle_key(ctrl_c), Flow::Continue);
        assert!(matches!(app.overlay, Some(Overlay::ConfirmQuit(_))));
        press(&mut app, KeyCode::Char('n'));

        // With nothing running, it just quits.
        app.set_overview(overview());
        assert_eq!(app.handle_key(key(KeyCode::Char('q'))), Flow::Quit);
    }

    #[test]
    fn c_hands_a_pr_with_a_session_to_a_chat() {
        let mut app = App::new();
        let mut overview = Overview::default();
        overview.owed.push(OwedReview {
            chat_run: Some(4),
            ..owed("org/web", 82, "Tidy the logs", "erin")
        });
        overview.owed.push(owed("org/web", 83, "Not yet", "erin"));
        app.set_overview(overview);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.handle_key(key(KeyCode::Char('c'))),
            Flow::Chat(pr("org/web", 82))
        );
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('c'));
        assert!(app.notice.as_deref().unwrap().starts_with("no review of"));
    }

    /// Records what it's asked to open, or fails to.
    #[derive(Default)]
    struct Opened {
        urls: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }

    impl Opener for Opened {
        fn open(&self, url: &str) -> Result<()> {
            self.urls.lock().unwrap().push(url.to_owned());
            if self.fail {
                Err(eyre!("no browser"))
            } else {
                Ok(())
            }
        }
    }

    const INDEX: &str = "http://127.0.0.1:4000/";

    /// Presses `code`, and returns what the launcher opened and any failure
    /// it handed back.
    fn press_to_open(
        app: &mut App,
        code: KeyCode,
        opener: &Arc<Opened>,
    ) -> (Vec<String>, Option<String>) {
        let Flow::Open(page) = app.handle_key(key(code)) else {
            panic!("{code} opens a page");
        };
        let launcher = Launcher::new(Arc::clone(opener) as Arc<dyn Opener>);
        let notice = launcher.open(&page, INDEX);
        assert!(notice.starts_with("opening http"), "{notice}");
        // The browser thread's `failures` sender outlives the launcher's
        // own only while it runs.
        drop(launcher.failures_tx);
        let failure = launcher.failures.recv().ok();
        (std::mem::take(&mut *opener.urls.lock().unwrap()), failure)
    }

    #[test]
    fn enter_opens_the_selected_pr_in_the_dashboard() {
        let opener = Arc::new(Opened::default());
        let mut app = app(false);
        press(&mut app, KeyCode::End);
        assert_eq!(
            press_to_open(&mut app, KeyCode::Enter, &opener),
            (vec![format!("{INDEX}pr/org/web/79")], None)
        );
        // Your PRs, and the PR an activity row is about, too.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            press_to_open(&mut app, KeyCode::Enter, &opener).0,
            [format!("{INDEX}pr/org/api/470")]
        );
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            press_to_open(&mut app, KeyCode::Enter, &opener).0,
            [format!("{INDEX}pr/org/web/79")]
        );
    }

    #[test]
    fn enter_opens_the_index_with_no_pr_selected() {
        let opener = Arc::new(Opened::default());
        let mut empty = App::new();
        assert_eq!(
            press_to_open(&mut empty, KeyCode::Enter, &opener),
            (vec![INDEX.to_owned()], None)
        );
        // The log's lines aren't PRs.
        let mut app = app(false);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(press_to_open(&mut app, KeyCode::Enter, &opener).0, [INDEX]);
    }

    #[test]
    fn o_opens_the_selected_pr_on_github_or_says_none_is_selected() {
        let opener = Arc::new(Opened::default());
        let mut app = app(false);
        press(&mut app, KeyCode::End);
        let o = KeyCode::Char('o');
        assert_eq!(
            press_to_open(&mut app, o, &opener),
            (vec!["https://github.com/org/web/pull/79".into()], None)
        );
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            press_to_open(&mut app, o, &opener).0,
            ["https://github.com/org/api/pull/470"]
        );
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            press_to_open(&mut app, o, &opener).0,
            ["https://github.com/org/web/pull/79"]
        );
        // The log's lines aren't PRs, and an empty pane has none.
        press(&mut app, KeyCode::Tab);
        for mut app in [app, App::new()] {
            assert_eq!(app.handle_key(key(o)), Flow::Continue);
            assert_eq!(app.notice.as_deref(), Some(GITHUB_HINT));
        }
    }

    #[test]
    fn a_collapsed_pane_opens_nothing() {
        let mut app = app(false);
        press(&mut app, KeyCode::Char('j'));
        // Fit, full screen, collapsed.
        resize(&mut app, KeyCode::Char('z'));
        resize(&mut app, KeyCode::Char('z'));
        for code in [KeyCode::Enter, KeyCode::Char('o')] {
            assert_eq!(app.handle_key(key(code)), Flow::Continue);
            assert!(app.notice.as_deref().unwrap().contains("is collapsed"));
        }
    }

    #[test]
    fn a_browser_that_fails_to_open_says_why() {
        let opener = Arc::new(Opened {
            fail: true,
            ..Opened::default()
        });
        let (_, failure) = press_to_open(&mut App::new(), KeyCode::Enter, &opener);
        assert_eq!(
            failure.as_deref(),
            Some("couldn't open http://127.0.0.1:4000/: no browser")
        );
    }

    /// The screen's rows as text.
    fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn rows_say_when_only_optional_checks_fail() {
        let failing = |approval| PrState {
            approval,
            optional_failing: true,
            ..PrState::default()
        };
        let mut overview = overview();
        overview.owed = vec![
            OwedReview {
                state: failing(Approval::None),
                ..owed("o/r", 1, "Spin dash", "tails")
            },
            owed("o/r", 2, "Drop dash", "tails"),
        ];
        overview.mine = vec![MyPr {
            state: failing(Approval::Mergeable),
            ..my("o/r", 3, "Homing attack")
        }];
        let mut app = App::new();
        app.set_overview(overview);
        let shown = rows(&draw(&mut app, 120, 34));
        let row = |title: &str| shown.iter().find(|row| row.contains(title)).unwrap();
        assert!(row("Spin dash").contains("[optional ci failing] Spin dash"));
        assert!(!row("Drop dash").contains("optional"));
        let mine = row("Homing attack");
        assert!(mine.contains("mergeable"), "{mine}");
        assert!(
            mine.contains("[optional ci failing] Homing attack"),
            "{mine}"
        );
    }

    /// The row a pane's title is on.
    fn title_row(rows: &[String], title: &str) -> usize {
        rows.iter()
            .position(|row| row.starts_with(&format!("┌ {title}")))
            .unwrap_or_else(|| panic!("no {title} pane in\n{}", rows.join("\n")))
    }

    /// Presses a key that changes the layout, and returns the layout
    /// `serve` is asked to save.
    fn resize(app: &mut App, code: KeyCode) -> Sizes {
        match app.handle_key(key(code)) {
            Flow::Request(Request::SaveLayout(sizes)) => sizes,
            other => panic!("{code} didn't save the layout: {other:?}"),
        }
    }

    #[test]
    fn lists_fit_their_content_and_the_log_fills_the_rest() {
        let mut app = app(false);
        let rows = rows(&draw(&mut app, 80, 40));
        // Five reviews, one with an error line; two PRs; four events.
        let owed = title_row(&rows, "Reviews you owe");
        let mine = title_row(&rows, "Your PRs");
        let activity = title_row(&rows, "Activity");
        let log = title_row(&rows, "Log");
        assert_eq!(
            (owed, mine - owed, activity - mine, log - activity),
            (0, 8, 4, 6)
        );
        // The log runs down to the status bar.
        assert!(rows[38].starts_with('└'), "{}", rows.join("\n"));
        assert!(rows[39].starts_with(" ? help"));
    }

    #[test]
    fn long_lists_scroll_and_leave_activity_and_the_log_a_row() {
        let mut app = app(false);
        let mut many = overview();
        many.owed = (0..60)
            .map(|n| owed("org/api", 1000 + n, "Something", "alice"))
            .collect();
        many.mine = (0..20).map(|n| my("org/web", 2000 + n, "Mine")).collect();
        app.set_overview(many);
        press(&mut app, KeyCode::End);
        let terminal = draw(&mut app, 80, 30);
        let rows = rows(&terminal);
        let mine = title_row(&rows, "Your PRs");
        let activity = title_row(&rows, "Activity");
        let log = title_row(&rows, "Log");
        // The lists split what activity's and the log's single rows leave
        // about 3:1, as their content does.
        assert_eq!((mine, activity - mine, log - activity), (16, 7, 3));
        // The last review you owe, scrolled to.
        assert!(rows[mine - 2].contains("pull/1059 "), "{}", rows.join("\n"));
    }

    #[test]
    fn a_pane_that_grows_scrolls_back_to_fill_itself() {
        let mut app = app(false);
        app.set_logs((0..30).map(|i| format!("line {i}")).collect(), 0);
        // Line 25 selected in the short log pane, which shows the last few.
        press(&mut app, KeyCode::Char('l'));
        for _ in 0..4 {
            press(&mut app, KeyCode::Char('k'));
        }
        let short = rows(&draw(&mut app, 80, 30));
        assert!(!short.iter().any(|r| r.contains("line 3 ")));
        let scrolled = app.lists[Pane::Log.index()].offset();

        // Full screen, it scrolls back so no row is left blank.
        resize(&mut app, KeyCode::Char('z'));
        let full = rows(&draw(&mut app, 80, 30));
        let line = |y: usize| full[y].trim_end_matches(['│', ' ']).to_owned();
        assert_eq!((line(1), line(26)), ("│line 4".into(), "│line 29".into()));
        assert!(app.lists[Pane::Log.index()].offset() < scrolled);
        assert_eq!(app.lists[Pane::Log.index()].selected(), Some(25));
    }

    #[test]
    fn z_cycles_fit_full_screen_collapsed_and_capital_z_resets() {
        let mut app = app(false);
        press(&mut app, KeyCode::Tab);
        let sizes = resize(&mut app, KeyCode::Char('z'));
        assert_eq!(sizes.full(), Some(Pane::Mine));
        insta::assert_snapshot!("full_screen", draw(&mut app, 80, 12).backend());

        let sizes = resize(&mut app, KeyCode::Char('z'));
        assert_eq!(sizes.get(Pane::Mine), Size::Collapsed);
        insta::assert_snapshot!("collapsed", draw(&mut app, 80, 24).backend());
        // Its rows aren't there to act on.
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.notice.as_deref(),
            Some("Your PRs is collapsed · z or p shows it")
        );
        assert_eq!(app.lists[Pane::Mine.index()].selected(), None);
        // Tab passes it by.
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.focus, Pane::Owed);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Pane::Activity);

        // p fits it again; from there z goes round the cycle.
        assert_eq!(resize(&mut app, KeyCode::Char('p')), Sizes::default());
        assert_eq!(
            resize(&mut app, KeyCode::Char('z')).full(),
            Some(Pane::Mine)
        );
        let sizes = resize(&mut app, KeyCode::Char('z'));
        assert_eq!(sizes.get(Pane::Mine), Size::Collapsed);
        assert_eq!(resize(&mut app, KeyCode::Char('z')), Sizes::default());

        // Z puts every pane back to fit.
        resize(&mut app, KeyCode::Char('z'));
        // Taking the full screen over, then collapsing.
        resize(&mut app, KeyCode::Char('w'));
        resize(&mut app, KeyCode::Char('z'));
        press(&mut app, KeyCode::Char('l'));
        resize(&mut app, KeyCode::Char('z'));
        assert_eq!(app.sizes.get(Pane::Owed), Size::Collapsed);
        assert_eq!(app.sizes.full(), Some(Pane::Log));
        assert_eq!(resize(&mut app, KeyCode::Char('Z')), Sizes::default());
        // Nothing to reset, nothing to save.
        press(&mut app, KeyCode::Char('Z'));
    }

    /// The terminal's focus reports and keys say whether the UI is in
    /// front, which sets how often `serve` syncs; `F` asks for Refresh
    /// now.
    #[tokio::test(start_paused = true)]
    async fn terminal_focus_reports_and_keys_set_presence_and_f_refreshes() {
        let syncs = Syncs::default_for_tests();
        let j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(!syncs.focused());
        assert_eq!(presence_of(&syncs, &Event::Key(j)), Some(j));
        assert!(syncs.focused());
        assert_eq!(presence_of(&syncs, &Event::FocusLost), None);
        assert!(!syncs.focused());
        assert_eq!(presence_of(&syncs, &Event::FocusGained), None);
        assert!(syncs.focused());
        presence_of(&syncs, &Event::FocusLost);
        // A key after a missed report: it's in front after all.
        presence_of(&syncs, &Event::Key(j));
        assert!(syncs.focused());

        let mut app = App::new();
        let f = KeyEvent::new(KeyCode::Char('F'), KeyModifiers::SHIFT);
        assert_eq!(app.handle_key(f), Flow::RefreshNow);
    }

    #[test]
    fn jump_keys_focus_and_show_a_pane() {
        let mut app = app(false);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.focus, Pane::Log);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.lists[Pane::Log.index()].selected(), Some(0));
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.focus, Pane::Activity);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.lists[Pane::Activity.index()].selected(), Some(3));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.focus, Pane::Mine);
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.focus, Pane::Owed);

        // A collapsed pane fits again.
        press(&mut app, KeyCode::Char('l'));
        resize(&mut app, KeyCode::Char('z'));
        resize(&mut app, KeyCode::Char('z'));
        press(&mut app, KeyCode::Char('w'));
        let sizes = resize(&mut app, KeyCode::Char('l'));
        assert_eq!((app.focus, sizes), (Pane::Log, Sizes::default()));

        // One behind a full screen takes it over; so does Tab's.
        resize(&mut app, KeyCode::Char('z'));
        let sizes = resize(&mut app, KeyCode::Char('w'));
        assert_eq!(sizes.full(), Some(Pane::Owed));
        assert_eq!(sizes.get(Pane::Log), Size::Fit);
        let sizes = resize(&mut app, KeyCode::Tab);
        assert_eq!((app.focus, sizes.full()), (Pane::Mine, Some(Pane::Mine)));
    }

    #[test]
    fn titles_and_tabs_highlight_their_jump_letters() {
        let mut app = app(false);
        resize(&mut app, KeyCode::Char('z'));
        let terminal = draw(&mut app, 80, 12);
        let buffer = terminal.backend().buffer();
        let underlined = |y: u16| -> String {
            (0..80)
                .filter(|&x| buffer[(x, y)].modifier.contains(Modifier::UNDERLINED))
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        // "Revie[w]s you owe" in the full-screen title; the others' tabs.
        assert_eq!(underlined(0), "w");
        assert_eq!(underlined(10), "PAL");
        let tabs = rows(&terminal).remove(10);
        assert!(
            tabs.starts_with(" Your PRs (2 · 1 archived) │ Activity │ Log "),
            "{tabs}"
        );
    }

    #[test]
    fn the_layout_is_saved_by_serve_and_loaded_at_start() {
        let store = Store::open_in_memory().unwrap();
        let mut app = app(false);
        let sizes = resize(&mut app, KeyCode::Char('z'));
        save_layout(&store, sizes).unwrap();
        assert_eq!(load_layout(&store), sizes);
    }

    #[test]
    fn a_loaded_layout_focuses_a_shown_pane() {
        let mut app = app(false);
        let mut sizes = Sizes::default();
        sizes.set(Pane::Log, Size::Full);
        app.set_sizes(sizes);
        assert_eq!(app.focus, Pane::Log);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.notice, None);
    }

    #[test]
    fn ctrl_c_quits_from_a_collapsed_pane() {
        let mut app = App::new();
        resize(&mut app, KeyCode::Char('z'));
        resize(&mut app, KeyCode::Char('z'));
        assert!(!app.sizes.shown(app.focus));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Flow::Quit
        );
    }

    #[test]
    fn key_releases_are_ignored() {
        let mut app = App::new();
        let mut release = key(KeyCode::Char('q'));
        release.kind = KeyEventKind::Release;
        assert_eq!(app.handle_key(release), Flow::Continue);
    }

    fn entry(run_id: i64, number: u32, running: bool) -> QueueEntry {
        QueueEntry {
            run_id,
            key: pr("org/api", number),
            title: "t".into(),
            author: "alice".into(),
            kind: sanic_core::run::RunKind::Review,
            trigger: "review_requested".into(),
            profile: "default".into(),
            head_sha: "h1".into(),
            status: if running { "running" } else { "queued" }.into(),
            queued_at: "2026-01-01T00:00:00Z".into(),
            started_at: running.then(|| "2026-01-01T00:01:00Z".into()),
            source_run: None,
            instruction: None,
            error: None,
            archived: false,
        }
    }

    /// An app whose queue has one running run and two queued behind it.
    fn app_with_queue() -> App {
        let mut app = app(false);
        let mut overview = overview();
        overview.queue = vec![
            entry(1, 470, true),
            entry(2, 481, false),
            entry(3, 482, false),
        ];
        app.set_overview(overview);
        app
    }

    fn queued_ids(app: &App) -> Vec<i64> {
        match &app.overlay {
            Some(Overlay::Queue(view)) => view.ids(),
            _ => panic!("the queue isn't open"),
        }
    }

    #[test]
    fn capital_q_opens_the_queue() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        assert_eq!(queued_ids(&app), [1, 2, 3]);
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
    }

    #[test]
    fn shift_j_moves_a_queued_run_down_and_asks_serve() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        // Past the running run, onto the first queued one.
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.handle_key(key(KeyCode::Char('J'))),
            Flow::Request(Request::MoveRun { run: 2, up: false })
        );
        // Shown at once, before the store has caught up.
        assert_eq!(queued_ids(&app), [1, 3, 2]);
    }

    #[test]
    fn a_running_run_cant_be_moved() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('J'));
        assert_eq!(queued_ids(&app), [1, 2, 3]);
    }

    #[test]
    fn a_reload_doesnt_undo_a_move_still_in_flight() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('j'));
        let _ = app.handle_key(key(KeyCode::Char('J')));
        assert_eq!(queued_ids(&app), [1, 3, 2]);

        // The store hasn't caught up yet: keep showing the move.
        let mut stale = overview();
        stale.queue = vec![
            entry(1, 470, true),
            entry(2, 481, false),
            entry(3, 482, false),
        ];
        app.set_overview(stale);
        assert_eq!(queued_ids(&app), [1, 3, 2]);

        // Now it agrees, and the overlay follows the store again.
        let mut fresh = overview();
        fresh.queue = vec![
            entry(1, 470, true),
            entry(3, 482, false),
            entry(2, 481, false),
        ];
        app.set_overview(fresh);
        assert_eq!(queued_ids(&app), [1, 3, 2]);
    }

    #[test]
    fn a_reload_drops_a_run_that_started_even_mid_move() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('j'));
        let _ = app.handle_key(key(KeyCode::Char('J')));

        let mut gone = overview();
        gone.queue = vec![entry(1, 470, true), entry(2, 481, false)];
        app.set_overview(gone);
        assert_eq!(queued_ids(&app), [1, 2]);
    }

    #[test]
    fn c_asks_before_cancelling_and_y_sends_it() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('c'));
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::Cancel(1))
        );
    }

    #[test]
    fn s_asks_before_clearing_stale_and_y_sends_it() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('S'));
        insta::assert_snapshot!(draw(&mut app, 100, 24).backend());
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'))),
            Flow::Request(Request::ClearStale)
        );
    }

    #[test]
    fn any_other_key_keeps_the_run_and_stays_open() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('c'));
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(queued_ids(&app), [1, 2, 3]);
    }

    #[test]
    fn esc_closes_the_queue_enter_opens_the_dashboards_and_o_the_pr_on_github() {
        let mut app = app_with_queue();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());

        press(&mut app, KeyCode::Char('Q'));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), Flow::Open(Page::Queue));
        let Some(Overlay::Queue(view)) = &app.overlay else {
            panic!("it isn't open");
        };
        let selected = view.selected().unwrap().clone();
        assert_eq!(
            app.handle_key(key(KeyCode::Char('o'))),
            Flow::Open(Page::GitHub(selected))
        );
        // An empty queue has no PR to open.
        app.set_overview(Overview::default());
        assert_eq!(app.handle_key(key(KeyCode::Char('o'))), Flow::Continue);
        assert_eq!(
            Page::Queue.url("http://127.0.0.1:7117/"),
            "http://127.0.0.1:7117/queue"
        );
    }

    /// An app with a call of `log` that runs, and one before it that failed.
    fn app_with_calls() -> App {
        let mut app = app(false);
        let mut overview = overview();
        let call = |id, error: &str| CallOnRecord {
            id,
            run: 1,
            key: pr("org/api", 470),
            call: sanic_store::DataCall {
                tool: "log".into(),
                arguments: "{\"zone\":\"\u{1b}[31mhill\"}".into(),
                error: Some(error.into()),
                ..Default::default()
            },
        };
        overview.calls = vec![
            call(2, "cut_short"),
            call(1, "command_failed: exit status: 3"),
        ];
        overview.going = vec![Going {
            call: 2,
            run: 1,
            key: pr("org/api", 470),
            tool: "log".into(),
            stage: Stage::Running(Instant::now()),
        }];
        app.set_overview(overview);
        app
    }

    #[test]
    fn a_running_data_tool_is_on_the_status_line_with_its_pr() {
        let mut app = app_with_calls();
        let last = |app: &mut App| rows(&draw(app, 80, 24)).pop().unwrap();
        assert!(last(&mut app).starts_with(" t log · https://github.com/org/api/pull/470"));
        app.set_going(Vec::new());
        assert!(last(&mut app).starts_with(" ? help"));
    }

    #[test]
    fn t_shows_what_data_tools_say_as_text_and_follows_it() {
        let tmp = tempfile::tempdir().unwrap();
        let outputs = Outputs::in_data_dir(tmp.path());
        let mut call = outputs
            .begin(1, &pr("org/api", 470), "log", || Ok(2))
            .unwrap();
        let mut app = app_with_calls();
        press(&mut app, KeyCode::Char('t'));
        let mut keep = |app: &mut App, stdout: &str, stderr: &str| {
            let mut heard = sanic_runner::outputs::Heard::default();
            heard.stdout.text = stdout.into();
            heard.stderr.text = stderr.into();
            call.keep(heard);
            let Some(Overlay::Calls(view)) = &mut app.overlay else {
                panic!("it isn't open");
            };
            view.read(&outputs, true);
        };
        let login = format!("Log in at https://sso.example/?code={}", "R".repeat(60));
        keep(&mut app, "\u{1b}[2J\u{202e}rings\ta\n", &login);
        insta::assert_snapshot!(draw(&mut app, 80, 24).backend());
        // The end stays in view until you go up from it.
        let long = (0..100).map(|n| format!("ring {n}")).collect::<Vec<_>>();
        let long = long.join("\n");
        keep(&mut app, &long, &login);
        let shown = |app: &mut App| rows(&draw(app, 80, 24)).join("\n");
        assert!(shown(&mut app).contains("Log in at"));
        for _ in 0..20 {
            press(&mut app, KeyCode::Char('u'));
        }
        let top = shown(&mut app);
        assert!(
            top.contains("ring 0 ") && !top.contains("Log in at"),
            "{top}"
        );
        // The other one never ran.
        press(&mut app, KeyCode::Char('j'));
        let Some(Overlay::Calls(view)) = &mut app.overlay else {
            panic!("it isn't open");
        };
        view.read(&outputs, false);
        assert!(shown(&mut app).contains("It has said nothing"));
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Flow::Open(Page::ToolOutputs)
        );
        assert_eq!(
            app.handle_key(key(KeyCode::Char('o'))),
            Flow::Open(Page::GitHub(pr("org/api", 470)))
        );
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
    }
}
