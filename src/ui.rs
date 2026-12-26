//! The interactive screen: a tree of the knowledge base on the left, detail on
//! the right, and whatever needs attention along the bottom.
//!
//! Read-only. Nothing here starts, stops or changes anything — every key either
//! moves the selection or re-reads the disk.

use crate::discover::{self, health_label, human_bytes};
use crate::model::{Bm25Health, Concern, DaemonState, Library, Source};
use crate::{daemon, env, job};
use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::merge::MergeStrategy;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Cell, Gauge, HighlightSpacing, Padding, Paragraph, Row as TableRow,
    Scrollbar, ScrollbarOrientation, ScrollbarState, Table, TableState,
};
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

/// How often the disk is re-read without being asked. A daemon can die at any
/// moment, so a screen that never refreshes lies.
const REFRESH_EVERY: Duration = Duration::from_secs(3);

/// How long a draw waits for a keypress before looping. Short enough that the
/// refresh above lands on time, long enough not to spin.
const TICK: Duration = Duration::from_millis(200);

/// How much of the daemon log to keep in hand. Enough to scroll back through a
/// failed startup without holding the whole history in memory.
const LOG_LINES: usize = 400;

/// Which pane the cursor keys address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Tree,
    Log,
    /// The query pane, which owns the keyboard outright: every printable key is
    /// text, so no action key can fire from under a cursor that is typing.
    Query,
}

/// The search pane's state. Open or closed as a whole — a query without a pane
/// to show it in is not a state this screen has.
struct Query {
    input: String,
    /// The book the next search is scoped to, or `None` for the whole library.
    /// The daemon enforces this filter, so scoping is not merely a ranking hint.
    category: Option<String>,
    /// The search in flight or last finished. `None` before the first one.
    search: Option<job::Search>,
    /// Rows scrolled past. Results run longer than the pane on any real query.
    scroll: usize,
    /// The furthest `scroll` may go before the pane is showing nothing. Only the
    /// draw knows it — it depends on the pane's width, which decides how many
    /// lines a snippet wraps to — so the draw records it for the keymap.
    scroll_max: std::cell::Cell<usize>,
}

impl Query {
    fn new(category: String) -> Self {
        Self {
            input: String::new(),
            category: Some(category),
            search: None,
            scroll: 0,
            scroll_max: std::cell::Cell::new(0),
        }
    }
}

/// Secondary text and chrome.
///
/// A fixed point on the xterm grey ramp rather than `DarkGray`, which is ANSI
/// colour 8 and therefore themed: some terminals render it nearly invisible
/// against their background, others close to white. Every *semantic* colour
/// below stays named and themed on purpose, so the app matches the user's
/// scheme; only this one needs to be predictable.
const DIM: Color = Color::Indexed(244);

/// The selected row's background. Deliberately only just off the terminal's own
/// background: enough to find the cursor, not enough to shout.
const SEL_BG: Color = Color::Indexed(237);

/// The one accent. Reserved for the cursor and for work in progress.
const ACCENT: Color = Color::Cyan;

/// The sidebar's right-hand column: wide enough for "99 waiting".
const META_W: u16 = 10;

/// The narrowest the sidebar may be measured or nudged to. Below this a slug is
/// unreadable and the pane is worth no rows at all.
const MIN_TREE_W: u16 = 24;

/// How long a first build may take before it is called a failure. Indexing 678
/// chunks took minutes; a bigger corpus is allowed a lot longer.
const FIRST_BUILD_TIMEOUT: Duration = Duration::from_secs(900);

/// How often a first build asks the daemon whether it has finished.
const FIRST_BUILD_PROBE: Duration = Duration::from_secs(3);

/// How long SIGTERM gets before SIGKILL, and how long SIGKILL gets before the
/// daemon is declared beyond help.
///
/// Generous, because uvicorn's graceful shutdown waits for open client
/// connections to close and an attached MCP client can hold one for a while.
const TERM_GRACE: Duration = Duration::from_secs(20);
const KILL_GRACE: Duration = Duration::from_secs(35);

/// How long a daemon may take to write its lock and start serving. Loading the
/// embedding model against a cold cache is minutes, not seconds.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(600);

/// A daemon mid-transition. These advance on the poll tick rather than in the
/// keypress that started them, so nothing blocks the screen.
#[derive(Debug, Clone)]
enum Pending {
    /// Indexing an empty corpus. knowledge-rag 4.8.5 populates BM25 twice when
    /// one process both builds and serves, so the daemon is restarted the moment
    /// the initial pass lands. `log_offset` is the log length at spawn: the log
    /// accumulates across restarts, so an older `Indexed` line must not match.
    FirstBuild {
        pid: u32,
        log_offset: u64,
        since: Instant,
        /// When the daemon was last asked through `get_reindex_status`.
        probed: Instant,
    },
    /// SIGTERM sent; respawn once the process is actually gone.
    Restarting { pid: u32, since: Instant },
    /// SIGTERM sent; clear the pidfile once the process is actually gone.
    Stopping { pid: u32, since: Instant },
    /// Spawned, but not yet serving. Loading the embedding model takes minutes,
    /// and without this the screen reports a stale pidfile the whole time.
    Starting { pid: u32, since: Instant },
}

pub fn run() -> Result<()> {
    let mut app = App::new()?;
    // `init` inside `run` installs a panic hook that restores the terminal, so a
    // crash mid-draw does not leave the shell in raw mode with the cursor hidden.
    ratatui::run(|term| app.event_loop(term))
}

/// Perform one action on a named corpus without a terminal, and wait for it to
/// settle.
///
/// Deliberately the same state machine the screen drives rather than a second
/// implementation: a scheduled job and a keypress must not be able to disagree
/// about what stopping a daemon means.
pub fn headless(action: Action, timeout: Duration) -> Result<String> {
    let mut app = App::new()?;
    app.on_key(KeyEvent::new(
        KeyCode::Char(action.key()),
        KeyModifiers::NONE,
    ))?;

    let deadline = Instant::now() + timeout;
    while app.pending.is_some() && Instant::now() < deadline {
        app.poll_pending()?;
        std::thread::sleep(TICK);
    }
    if let Some(p) = &app.pending {
        // Say which phase it is stuck in. "did not settle" alone cannot tell
        // "still loading the embedding model" from "the port is already held",
        // and those want opposite responses from whoever reads it.
        anyhow::bail!(
            "{} did not settle within {}s — still {}",
            action.label(),
            timeout.as_secs(),
            p.describe()
        );
    }
    Ok(app.status)
}

/// A daemon action asked for without a terminal.
///
/// A `char` used to cross this boundary, which made the keymap the CLI's API:
/// `on_key` ends in `_ => {}`, so an action the screen did not recognise started
/// no transition, exited the wait immediately and was reported as success. An
/// enum cannot name an action that does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Serve,
    Stop,
    Restart,
}

impl Action {
    /// The key the screen binds this to. Kept here rather than at the call site so
    /// that a rebinding cannot leave the CLI pressing a key that means something
    /// else — the point of sharing the state machine is that the two agree.
    fn key(self) -> char {
        match self {
            Action::Serve => 's',
            Action::Stop => 'x',
            Action::Restart => 'R',
        }
    }

