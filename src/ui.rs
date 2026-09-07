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
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, HighlightSpacing, Padding, Paragraph, Row as TableRow, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Table, TableState,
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

/// How long a first build may take before it is called a failure. Indexing 678
/// chunks took minutes; a bigger corpus is allowed a lot longer.
const FIRST_BUILD_TIMEOUT: Duration = Duration::from_secs(900);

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
    let busy = |a: &App| a.pending.is_some() || a.job.as_ref().is_some_and(|j| !j.finished());
    while busy(&app) && Instant::now() < deadline {
        app.poll_job()?;
        app.poll_pending()?;
        std::thread::sleep(TICK);
    }
    app.refresh()?;

    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
    term.draw(|f| app.draw(f))?;
    Ok(term.backend().to_string())
}

/// One line of the tree: the index, then the books it holds.
///
/// There used to be a fourth variant for sources belonging to no corpus. That
/// state no longer exists — the daemon reads `sources/` directly, so every book
/// on disk is in the index by definition.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Index,
    /// `sources[i]`.
    Book(usize),
}

struct App {
    library: Library,
    env: env::Env,
    rows: Vec<Row>,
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
    /// The daemon log. Four of the messages this screen can show end in "see
    /// daemon.log"; this is that log, so the sentence stops being a dead end.
    log: Vec<String>,
    /// Lines scrolled back from the tail. Zero means pinned to the newest line,
    /// which is where a startup or a first build is watched from.
    log_scroll: usize,
    /// Whether the book rows under the index are hidden. A 24-row terminal
    /// showing an attention pane has sixteen lines to spend.
    collapsed: bool,
    /// Why the journal-mode guard could not do its job at the last spawn, if it
    /// could not. Sticky rather than recomputed: it is a fact about a start that
    /// already happened, and the consequence — a reindex dying with what looks
    /// like disk failure — arrives long afterwards.
    journal: Option<String>,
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
            rows: Vec::new(),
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
            log: Vec::new(),
            log_scroll: 0,
            collapsed: false,
            journal: None,
            child: None,
        };
        app.rebuild_rows();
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

            if self.last_scan.elapsed() >= REFRESH_EVERY {
                self.refresh()?;
            }
        }
    }

    /// Returns true when the app should quit.
    fn on_key(&mut self, key: KeyEvent) -> Result<bool> {
        // A finished job stays on screen until acknowledged, so a run that ended
        // while you were looking elsewhere is not lost. Any key dismisses it.
        if self.job.as_ref().is_some_and(job::Job::finished) {
            self.job = None;
        }
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(true),
            KeyCode::Char('q') => return Ok(true),
            // From the log, Esc means "back to the tree" rather than "quit":
            // leaving the app is not what a reader of a stack trace wants next.
            KeyCode::Esc if self.focus == Focus::Log => self.focus = Focus::Tree,
            KeyCode::Esc => return Ok(true),
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Tree => Focus::Log,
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
                self.selected = self.rows.len().saturating_sub(1);
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle_collapsed(),
            KeyCode::Left | KeyCode::Char('h') => self.set_collapsed(true),
            KeyCode::Right | KeyCode::Char('l') => self.set_collapsed(false),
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
        let anchor = self.rows.get(self.selected).map(|r| self.row_key(r));
        self.library = discover::scan(&discover::books_root())?;
        self.rebuild_rows();
        if let Some(anchor) = anchor
            && let Some(i) = self.rows.iter().position(|r| self.row_key(r) == anchor)
        {
            self.selected = i;
        }
        self.last_scan = Instant::now();
        self.sync_log();
        Ok(())
    }

    fn rebuild_rows(&mut self) {
        let mut rows = vec![Row::Index];
        if !self.collapsed {
            rows.extend((0..self.library.sources.len()).map(Row::Book));
        }
        self.rows = rows;
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    /// A stable identity for a row, so a refresh can find it again.
    fn row_key(&self, row: &Row) -> String {
        match row {
            Row::Index => "index".into(),
            Row::Book(i) => format!("book:{}", self.library.sources[*i].slug),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let n = self.rows.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
    }

    /// Fold or unfold the book rows. Folding moves the cursor to the index row,
    /// so the fold key never leaves the selection on a row it just hid.
    fn set_collapsed(&mut self, collapse: bool) {
        if self.collapsed == collapse {
            return;
        }
        // No anchor to preserve: the rows are the index row followed by the books
        // in a fixed order, so folding lands on the index row and unfolding starts
        // from it — the only row a folded list has.
        self.collapsed = collapse;
        self.selected = 0;
        self.rebuild_rows();
    }

    /// Remember a journal-mode failure so the attention pane can show it, and
    /// clear the note when a later start goes cleanly.
    fn note_journal(&mut self, journal: daemon::Journal) {
        self.journal = match journal {
            daemon::Journal::Failed(why) => Some(why),
            _ => None,
        };
    }

    fn toggle_collapsed(&mut self) {
        self.set_collapsed(!self.collapsed);
    }

    fn selection(&self) -> Option<&Row> {
        self.rows.get(self.selected)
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
            Ok((child, journal)) => {
                self.note_journal(journal);
                let pid = child.id();
                self.child = Some(child);
                if fresh {
                    self.pending = Some(Pending::FirstBuild {
                        pid,
                        log_offset,
                        since: Instant::now(),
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
            } => {
                if daemon::indexed_since(&root, log_offset) {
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
                    });
                }
            }
            Pending::Restarting { pid, since } => {
                if daemon::alive(pid) {
                    self.escalate(pid, since, state, &mut changed);
                } else {
                    daemon::clear_stale_lock(&root, pid);
                    match daemon::spawn(&root, &self.env) {
                        Ok((child, journal)) => {
                            self.note_journal(journal);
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
                if daemon::serving_pid(&root) == Some(pid) && daemon::listening(port) {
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
            && matches!(child.try_wait(), Ok(Some(_)))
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
        let [main, warn, keys, status] = Layout::vertical([
            Constraint::Min(6),
            Constraint::Length(bottom_h),
            Constraint::Length(keys_h),
            Constraint::Length(status_h),
        ])
        .areas(f.area());

        let [left, right] =
            Layout::horizontal([Constraint::Length(34), Constraint::Min(30)]).areas(main);

        // There is one daemon and therefore always a log to show, whichever row
        // the cursor is on.
        self.draw_tree(f, left, self.focus == Focus::Tree);
        let log_h = (right.height * 35 / 100).clamp(3, 12);
        let [detail, log] =
            Layout::vertical([Constraint::Min(8), Constraint::Length(log_h)]).areas(right);
        self.draw_detail(f, detail);
        self.draw_log(f, log);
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

    fn draw_tree(&self, f: &mut ratatui::Frame, area: Rect, focused: bool) {
        let rows: Vec<TableRow> = self.rows.iter().map(|r| self.tree_row(r)).collect();
        let title = format!(" {} ", tilde(&self.library.root));
        // Constraint layout rather than hand-computed offsets: the name column
        // absorbs the pane's width, and truncation is the table's problem.
        let table = Table::new(
            rows,
            [
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Fill(1),
                Constraint::Length(7),
            ],
        )
        // The marker and the state glyph read as one unit; only the name is set
        // apart from them.
        .column_spacing(0)
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(if focused { ACCENT } else { DIM }))
                    .padding(Padding::horizontal(1))
                    .title(title),
            )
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
        let visible = area.height.saturating_sub(2) as usize;
        if self.rows.len() > visible {
            let mut sb = ScrollbarState::new(self.rows.len()).position(self.selected);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .thumb_style(Style::new().fg(DIM))
                    .track_symbol(None)
                    .begin_symbol(None)
                    .end_symbol(None),
                // The border's own column, between its corners.
                area.inner(Margin {
                    vertical: 1,
                    horizontal: 0,
                }),
                &mut sb,
            );
        }
    }

    /// One table row: state glyph, name, right-aligned meta.
    fn tree_row(&self, row: &Row) -> TableRow<'static> {
        match row {
            Row::Index => {
                let ix = &self.library.index;
                let (glyph, colour) = daemon_glyph(&ix.daemon);
                let marker = match (self.library.sources.is_empty(), self.collapsed) {
                    (true, _) => " ",
                    (false, true) => "\u{25b8}",
                    (false, false) => "\u{25be}",
                };
                TableRow::new([
                    Cell::from(Span::styled(marker, Style::new().fg(DIM))),
                    Cell::from(Span::styled(glyph, Style::new().fg(colour))),
                    Cell::from(Span::styled(
                        " index",
                        Style::new().add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(
                        Line::styled(format!(":{}", ix.port), Style::new().fg(DIM))
                            .right_aligned(),
                    ),
                ])
            }
            Row::Book(i) => {
                let s = &self.library.sources[*i];
                // A book with no category is indexed but unreachable by name,
                // which is the one thing that can still be wrong with one.
                let addressable = self.library.index.addresses(&s.slug);
                let meta = if addressable {
                    Line::styled(format!("{} f", s.files), Style::new().fg(DIM))
                } else {
                    Line::styled("general", Style::new().fg(Color::Red))
                };
                TableRow::new([
                    Cell::from(""),
                    Cell::from(""),
                    Cell::from(format!("   {}", s.slug)),
                    Cell::from(meta.right_aligned()),
                ])
            }
        }
    }

    fn draw_log(&self, f: &mut ratatui::Frame, area: Rect) {
        let visible = area.height.saturating_sub(1) as usize;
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

        // A top rule and nothing else. A full border here would sit against the
        // tree's right edge and draw the doubled rule the detail pane was made
        // borderless to avoid.
        let focused = self.focus == Focus::Log;
        let accent = Style::new().fg(if focused { ACCENT } else { DIM });
        let title = if self.log_scroll > 0 {
            format!(" daemon.log  -{} ", self.log_scroll)
        } else {
            " daemon.log ".to_string()
        };
        f.render_widget(
            Paragraph::new(Text::from(lines)).block(
                Block::new()
                    .borders(Borders::TOP)
                    .border_style(accent)
                    // With no border to colour, the title carries the focus.
                    .title(Span::styled(title, accent))
                    .padding(Padding::new(2, 1, 0, 0)),
            ),
            area,
        );
    }

    fn draw_detail(&self, f: &mut ratatui::Frame, area: Rect) {
        let lines = match self.selection() {
            Some(Row::Book(i)) => self.source_detail(&self.library.sources[*i]),
            _ => self.index_detail(),
        };
        // No border here. The tree's right edge already separates the two, and a
        // second one beside it draws a doubled rule that ratatui cannot join into
        // a T-junction. Padding does the same work and costs no rows.
        let (label, name) = match self.selection() {
            Some(Row::Book(i)) => ("BOOK", self.library.sources[*i].slug.clone()),
            _ => ("INDEX", tilde(&self.library.root)),
        };

        let mut body = vec![
            Line::from(vec![
                Span::styled(format!("{label}  "), Style::new().fg(DIM)),
                Span::styled(name, Style::new().add_modifier(Modifier::BOLD)),
            ]),
            Line::raw(""),
        ];
        body.extend(lines);

        f.render_widget(
            // Top padding of 1 lines the first field up with the bordered tree's
            // first row.
            Paragraph::new(Text::from(body)).block(Block::new().padding(Padding::new(2, 1, 1, 0))),
            area,
        );
    }

    fn index_detail(&self) -> Vec<Line<'static>> {
        let ix = &self.library.index;
        let (glyph, colour) = daemon_glyph(&ix.daemon);
        let daemon = match ix.daemon {
            DaemonState::Running { pid } => format!("{glyph} running (pid {pid})"),
            DaemonState::Stale { pid } => format!("{glyph} stale pidfile ({pid})"),
            DaemonState::Stopped => format!("{glyph} stopped"),
        };

        let mut out = vec![field("daemon", Span::styled(daemon, Style::new().fg(colour)))];
        if let Some(p) = self.pending.as_ref() {
            out.push(Line::from(vec![
                Span::raw("            "),
                Span::styled(pending_label(p), Style::new().fg(ACCENT)),
            ]));
        }
        out.extend([
            field("port", Span::raw(ix.port.to_string())),
            field(
                "chunks",
                match ix.chunks {
                    Some(n) => Span::raw(n.to_string()),
                    None => Span::styled("never indexed", Style::new().fg(Color::Yellow)),
                },
            ),
        ]);

        // The reason this tool exists: BM25 is reported nowhere else, and when it
        // is wrong only keyword ranking breaks, so nothing else looks amiss.
        let health = ix.bm25_health();
        let bm25 = match (ix.bm25, health) {
            (Some(n), _) if !ix.bm25_current => Span::styled(
                format!("{n}   from a previous run — no query served yet"),
                Style::new().fg(DIM),
            ),
            (Some(n), Bm25Health::Ok) => Span::styled(
                format!("{n}   one entry per chunk"),
                Style::new().fg(Color::Green),
            ),
            (Some(n), Bm25Health::Duplicated(k)) => Span::styled(
                format!("{n}   populated {k}x — restart the daemon"),
                Style::new().fg(Color::Red),
            ),
            (Some(n), _) => Span::styled(
                format!("{n}   {}", health_label(health)),
                Style::new().fg(Color::Yellow),
            ),
            (None, _) => Span::styled("not reported yet", Style::new().fg(DIM)),
        };
        out.push(field("bm25", bm25));
        out.push(field("index", Span::raw(human_bytes(ix.index_bytes))));

        out.push(Line::raw(""));
        out.push(Line::styled(
            "books",
            Style::new().add_modifier(Modifier::BOLD),
        ));
        if self.library.sources.is_empty() {
            out.push(Line::styled(
                "  (none converted yet — books add <book.pdf>)",
                Style::new().fg(DIM),
            ));
        }
        for s in &self.library.sources {
            let meta = if ix.addresses(&s.slug) {
                Span::styled(
                    format!("{:>4} files  {:>6}", s.files, human_bytes(s.bytes)),
                    Style::new().fg(DIM),
                )
            } else {
                Span::styled("no category — searchable only unscoped", Style::new().fg(Color::Red))
            };
            out.push(Line::from(vec![
                Span::raw(format!("  {}", pad(&s.slug, 26))),
                meta,
            ]));
        }
        out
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
        if let Some(why) = &self.journal {
            out.push(Line::styled(
                format!("{why} — a reindex may fail with (code: 522) disk I/O error"),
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
        let p = &j.progress;
        let title = format!(" {} ", j.kind.label());

        let (border, lines) = match j.outcome.as_ref() {
            Some(Ok(summary)) => (
                Color::Green,
                vec![
                    Line::styled(format!(" {summary}"), Style::new().fg(Color::Green)),
                    Line::styled(
                        format!(" took {}   any key to dismiss", dur(j.elapsed().as_secs())),
                        Style::new().fg(DIM),
                    ),
                ],
            ),
            Some(Err(e)) => (
                Color::Red,
                vec![
                    Line::styled(format!(" {e}"), Style::new().fg(Color::Red)),
                    Line::styled(" any key to dismiss", Style::new().fg(DIM)),
                ],
            ),
            None => {
                let width = area.width.saturating_sub(4).min(30).max(8) as usize;
                let mut first = vec![
                    Span::styled(format!(" {} ", bar(p.percent, width)), Style::new().fg(ACCENT)),
                    Span::raw(match p.percent {
                        Some(pc) => format!("{pc:>3}%  "),
                        None => "      ".into(),
                    }),
                ];
                if let Some((done, total)) = p.files.filter(|(_, t)| *t > 0) {
                    first.push(Span::raw(format!("{done}/{total} files  ")));
                }
                first.push(Span::styled(
                    dur(j.elapsed().as_secs()),
                    Style::new().fg(DIM),
                ));

                let mut second = vec![Span::styled(
                    format!(" {}", p.phase),
                    Style::new().fg(DIM),
                )];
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
                (ACCENT, vec![Line::from(first), Line::from(second)])
            }
        };

        f.render_widget(
            Paragraph::new(Text::from(lines)).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .title(title)
                    .border_style(Style::new().fg(border)),
            ),
            area,
        );
    }

    /// The footer as whole key-plus-label units, so wrapping can never split
    /// one across rows.
    fn footer_items(&self) -> Vec<(Span<'static>, Span<'static>)> {
        // Grey out what the daemon's state does not allow, rather than hiding
        // it: a key that appears and disappears is harder to learn than one that
        // dims.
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
            action("\u{21b5}", "fold", !self.library.sources.is_empty()),
            action("tab", "log", true),
            action("r", "refresh", true),
            action("q", "quit", true),
        ]
    }
}

// ------------------------------------------------------------------ helpers

fn field(label: &str, value: Span<'static>) -> Line<'static> {
    Line::from(vec![
        Span::styled(pad(label, 10), Style::new().fg(DIM)),
        value,
    ])
}

/// A progress bar. An unknown percentage renders as an empty trough rather than
/// a guess — the server reports none until it has counted the files.
fn bar(percent: Option<u8>, width: usize) -> String {
    let filled = percent.map_or(0, |p| (p as usize * width).div_ceil(100).min(width));
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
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