    fn label(self) -> &'static str {
        match self {
            Action::Serve => "serve",
            Action::Stop => "stop",
            Action::Restart => "restart",
        }
    }
}

impl Pending {
    /// The phase, for a message to someone who cannot see the screen.
    fn describe(&self) -> &'static str {
        match self {
            Pending::FirstBuild { .. } => "building the index for the first time",
            Pending::Restarting { .. } => "waiting for the old process to exit",
            Pending::Stopping { .. } => "waiting for the process to exit",
            Pending::Starting { .. } => "starting up — the embedding model loads slowly",
        }
    }
}

/// Draw one frame to an in-memory backend and return it as text, after feeding
/// `keys` to the keymap and letting any transition they started settle.
///
/// There is no other way to inspect the screen from a script, and a layout — or
/// a daemon state machine — that is never checked drifts.
pub fn render_once(width: u16, height: u16, keys: &str, settle: Duration) -> Result<String> {
    let mut app = App::new()?;
    for ch in keys.chars() {
        // Tab and Esc have no character to type, and both now change what the
        // screen shows, so a harness that could not send them could not check
        // the pane they switch to.
        let code = match ch {
            '\t' => KeyCode::Tab,
            '\n' => KeyCode::Enter,
            '\x1b' => KeyCode::Esc,
            c => KeyCode::Char(c),
        };
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE))?;
    }

    // The same poll the event loop runs, minus the terminal.
    let deadline = Instant::now() + settle;
    let busy = |a: &App| {
        a.pending.is_some()
            || a.job.as_ref().is_some_and(|j| !j.finished())
            || a.query
                .as_ref()
                .and_then(|q| q.search.as_ref())
                .is_some_and(|s| !s.finished())
    };
    while busy(&app) && Instant::now() < deadline {
        app.poll_job()?;
        app.poll_pending()?;
        app.poll_search();
        std::thread::sleep(TICK);
    }
    app.refresh()?;

    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
    term.draw(|f| app.draw(f))?;
    Ok(term.backend().to_string())
}

struct App {
    library: Library,
    env: env::Env,
    /// Index into `library.sources`. The sidebar lists books and nothing else,
    /// so there is no row model between the two.
    selected: usize,
    last_scan: Instant,
    status: String,
    /// The daemon's transition, if it is in one. There is one daemon, so there is
    /// at most one of these.
    pending: Option<Pending>,
    /// One at a time, deliberately: indexing is the memory-hungry phase and sits
    /// at roughly 3GB resident.
    job: Option<job::Job>,
    focus: Focus,
    /// The search pane, while it is open.
    query: Option<Query>,
    /// The daemon log. Four of the messages this screen can show end in "see
    /// daemon.log"; this is that log, so the sentence stops being a dead end.
    log: Vec<String>,
    /// Lines scrolled back from the tail. Zero means pinned to the newest line,
    /// which is where a startup or a first build is watched from.
    log_scroll: usize,
    /// Columns added to (or taken off) the sidebar's measured width by the
    /// resize keys. The measurement is what a fresh library gets; this is the
    /// user disagreeing with it, and it survives a refresh.
    width_adjust: i16,
    /// The daemon this process spawned. Held only so it can be reaped: an exited
    /// child that is never waited on stays a zombie, and a zombie still answers
    /// `kill(pid, 0)`, which would stall every transition below.
    child: Option<Child>,
}

impl App {
    fn new() -> Result<Self> {
        let root = discover::books_root();
        let library = discover::scan(&root)?;
        let (environment, created) = env::load_or_create(&root)?;
        let mut app = Self {
            library,
            env: environment,
            selected: 0,
            last_scan: Instant::now(),
            status: if created {
                format!("wrote {}", tilde(&env::path(&root)))
            } else {
                String::new()
            },
            pending: None,
            job: None,
            focus: Focus::Tree,
            query: None,
            log: Vec::new(),
            log_scroll: 0,
            width_adjust: 0,
            child: None,
        };
        app.clamp_selection();
        Ok(app)
    }

    fn event_loop(&mut self, term: &mut DefaultTerminal) -> Result<()> {
        loop {
            term.draw(|f| self.draw(f))?;

            if event::poll(TICK)?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && self.on_key(key)?
            {
                return Ok(());
            }

            self.poll_job()?;
            self.poll_pending()?;
            self.poll_search();

            if self.last_scan.elapsed() >= REFRESH_EVERY {
                self.refresh()?;
            }
        }
    }

    /// Returns true when the app should quit.
    fn on_key(&mut self, key: KeyEvent) -> Result<bool> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(true);
        }
        // Checked before anything else: while the query pane has focus a `q` is a
        // letter of the question, not the quit key.
        if self.focus == Focus::Query {
            self.on_query_key(key);
            return Ok(false);
        }
        // A finished job stays on screen until acknowledged, so a run that ended
        // while you were looking elsewhere is not lost. Any key dismisses it.
        if self.job.as_ref().is_some_and(job::Job::finished) {
            self.job = None;
        }
        match key.code {
            KeyCode::Char('q') => return Ok(true),
            // From the log, Esc means "back to the tree" rather than "quit":
            // leaving the app is not what a reader of a stack trace wants next.
            KeyCode::Esc if self.focus == Focus::Log => self.focus = Focus::Tree,
            KeyCode::Esc => return Ok(true),
            KeyCode::Tab => {
                // The query pane joins the cycle only while it is open, so tab
                // never lands the cursor somewhere with nothing on screen.
                self.focus = match self.focus {
                    Focus::Tree if self.query.is_some() => Focus::Query,
                    Focus::Tree => Focus::Log,
                    // Unreachable: the query pane handles its own keys, and binds
                    // tab to widening the scope instead.
                    Focus::Query => Focus::Log,
                    Focus::Log => Focus::Tree,
                };
            }
            // The cursor keys address whichever pane has focus; every action key
            // below stays global, so a daemon can be restarted from the log.
            KeyCode::Down | KeyCode::Char('j') if self.focus == Focus::Log => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
            KeyCode::Up | KeyCode::Char('k') if self.focus == Focus::Log => {
                self.log_scroll = (self.log_scroll + 1).min(self.log.len().saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') => {
                self.selected = self.library.sources.len().saturating_sub(1);
            }
            // The horizontal keys resize the split. They used to fold the book
            // list away, which is what a sidebar too narrow to hold a slug was
            // for; a sidebar measured to fit its longest slug does not need it.
            KeyCode::Left | KeyCode::Char('h') => self.nudge_width(-2),
            KeyCode::Right | KeyCode::Char('l') => self.nudge_width(2),
            // Enter used to fold the tree. It now opens the pane that answers the
            // question the whole index exists to answer.
            KeyCode::Enter | KeyCode::Char('/') => self.open_query(),
            KeyCode::Char('r') => {
                self.refresh()?;
                self.status = "refreshed".into();
            }
            KeyCode::Char('s') => self.start()?,
            KeyCode::Char('x') => self.stop()?,
            KeyCode::Char('R') => self.restart()?,
            KeyCode::Char('i') => self.start_reindex(job::Kind::Smart),
            KeyCode::Char('F') => self.start_reindex(job::Kind::Full),
            _ => {}
        }
        self.sync_log();
        Ok(false)
    }

    /// Re-read the daemon log. Cheap enough to run on every keypress and every
    /// 3-second tick: it is a 64KB read of a file already in the page cache,
    /// which is what makes a live tail possible without a watcher thread.
    fn sync_log(&mut self) {
        self.log = daemon::log_tail(&self.library.root, LOG_LINES);
        self.log_scroll = self.log_scroll.min(self.log.len().saturating_sub(1));
    }

    fn refresh(&mut self) -> Result<()> {
        // Books are keyed by slug, not by position: a conversion finishing during
        // a refresh inserts a row alphabetically and would otherwise slide the
        // cursor onto a different book.
        let anchor = self.selected_source().map(|s| s.slug.clone());
        self.library = discover::scan(&discover::books_root())?;
        if let Some(anchor) = anchor
            && let Some(i) = self.library.sources.iter().position(|s| s.slug == anchor)
        {
            self.selected = i;
        }
        self.clamp_selection();
        self.last_scan = Instant::now();
        self.sync_log();
        Ok(())
    }

    fn clamp_selection(&mut self) {
        self.selected = self
            .selected
            .min(self.library.sources.len().saturating_sub(1));
    }

    fn move_selection(&mut self, delta: isize) {
        if self.library.sources.is_empty() {
            return;
        }
        let n = self.library.sources.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;

        // Keep an open, book-scoped query on the book under the cursor, so moving
        // and searching again does what it looks like it does. A query widened to
        // the whole library stays widened.
        let slug = self.library.sources.get(self.selected).map(|s| s.slug.clone());
        if let Some(q) = self.query.as_mut()
            && q.category.is_some()
        {
            q.category = slug;
        }
    }

    /// Widen or narrow the sidebar. Clamped at draw time against the terminal's
    /// actual width, so this only has to stop the offset running away.
    fn nudge_width(&mut self, delta: i16) {
        self.width_adjust = (self.width_adjust + delta).clamp(-40, 80);
    }

    fn selected_source(&self) -> Option<&Source> {
        self.library.sources.get(self.selected)
    }

    /// Open the search pane on the selected book, or re-focus one already open.
    ///
    /// Re-scoping on every open is deliberate: `\u{21b5}` on a book row means
    /// "search this book", and a pane left pointing at whatever was selected
    /// three moves ago would silently answer about the wrong one.
    fn open_query(&mut self) {
        let Some(slug) = self.selected_source().map(|s| s.slug.clone()) else {
            self.status = "no books to search".into();
            return;
        };
        match self.query.as_mut() {
            Some(q) => q.category = Some(slug),
            None => self.query = Some(Query::new(slug)),
        }
        self.focus = Focus::Query;
    }

    fn on_query_key(&mut self, key: KeyEvent) {
        // Closing takes the pane with it, so it cannot run under the borrow the
        // rest of this needs.
        if key.code == KeyCode::Esc {
            self.query = None;
            self.focus = Focus::Tree;
            return;
        }
        let port = self.library.index.port;
        let selected = self.selected_source().map(|s| s.slug.clone());
        let Some(q) = self.query.as_mut() else {
            self.focus = Focus::Tree;
            return;
        };
        match key.code {
            KeyCode::Enter => {
                let query = q.input.trim().to_string();
                if !query.is_empty() {
                    q.scroll = 0;
                    q.search = Some(job::Search::run(port, query, q.category.clone()));
                }
            }
            KeyCode::Backspace => {
                q.input.pop();
            }
            // Widen to the whole library and back. The narrow scope is the book
            // under the cursor, so the toggle has somewhere to return to.
            KeyCode::Tab => {
                q.category = match q.category {
                    Some(_) => None,
                    None => selected,
                };
            }
            KeyCode::Down => q.scroll = (q.scroll + 1).min(q.scroll_max.get()),
            KeyCode::Up => q.scroll = q.scroll.saturating_sub(1),
            KeyCode::Char(c) => q.input.push(c),
            _ => {}
        }
    }

    fn poll_search(&mut self) {
        if let Some(q) = self.query.as_mut()
            && let Some(s) = q.search.as_mut()
        {
            s.poll();
        }
    }
}

// ----------------------------------------------------------- daemon control

impl App {
    fn start(&mut self) -> Result<()> {
        let ix = self.library.index.clone();
        if self.pending.is_some() {
            self.status = "busy".into();
            return Ok(());
        }
        if let DaemonState::Running { pid } = ix.daemon {
            self.status = format!("already running (pid {pid})");
            return Ok(());
        }

        let fresh = ix.chunks.unwrap_or(0) == 0;
        let log_offset = daemon::log_len(&ix.root);
        match daemon::spawn(&ix.root, &self.env) {
            Ok(child) => {
                let pid = child.id();
                self.child = Some(child);
                if fresh {
                    self.pending = Some(Pending::FirstBuild {
                        pid,
                        log_offset,
                        since: Instant::now(),
                        probed: Instant::now(),
                    });
                    self.status = "first build — indexing, then restarting".into();
                } else {
                    self.pending = Some(Pending::Starting {
                        pid,
                        since: Instant::now(),
                    });
                    self.status = format!("starting (pid {pid}) on :{}", ix.port);
                }
            }
            Err(e) => self.status = format!("{e}"),
        }
        self.refresh()
    }

    fn stop(&mut self) -> Result<()> {
        let (root, state) = (
            self.library.root.clone(),
            self.library.index.daemon.clone(),
        );
        if self.pending.is_some() {
            self.status = "busy".into();
            return Ok(());
        }
        match state {
            DaemonState::Running { pid } => {
                daemon::term(pid);
                self.pending = Some(Pending::Stopping {
                    pid,
                    since: Instant::now(),
                });
                self.status = "stopping…".into();
            }
            DaemonState::Stale { pid } => {
                daemon::clear_pidfile(&root);
                self.status = format!("cleared stale pidfile ({pid})");
            }
            DaemonState::Stopped => self.status = "not running".into(),
        }
        self.refresh()
    }

    fn restart(&mut self) -> Result<()> {
        let state = self.library.index.daemon.clone();
        if self.pending.is_some() {
            self.status = "busy".into();
            return Ok(());
        }
        let DaemonState::Running { pid } = state else {
            // Nothing to restart; starting is what was meant.
            return self.start();
        };
        daemon::term(pid);
        self.pending = Some(Pending::Restarting {
            pid,
            since: Instant::now(),
        });
        self.status = "restarting…".into();
        self.refresh()
    }

    /// Ask the daemon to reindex, and watch it from a thread.
    fn start_reindex(&mut self, kind: job::Kind) {
        let ix = &self.library.index;
        if self.job.is_some() {
            self.status = "a job is already running".into();
            return;
        }
        if self.pending.is_some() {
            self.status = "busy".into();
            return;
        }
        if !ix.daemon.is_running() {
            self.status = "not running — press s first".into();
            return;
        }
        self.job = Some(job::Job::reindex(ix.port, kind));
        self.status = format!("{} started", kind.label());
    }

    /// Drain the running job. Once it ends, re-read the disk so the new chunk
    /// count and BM25 figure appear without waiting for the next refresh.
    fn poll_job(&mut self) -> Result<()> {
        let Some(job) = self.job.as_mut() else {
            return Ok(());
        };
        let was_finished = job.finished();
        job.poll();
        if job.finished() && !was_finished {
            let kind = job.kind;
            self.status = match job.outcome.as_ref() {
                Some(Ok(s)) => format!("{} finished — {s}", kind.label()),
                Some(Err(e)) => format!("{} failed — {e}", kind.label()),
                None => String::new(),
            };
            self.refresh()?;
        }
        Ok(())
    }

    /// Advance the daemon if it is mid-transition. Runs on the same 200ms poll
    /// that waits for a keypress, which is why a 900-second first build costs
    /// nothing.
    fn poll_pending(&mut self) -> Result<()> {
        self.reap();
        let Some(state) = self.pending.take() else {
            return Ok(());
        };
        let (root, port) = (self.library.root.clone(), self.library.index.port);
        let mut changed = false;

        match state {
            Pending::FirstBuild {
                pid,
                log_offset,
                since,
                probed,
            } => {
                // 4.8.5 prints the end of the build to the log; 4.9 and later
                // report it only through the MCP status, which is a network call,
                // so it is asked every few seconds rather than on every tick.
                let probe = probed.elapsed() >= FIRST_BUILD_PROBE;
                let done = daemon::indexed_since(&root, log_offset)
                    || (probe && daemon::listening(port) && job::indexed_and_idle(port));
                if done {
                    daemon::term(pid);
                    self.status = "indexed — restarting to build BM25 once".into();
                    self.pending = Some(Pending::Restarting {
                        pid,
                        since: Instant::now(),
                    });
                } else if since.elapsed() > FIRST_BUILD_TIMEOUT {
                    self.status = "initial indexing stalled — see daemon.log".into();
                    changed = true;
                } else {
                    self.pending = Some(Pending::FirstBuild {
                        pid,
                        log_offset,
                        since,
                        probed: if probe { Instant::now() } else { probed },
                    });
                }
            }
            Pending::Restarting { pid, since } => {
                if daemon::alive(pid) {
                    self.escalate(pid, since, state, &mut changed);
                } else {
                    daemon::clear_stale_lock(&root, pid);
                    match daemon::spawn(&root, &self.env) {
                        Ok(child) => {
                            let new_pid = child.id();
                            self.child = Some(child);
                            self.pending = Some(Pending::Starting {
                                pid: new_pid,
                                since: Instant::now(),
                            });
                            self.status = "restarted, starting up".into();
                        }
                        Err(e) => self.status = format!("restart failed — {e}"),
                    }
                    changed = true;
                }
            }
            Pending::Stopping { pid, since } => {
                if daemon::alive(pid) {
                    self.escalate(pid, since, state, &mut changed);
                } else {
                    daemon::clear_stale_lock(&root, pid);
                    daemon::clear_pidfile(&root);
                    self.status = "stopped".into();
                    changed = true;
                }
            }
            Pending::Starting { pid, since } => {
                // Both, not either: the port proves it can serve, the lock proves
                // the process serving is the one we just started.
                // And ready: 5.2 listens before it has finished checking the index.
                if daemon::serving_pid(&root) == Some(pid)
                    && daemon::listening(port)
                    && crate::mcp::ready(port)
                {
                    self.status = format!("up on :{port}");
                    changed = true;
                } else if !daemon::alive(pid) {
                    self.status = "exited during startup — see daemon.log".into();
                    changed = true;
                } else if since.elapsed() > STARTUP_TIMEOUT {
                    self.status = "still not serving — see daemon.log".into();
                    changed = true;
                } else {
                    self.pending = Some(Pending::Starting { pid, since });
                }
            }
        }

        if changed {
            self.refresh()?;
        }
        Ok(())
    }

    /// A process that ignores SIGTERM gets SIGKILL, and one that ignores that is
    /// reported rather than waited on forever.
    fn escalate(&mut self, pid: u32, since: Instant, state: Pending, changed: &mut bool) {
        if since.elapsed() > KILL_GRACE {
            self.status = format!("pid {pid} survived SIGKILL — see daemon.log");
            *changed = true;
            return;
        }
        if since.elapsed() > TERM_GRACE {
            daemon::kill(pid);
        }
        self.pending = Some(state);
    }

    /// Collect the exited child. Until reaped a child is a zombie, and a zombie
    /// still answers `kill(pid, 0)` — every transition above would stall on it.
    fn reap(&mut self) {
        if let Some(child) = self.child.as_mut()
            // Err means `daemon::alive` already reaped it: gone all the same.
            && !matches!(child.try_wait(), Ok(None))
        {
            self.child = None;
        }
    }
}

// ---------------------------------------------------------------- rendering

impl App {
    fn draw(&self, f: &mut ratatui::Frame) {
        let attention = self.attention_lines();
        // The bottom slot belongs to a running job while there is one, and to
        // problems otherwise. Neither costs a row when there is nothing to say.
        let bottom_h = if self.job.is_some() {
            4
        } else if attention.is_empty() {
            0
        } else {
            (attention.len() as u16 + 2).min(8)
        };

        // The status gets its own row rather than sharing the footer: appended to
        // the key line it pushed the rightmost binds off an 80-column screen.
        let status_h = u16::from(!self.status.is_empty());
        // Every bind stays on screen at 80 columns by wrapping onto a second row,
        // rather than having the rightmost ones silently truncated away. The row
        // is only spent when the keys genuinely do not fit.
        let footer = pack(self.footer_items(), f.area().width as usize);
        let keys_h = footer.len() as u16;
        let [header, main, warn, keys, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(6),
            Constraint::Length(bottom_h),
            Constraint::Length(keys_h),
            Constraint::Length(status_h),
        ])
        .areas(f.area());

        f.render_widget(Paragraph::new(self.header_line()), header);

        // Negative spacing: the panes overlap by exactly the one row or column
        // their borders occupy, so the three frames share their rules instead of
        // drawing two side by side. `merge_borders` on each block then composes
        // the crossings into real junctions.
        let [left, right] = Layout::horizontal([
            Constraint::Length(self.tree_width(f.area().width)),
            Constraint::Min(30),
        ])
        .spacing(-1)
        .areas(main);

        // One row more than the borderless version needed: the log now has a
        // bottom rule of its own as well as the shared top one.
        let log_h = (right.height * 35 / 100).clamp(4, 13);
        let [detail, log] = Layout::vertical([Constraint::Min(8), Constraint::Length(log_h)])
            .spacing(-1)
            .areas(right);

        // A shared border cell keeps the style of whichever block drew it last,
        // so the focused pane draws last and keeps its outline whole rather than
        // having a dim neighbour eat one of its edges.
        match self.focus {
            Focus::Tree => {
                self.draw_middle(f, detail);
                self.draw_log(f, log);
                self.draw_tree(f, left);
            }
            Focus::Query => {
                self.draw_tree(f, left);
                self.draw_log(f, log);
                self.draw_middle(f, detail);
            }
            Focus::Log => {
                self.draw_tree(f, left);
                self.draw_middle(f, detail);
                self.draw_log(f, log);
            }
        }

        match &self.job {
            Some(j) => self.draw_job(f, warn, j),
            None if bottom_h > 0 => self.draw_attention(f, warn, attention),
            None => {}
        }
        f.render_widget(Paragraph::new(Text::from(footer)), keys);
        if status_h > 0 {
            f.render_widget(
                Paragraph::new(Line::styled(
                    format!(" {}", self.status),
                    Style::new().fg(DIM),
                )),
                status,
            );
        }
    }

    /// The right column's upper pane: the selected book, or the search that has
    /// taken its place.
    ///
    /// The query pane evicts the detail rather than claiming a slot of its own:
    /// on a 24-row terminal there is no third pane's worth of height to spend,
    /// and reading a book's byte size is not what you are doing while searching
    /// it.
    fn draw_middle(&self, f: &mut ratatui::Frame, area: Rect) {
        match self.query.as_ref() {
            Some(q) => self.draw_query(f, area, q),
            None => self.draw_detail(f, area),
        }
    }

    /// One pane's frame. Every pane uses this, which is what makes the shared
    /// rules line up: same corner set, same merge strategy, same padding.
    fn pane_block(&self, title: String, focused: bool) -> Block<'static> {
        let accent = Style::new().fg(if focused { ACCENT } else { DIM });
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(accent)
            // Composes crossings into junctions where two frames meet, instead of
            // the second frame overwriting the first and leaving a doubled rule.
            //
            // `Fuzzy`, not `Exact`: these frames are rounded, and Unicode has no
            // rounded T-junction, so `Exact` finds no composite for `\u{256d}`
            // over `\u{256e}` and falls straight back to replacing it. `Fuzzy`
            // takes the nearest match and gives the `\u{252c}` that is wanted.
            .merge_borders(MergeStrategy::Fuzzy)
            .padding(Padding::horizontal(1))
            .title(Span::styled(title, accent))
    }

    /// The index summary, in one row across the top.
    ///
    /// It used to be the first row of the sidebar, which made the sidebar a tree
    /// of two kinds of thing and cost every book row an indent. Up here it is
    /// always visible whatever the cursor is on, and the sidebar is a list of
    /// books.
    fn header_line(&self) -> Line<'static> {
        let ix = &self.library.index;
        let (glyph, colour) = daemon_glyph(&ix.daemon);
        let state = match self.pending.as_ref() {
            // The longer label, with its elapsed timer: during a transition it is
            // the only thing on this line anyone is reading, and it may push the
            // counts off a narrow terminal for the seconds it lasts.
            Some(p) => Span::styled(pending_label(p), Style::new().fg(ACCENT)),
            None => Span::styled(
                match ix.daemon {
                    DaemonState::Running { pid } => format!("up (pid {pid})"),
                    DaemonState::Stale { pid } => format!("stale pidfile ({pid})"),
                    DaemonState::Stopped => "stopped".into(),
                },
                Style::new().fg(colour),
            ),
        };

        // BM25 is reported nowhere else, and when it is wrong only keyword
        // ranking breaks — so it earns a slot on a line that is always on screen.
        let health = ix.bm25_health();
        let bm25 = match (ix.bm25, health) {
            (Some(n), _) if !ix.bm25_current => Span::styled(
                format!("bm25 {n} (previous run)"),
                Style::new().fg(DIM),
            ),
            (Some(n), Bm25Health::Ok) => {
                Span::styled(format!("bm25 {n} ok"), Style::new().fg(Color::Green))
            }
            (Some(n), Bm25Health::Duplicated(k)) => Span::styled(
                format!("bm25 {n} populated {k}x"),
                Style::new().fg(Color::Red),
            ),
            (Some(n), Bm25Health::Unknown) => {
                Span::styled(format!("bm25 {n} (outdated)"), Style::new().fg(DIM))
            }
            (Some(n), _) => Span::styled(
                format!("bm25 {n} {}", health_label(health)),
                Style::new().fg(Color::Yellow),
            ),
            (None, _) => Span::styled("bm25 unknown", Style::new().fg(DIM)),
        };

        let dim = Style::new().fg(DIM);
        Line::from(vec![
            Span::raw(" "),
            Span::styled(glyph, Style::new().fg(colour)),
            Span::styled(format!(" :{}  ", ix.port), dim),
            state,
            Span::styled(
                match self.indexing() {
                    (true, Some(percent)) => format!("   indexing {percent}%"),
                    (true, None) => "   indexing".into(),
                    (false, _) => String::new(),
                },
                Style::new().fg(ACCENT),
            ),
            Span::styled("   ", dim),
            match ix.chunks {
                Some(n) => Span::styled(format!("{n} chunks"), dim),
                None => Span::styled("never indexed", Style::new().fg(Color::Yellow)),
            },
            Span::styled("   ", dim),
            bm25,
            Span::styled(format!("   {}", human_bytes(ix.index_bytes)), dim),
        ])
    }

    /// Whether the daemon is indexing, and how far it is.
    ///
    /// A job started from this screen reports its own progress. A pass the daemon
    /// started by itself shows up only in its log.
    fn indexing(&self) -> (bool, Option<u8>) {
        match self.job.as_ref().filter(|j| !j.finished()) {
            Some(j) => (true, j.progress.percent),
            None if matches!(self.pending, Some(Pending::FirstBuild { .. })) => (true, None),
            None => (self.library.index.indexing, self.library.index.percent),
        }
    }

    /// How wide the sidebar has to be to hold its longest slug, within reason.
    ///
    /// Measured rather than fixed: the old 34 columns truncated the longest slug
    /// here (`a-philosophy-of-software-design`, 31 wide) and squeezed the file
    /// count down to `15 f`. The resize keys move this, they do not replace it.
    fn tree_width(&self, total: u16) -> u16 {
        // border 2, padding 2, cursor bar 1, column gap 1, and the meta column.
        const CHROME: u16 = 6 + META_W;
        let longest = self
            .library
            .sources
            .iter()
            .map(|s| UnicodeWidthStr::width(s.slug.as_str()) as u16)
            .max()
            .unwrap_or(0);
        let want = i32::from(longest + CHROME) + i32::from(self.width_adjust);
        // Never past half the screen: the detail pane and the log live in what is
        // left, and a book with a pathological slug must not swallow them.
        let ceiling = i32::from((total / 2).max(MIN_TREE_W));
        want.clamp(i32::from(MIN_TREE_W), ceiling) as u16
    }

    fn draw_tree(&self, f: &mut ratatui::Frame, area: Rect) {
        let rows: Vec<TableRow> = self.library.sources.iter().map(|s| self.tree_row(s)).collect();
        // Constraint layout rather than hand-computed offsets: the name column
        // absorbs the pane's width, and truncation is the table's problem.
        let table = Table::new(rows, [Constraint::Fill(1), Constraint::Length(META_W)])
            .block(self.pane_block(
                format!(" {} ", tilde(&self.library.root)),
                self.focus == Focus::Tree,
            ))
            // A tint plus an accent bar, rather than reverse video: the cursor has
            // to be findable at a glance without inverting a whole row.
            .row_highlight_style(Style::new().bg(SEL_BG).add_modifier(Modifier::BOLD))
            .highlight_symbol(Span::styled("\u{258e}", Style::new().fg(ACCENT)))
            // Reserve the bar's column on every row, so rows do not shift sideways
            // as the selection moves over them.
            .highlight_spacing(HighlightSpacing::Always);

        let mut state = TableState::default().with_selected(Some(self.selected));
        f.render_stateful_widget(table, area, &mut state);

        // Without this the list scrolls silently: on a short terminal the tree
        // runs out of rows with nothing to say that it has.
        //
        // On the left edge, not the right: the right one is shared with the detail
        // pane now, and a thumb drawn into it would punch a hole in that pane's
        // border for as many rows as the thumb is long.
        let visible = area.height.saturating_sub(2) as usize;
        if self.library.sources.len() > visible {
            let mut sb = ScrollbarState::new(self.library.sources.len()).position(self.selected);
            f.render_stateful_widget(
                scrollbar(ScrollbarOrientation::VerticalLeft),
                area.inner(Margin {
                    vertical: 1,
                    horizontal: 0,
                }),
                &mut sb,
            );
        }
    }

    /// One table row: the slug, and right-aligned its file count, or what still
    /// has to happen before the book is indexed.
    fn tree_row(&self, s: &Source) -> TableRow<'static> {
        // A book with no category is indexed but unreachable by name, which is
        // the one thing that can still be wrong with one.
        let meta = if self.library.index.addresses(&s.slug) {
            let (text, colour) = book_state(s, self.indexing().0);
            Line::styled(text, Style::new().fg(colour))
        } else {
            Line::styled("general", Style::new().fg(Color::Red))
        };
        TableRow::new([
            Cell::from(s.slug.clone()),
            Cell::from(meta.right_aligned()),
        ])
    }

    fn draw_log(&self, f: &mut ratatui::Frame, area: Rect) {
        let visible = area.height.saturating_sub(2) as usize;
        let end = self.log.len().saturating_sub(self.log_scroll);
        let start = end.saturating_sub(visible);

        let lines: Vec<Line> = if self.log.is_empty() {
            vec![Line::styled("no log yet", Style::new().fg(DIM))]
        } else {
            self.log[start..end]
                .iter()
                .map(|l| Line::styled(l.clone(), Style::new().fg(DIM)))
                .collect()
        };

        let title = if self.log_scroll > 0 {
            format!(" daemon.log  -{} ", self.log_scroll)
        } else {
            " daemon.log ".to_string()
        };
        f.render_widget(
            Paragraph::new(Text::from(lines))
                .block(self.pane_block(title, self.focus == Focus::Log)),
            area,
        );

        // The pane that actually scrolls. It carried only a `-12` in its title
        // while the tree — which rarely overflows — had the bar.
        if self.log.len() > visible {
            let mut sb = ScrollbarState::new(self.log.len())
                .position(self.log.len().saturating_sub(1 + self.log_scroll));
            f.render_stateful_widget(
                scrollbar(ScrollbarOrientation::VerticalRight),
                area.inner(Margin {
                    vertical: 1,
                    horizontal: 0,
                }),
                &mut sb,
            );
        }
    }

    fn draw_query(&self, f: &mut ratatui::Frame, area: Rect, q: &Query) {
        let dim = Style::new().fg(DIM);
        let focused = self.focus == Focus::Query;
        let scope = q.category.clone().unwrap_or_else(|| "every book".into());

        let block = self.pane_block(format!(" search \u{b7} {scope} "), focused);
        let inner = block.inner(area);
        f.render_widget(block, area);

        // The prompt is pinned above the results rather than scrolling with them.
        // It keeps the question readable while you page through what it found,
        // and it guarantees the cursor below always has a cell to sit in.
        let [head, results] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);

        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::new().fg(ACCENT)),
                Span::raw(q.input.clone()),
            ])),
            head,
        );
        if focused {
            // The real terminal cursor, not a block glyph standing in for one: it
            // blinks, and it takes whatever shape the user's terminal is set to.
            // By display width, so a pasted em dash does not push it off by one.
            f.set_cursor_position((
                head.x + 2 + UnicodeWidthStr::width(q.input.as_str()) as u16,
                head.y,
            ));
        }

        let mut body = Vec::new();
        match q.search.as_ref() {
            None => body.push(Line::styled("type a question, then \u{21b5}", dim)),
            Some(s) => match s.outcome.as_ref() {
                None => body.push(Line::styled(
                    format!("searching \u{2026} ({}s)", s.elapsed().as_secs()),
                    Style::new().fg(ACCENT),
                )),
                Some(Err(e)) => body.push(Line::styled(e.clone(), Style::new().fg(Color::Red))),
                Some(Ok(hits)) if hits.is_empty() => body.push(Line::styled(
                    format!("nothing matched \u{201c}{}\u{201d}", s.query),
                    dim,
                )),
                Some(Ok(hits)) => {
                    for (i, h) in hits.iter().enumerate() {
                        body.push(Line::from(vec![
                            Span::styled(format!("{:>2}  ", i + 1), dim),
                            Span::styled(format!("{:.2}  ", h.score), Style::new().fg(ACCENT)),
                            Span::styled(h.filename.clone(), dim),
                        ]));
                        // The heading carries the page number the daemon already
                        // put on the chunk, which is the whole point of citing a
                        // hit rather than merely showing it.
                        body.push(Line::styled(
                            format!("    {}", h.heading),
                            Style::new().add_modifier(Modifier::BOLD),
                        ));
                        // Wrapped by hand rather than by `Paragraph`, whose
                        // wrapping starts every continuation line at column zero
                        // and so throws the hits' indent away.
                        body.extend(wrapped(&h.snippet, inner.width as usize, 4));
                        body.push(Line::raw(""));
                    }
                }
            },
        }

        q.scroll_max
            .set(body.len().saturating_sub(results.height as usize));
        let scroll = q.scroll.min(q.scroll_max.get());
        f.render_widget(
            Paragraph::new(Text::from(body)).scroll((scroll as u16, 0)),
            results,
        );

        if q.scroll_max.get() > 0 {
            let mut sb = ScrollbarState::new(q.scroll_max.get()).position(scroll);
            f.render_stateful_widget(
                scrollbar(ScrollbarOrientation::VerticalRight),
                // The pane's own right border column, between its corners.
                Rect {
                    x: area.x + area.width.saturating_sub(1),
                    y: results.y,
                    width: 1,
                    height: results.height,
                },
                &mut sb,
            );
        }
    }

    fn draw_detail(&self, f: &mut ratatui::Frame, area: Rect) {
        // The book's name is the pane's title now. It used to be the first body
        // line because the pane had no frame to put it on.
        let (title, lines) = match self.selected_source() {
            Some(s) => (format!(" book \u{b7} {} ", s.slug), self.source_detail(s)),
            None => (format!(" {} ", tilde(&self.library.root)), empty_detail()),
        };
        f.render_widget(
            Paragraph::new(Text::from(lines)).block(self.pane_block(title, false)),
            area,
        );
    }

    fn source_detail(&self, s: &Source) -> Vec<Line<'static>> {
        // Every book under sources/ is indexed. What one can still lack is a
        // category, without which its chunks are filed under `general` and a
        // scoped search refuses its slug.
        let addressable = self.library.index.addresses(&s.slug);
        vec![
            field(
                "title",
                match &s.title {
                    Some(tt) => Span::raw(tt.clone()),
                    None => Span::styled("no book.json", Style::new().fg(DIM)),
                },
            ),
            field("files", Span::raw(s.files.to_string())),
            field("index", index_state(s, self.indexing().0)),
            field("size", Span::raw(human_bytes(s.bytes))),
            field("path", Span::styled(tilde(&s.path), Style::new().fg(DIM))),
            field(
                "category",
                if addressable {
                    Span::raw(s.slug.clone())
                } else {
                    Span::styled(
                        "none — no scoped search can reach it; add it and rebuild",
                        Style::new().fg(Color::Yellow),
                    )
                },
            ),
        ]
    }

    /// Problems worth surfacing without being asked for them.
    fn attention_lines(&self) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        if !self.env.python.is_file() {
            out.push(Line::styled(
                format!(
                    "no interpreter at {} — fix `python` in {}",
                    tilde(&self.env.python),
                    tilde(&env::path(&self.library.root))
                ),
                Style::new().fg(Color::Red),
            ));
        }
        let ix = &self.library.index;
        // A stale pidfile is the one concern the model cannot judge: mid-action it
        // is expected rather than wrong, and `pending` is screen state.
        if let DaemonState::Stale { pid } = ix.daemon
            && self.pending.is_none()
        {
            out.push(Line::styled(
                format!("pidfile names pid {pid}, which is not running"),
                Style::new().fg(Color::Yellow),
            ));
        }
        for c in self.library.concerns() {
            let (text, colour) = match c {
                // Membership can no longer be wrong, but addressability still can:
                // without a category mapping the daemon refuses the name and files
                // the chunks under `general`. Whether it is currently in the index
                // depends on the last build, so this states what is always true.
                Concern::NoCategory(slug) => (
                    format!("{slug} — no category mapping; no scoped search can reach it"),
                    Color::Yellow,
                ),
                Concern::NoMarkdown(slug) => (
                    format!("{slug} — no markdown; the conversion did not finish"),
                    Color::Yellow,
                ),
                Concern::Bm25(h) => (
                    format!(
                        "bm25 {} against {} chunks; restart the daemon to rebuild it once",
                        health_label(h),
                        ix.chunks.unwrap_or(0)
                    ),
                    Color::Red,
                ),
            };
            out.push(Line::styled(text, Style::new().fg(colour)));
        }
        out
    }

    fn draw_attention(&self, f: &mut ratatui::Frame, area: Rect, lines: Vec<Line<'static>>) {
        f.render_widget(
            Paragraph::new(Text::from(lines)).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .title(" attention ")
                    .border_style(Style::new().fg(Color::Red)),
            ),
            area,
        );
    }

    fn draw_job(&self, f: &mut ratatui::Frame, area: Rect, j: &job::Job) {
        let (border, done) = match j.outcome.as_ref() {
            Some(Ok(summary)) => (
                Color::Green,
                Some(vec![
                    Line::styled(summary.clone(), Style::new().fg(Color::Green)),
                    Line::styled(
                        format!("took {}   any key to dismiss", dur(j.elapsed().as_secs())),
                        Style::new().fg(DIM),
                    ),
                ]),
            ),
            Some(Err(e)) => (
                Color::Red,
                Some(vec![
                    Line::styled(e.clone(), Style::new().fg(Color::Red)),
                    Line::styled("any key to dismiss", Style::new().fg(DIM)),
                ]),
            ),
            None => (ACCENT, None),
        };

        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .title(format!(" {} ", j.kind.label()))
            .border_style(Style::new().fg(border));
        let inner = block.inner(area);
        f.render_widget(block, area);

        if let Some(lines) = done {
            f.render_widget(Paragraph::new(Text::from(lines)), inner);
            return;
        }

        let p = &j.progress;
        let [top, bottom] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        let [meter, rest] = Layout::horizontal([
            Constraint::Length(inner.width.saturating_sub(4).clamp(8, 30)),
            Constraint::Min(0),
        ])
        .spacing(2)
        .areas(top);

        f.render_widget(
            // A real gauge rather than a string of full and empty blocks: it fills
            // in eighths, so 37% of 20 columns lands mid-cell instead of rounding
            // to a whole one. An unknown percentage draws an empty trough with no
            // label — the server reports none until it has counted the files.
            Gauge::default()
                .ratio(p.percent.map_or(0.0, |pc| f64::from(pc) / 100.0))
                .use_unicode(true)
                .gauge_style(Style::new().fg(ACCENT).bg(SEL_BG))
                .label(p.percent.map_or(String::new(), |pc| format!("{pc}%"))),
            meter,
        );

        let mut first = Vec::new();
        if let Some((done, total)) = p.files.filter(|(_, t)| *t > 0) {
            first.push(Span::raw(format!("{done}/{total} files   ")));
        }
        first.push(Span::styled(
            dur(j.elapsed().as_secs()),
            Style::new().fg(DIM),
        ));
        f.render_widget(Paragraph::new(Line::from(first)), rest);

        let mut second = vec![Span::styled(p.phase.clone(), Style::new().fg(DIM))];
        if let Some((done, total)) = p.chunks.filter(|(_, t)| *t > 0) {
            second.push(Span::raw(format!("   chunks {done}/{total}")));
        }
        if let Some(eta) = p.eta_seconds {
            second.push(Span::raw(format!("   eta {}", dur(eta))));
        }
        if p.errors > 0 {
            second.push(Span::styled(
                format!("   {} errors", p.errors),
                Style::new().fg(Color::Red),
            ));
        }
        f.render_widget(Paragraph::new(Line::from(second)), bottom);
    }

    /// The footer as whole key-plus-label units, so wrapping can never split
    /// one across rows.
    fn footer_items(&self) -> Vec<(Span<'static>, Span<'static>)> {
        // Grey out what the daemon's state does not allow, rather than hiding
        // it: a key that appears and disappears is harder to learn than one that
        // dims.
        // While typing, every key on the main footer is a letter. Showing them
        // would be showing binds that do not exist right now.
        if self.focus == Focus::Query {
            return vec![
                action("\u{21b5}", "search", true),
                action("tab", "scope", true),
                action("\u{2191}\u{2193}", "scroll", true),
                action("esc", "close", true),
            ];
        }
        let ix = &self.library.index;
        let busy = self.pending.is_some();
        let up = matches!(ix.daemon, DaemonState::Running { .. });
        let down = matches!(ix.daemon, DaemonState::Stopped);
        let idle = self.job.is_none();
        vec![
            action("↑↓", "move", true),
            action("s", "start", !busy && !up),
            action("x", "stop", !busy && !down),
            action("R", "restart", !busy),
            action("i", "reindex", idle && !busy && up),
            action("F", "rebuild", idle && !busy && up),
            action("\u{21b5}", "search", !self.library.sources.is_empty()),
            action("\u{2190}\u{2192}", "width", true),
            action("tab", "log", true),
            action("r", "refresh", true),
            action("q", "quit", true),
        ]
    }
}

// ------------------------------------------------------------------ helpers

/// Break `text` to `width` columns, indenting every line including the first.
///
/// By display width rather than character count, for the same reason `pad` is: a
/// book's prose is full of typographic quotes and em dashes, and one wide glyph
/// would push every following line over the edge.
fn wrapped(text: &str, width: usize, indent: usize) -> Vec<Line<'static>> {
    let room = width.saturating_sub(indent).max(1);
    let mut out = Vec::new();
    let mut line = String::new();
    let mut used = 0;

    for word in text.split_whitespace() {
        let w = UnicodeWidthStr::width(word);
        if used > 0 && used + 1 + w > room {
            out.push(Line::raw(format!("{}{line}", " ".repeat(indent))));
            line.clear();
            used = 0;
        }
        if used > 0 {
            line.push(' ');
            used += 1;
        }
        line.push_str(word);
        used += w;
    }
    if !line.is_empty() {
        out.push(Line::raw(format!("{}{line}", " ".repeat(indent))));
    }
    out
}

/// What the detail pane says with no book selected, which can only mean there
/// are none. Everything the old index pane showed now lives in the header.
fn empty_detail() -> Vec<Line<'static>> {
    vec![Line::styled(
        "no books converted yet — books add <book.pdf>",
        Style::new().fg(DIM),
    )]
}

fn field(label: &str, value: Span<'static>) -> Line<'static> {
    Line::from(vec![
        Span::styled(pad(label, 10), Style::new().fg(DIM)),
        value,
    ])
}

/// The one scrollbar shape: a thumb and nothing else.
///
/// Every bar here rides in a pane's border column, so a track symbol or an end
/// cap would be drawn over the rule it sits in.
fn scrollbar(orientation: ScrollbarOrientation) -> Scrollbar<'static> {
    Scrollbar::new(orientation)
        // A heavier segment of the rule the bar rides in, rather than the default
        // solid block: `\u{2588}` reads as a hole punched through the frame.
        .thumb_symbol("\u{2503}")
        .thumb_style(Style::new().fg(DIM))
        .track_symbol(None)
        .begin_symbol(None)
        .end_symbol(None)
}

fn dur(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {:02}s", s / 60, s % 60),
        s => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

fn pending_label(p: &Pending) -> String {
    match p {
        Pending::FirstBuild { since, .. } => format!(
            "first build — indexing ({}s), then a restart to build BM25 once",
            since.elapsed().as_secs()
        ),
        Pending::Restarting { .. } => "restarting…".into(),
        Pending::Stopping { .. } => "stopping…".into(),
        Pending::Starting { since, .. } => format!(
            "starting — loading the embedding model ({}s)",
            since.elapsed().as_secs()
        ),
    }
}

/// A footer key plus its label, dimmed together when it does not apply.
fn action(k: &str, label: &str, enabled: bool) -> (Span<'static>, Span<'static>) {
    let (ks, ls) = if enabled {
        (Style::new().add_modifier(Modifier::BOLD), Style::new())
    } else {
        let dim = Style::new().fg(DIM);
        (dim, dim)
    };
    (
        Span::styled(k.to_string(), ks),
        Span::styled(format!(" {label}"), ls),
    )
}

/// Lay the footer out across as few rows as it fits in, breaking only between
/// whole items. `Paragraph`'s own wrapping breaks at any space, which splits a
/// key from the label it names.
fn pack(items: Vec<(Span<'static>, Span<'static>)>, width: usize) -> Vec<Line<'static>> {
    const SEP: &str = "   ";
    let mut lines = Vec::new();
    let mut cur = vec![Span::raw(" ")];
    let mut used = 1;

    for (k, label) in items {
        let item = k.width() + label.width();
        if used > 1 && used + SEP.len() + item > width {
            lines.push(Line::from(std::mem::take(&mut cur)));
            cur.push(Span::raw(" "));
            used = 1;
        } else if used > 1 {
            cur.push(Span::raw(SEP));
            used += SEP.len();
        }
        cur.extend([k, label]);
        used += item;
    }
    lines.push(Line::from(cur));
    lines
}

/// A book's slot in the sidebar.
fn book_state(s: &Source, indexing: bool) -> (String, Color) {
    match (s.pending, indexing) {
        (0, _) => (format!("{} files", s.files), DIM),
        (_, true) => ("indexing".into(), ACCENT),
        (n, false) => (format!("{n} waiting"), Color::Yellow),
    }
}

/// The same state in the detail pane, where there is room to say what it means.
fn index_state(s: &Source, indexing: bool) -> Span<'static> {
    let files = if s.pending == 1 { "file" } else { "files" };
    match (s.pending, indexing) {
        (0, _) => Span::raw("up to date"),
        (n, true) => Span::styled(format!("indexing, {n} {files} to go"), Style::new().fg(ACCENT)),
        (n, false) => Span::styled(
            format!("waiting, {n} {files} to go"),
            Style::new().fg(Color::Yellow),
        ),
    }
}

fn daemon_glyph(d: &DaemonState) -> (&'static str, Color) {
    match d {
        DaemonState::Running { .. } => ("●", Color::Green),
        DaemonState::Stale { .. } => ("!", Color::Yellow),
        DaemonState::Stopped => ("○", DIM),
    }
}

/// Pad to `width` terminal columns.
///
/// By display width, not character count: a slug is usually ASCII, where the two
/// agree, but a single wide or combining character in one makes every column to
/// its right in that pane wrong.
fn pad(s: &str, width: usize) -> String {
    let mut out = s.to_string();
    for _ in UnicodeWidthStr::width(s)..width {
        out.push(' ');
    }
    out
}

/// `~`-shortened path, so long absolute paths do not eat the pane.
fn tilde(p: &Path) -> String {
    let s = p.display().to_string();
    match std::env::var_os("HOME") {
        Some(h) => {
            let h = h.to_string_lossy().into_owned();
            match s.strip_prefix(&h) {
                Some(rest) => format!("~{rest}"),
                None => s,
            }
        }
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(pending: usize) -> Source {
        Source {
            slug: "basecode".into(),
            path: "sources/basecode".into(),
            files: 15,
            pending,
            bytes: 149_913,
            title: None,
            author: None,
            summary: None,
            keywords: vec![],
        }
    }

    #[test]
    fn only_a_book_with_pending_files_is_marked() {
        assert_eq!(book_state(&book(0), false), ("15 files".into(), DIM));
        assert_eq!(book_state(&book(0), true), ("15 files".into(), DIM));
        assert_eq!(book_state(&book(2), true), ("indexing".into(), ACCENT));
        assert_eq!(book_state(&book(2), false), ("2 waiting".into(), Color::Yellow));
    }

    #[test]
    fn the_detail_pane_counts_what_is_left() {
        assert_eq!(index_state(&book(0), true).content, "up to date");
        assert_eq!(index_state(&book(1), true).content, "indexing, 1 file to go");
        assert_eq!(index_state(&book(7), false).content, "waiting, 7 files to go");
    }
}
