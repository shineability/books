//! The interactive screen: a tree of the knowledge base on the left, detail on
//! the right, and whatever needs attention along the bottom.
//!
//! Read-only. Nothing here starts, stops or changes anything — every key either
//! moves the selection or re-reads the disk.

use crate::discover::{self, health_label, human_bytes};
use crate::model::{Bm25Health, Corpus, DaemonState, Library, Source};
use crate::{daemon, env, job, sync};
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
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
/// failed startup without holding a whole corpus's history in memory.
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
pub fn headless(action: char, corpus: &str, timeout: Duration) -> Result<String> {
    let mut app = App::new()?;
    if !app.select_corpus_named(corpus) {
        anyhow::bail!("no such corpus: {corpus}");
    }
    app.on_key(KeyEvent::new(KeyCode::Char(action), KeyModifiers::NONE))?;

    let deadline = Instant::now() + timeout;
    while !app.pending.is_empty() && Instant::now() < deadline {
        app.poll_pending()?;
        std::thread::sleep(TICK);
    }
    if !app.pending.is_empty() {
        anyhow::bail!("{corpus}: did not settle within {}s", timeout.as_secs());
    }
    Ok(app.status)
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
    let busy = |a: &App| !a.pending.is_empty() || a.job.as_ref().is_some_and(|j| !j.finished());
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

/// One line of the tree. Corpora hold their member sources; anything on disk
/// that no corpus claims is gathered under a trailing header.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Corpus(usize),
    /// `corpora[corpus].sources[slot]` — a slug, which may resolve to no source.
    Member { corpus: usize, slot: usize },
    UnusedHeader,
    /// `sources[i]`, claimed by no corpus.
    Unused(usize),
}

impl Row {
    fn selectable(&self) -> bool {
        !matches!(self, Row::UnusedHeader)
    }
}

struct App {
    library: Library,
    env: env::Env,
    rows: Vec<Row>,
    selected: usize,
    last_scan: Instant,
    status: String,
    pending: HashMap<String, Pending>,
    /// One at a time, deliberately: indexing is the memory-hungry phase and two
    /// daemons already sit at roughly 3GB.
    job: Option<job::Job>,
    focus: Focus,
    /// The selected corpus's log, with the name it was read for. Four of the
    /// messages this screen can show end in "see its daemon.log"; this is that
    /// log, so the sentence stops being a dead end.
    log: (String, Vec<String>),
    /// Lines scrolled back from the tail. Zero means pinned to the newest line,
    /// which is where a startup or a first build is watched from.
    log_scroll: usize,
    /// Corpora whose members are hidden, by name. A corpus with three sources
    /// costs four rows expanded, and a 24-row terminal showing an attention pane
    /// has sixteen to spend.
    collapsed: HashSet<String>,
    /// Daemons this process spawned. Held only so they can be reaped: an exited
    /// child that is never waited on stays a zombie, and a zombie still answers
    /// `kill(pid, 0)`, which would stall every transition below.
    children: HashMap<String, Child>,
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
            pending: HashMap::new(),
            job: None,
            focus: Focus::Tree,
            log: (String::new(), Vec::new()),
            log_scroll: 0,
            collapsed: HashSet::new(),
            children: HashMap::new(),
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
            KeyCode::Tab if self.selected_corpus().is_some() => {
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
                self.log_scroll = (self.log_scroll + 1).min(self.log.1.len().saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Home | KeyCode::Char('g') => {
                self.selected = 0;
                self.snap_to_selectable(1);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.selected = self.rows.len().saturating_sub(1);
                self.snap_to_selectable(-1);
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle_collapsed(),
            KeyCode::Left | KeyCode::Char('h') => self.set_collapsed(true),
            KeyCode::Right | KeyCode::Char('l') => self.set_collapsed(false),
            KeyCode::Char('r') => {
                self.refresh()?;
                self.status = "refreshed".into();
            }
            KeyCode::Char('s') => self.start_selected()?,
            KeyCode::Char('x') => self.stop_selected()?,
            KeyCode::Char('R') => self.restart_selected()?,
            KeyCode::Char('y') => self.sync_selected(),
            KeyCode::Char('i') => self.start_reindex(job::Kind::Smart),
            KeyCode::Char('F') => self.start_reindex(job::Kind::Full),
            _ => {}
        }
        self.sync_log();
        Ok(false)
    }

    /// Re-read the disk, keeping the cursor on the same thing rather than the
    /// same line number: a corpus appearing above it must not shift it.
    /// Re-read the selected corpus's log. Cheap enough to run on every keypress
    /// and every 3-second tick: it is a 64KB read of a file already in the page
    /// cache, which is what makes a live tail possible without a watcher thread.
    fn sync_log(&mut self) {
        let Some(i) = self.selected_corpus() else {
            self.log = (String::new(), Vec::new());
            self.log_scroll = 0;
            self.focus = Focus::Tree;
            return;
        };
        let c = &self.library.corpora[i];
        let (name, dir) = (c.name.clone(), c.dir.clone());
        // Scrolled-back position belongs to the corpus it was scrolled in.
        if self.log.0 != name {
            self.log_scroll = 0;
        }
        self.log = (name, daemon::log_tail(&dir, LOG_LINES));
        self.log_scroll = self.log_scroll.min(self.log.1.len().saturating_sub(1));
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
        let mut rows = Vec::new();
        for (ci, corpus) in self.library.corpora.iter().enumerate() {
            rows.push(Row::Corpus(ci));
            if self.collapsed.contains(&corpus.name) {
                continue;
            }
            for slot in 0..corpus.sources.len() {
                rows.push(Row::Member { corpus: ci, slot });
            }
        }
        // `Library::orphan_sources` is the one definition of "converted but
        // unused"; `--list` already reports from it, and two copies would drift.
        let orphans: Vec<usize> = self
            .library
            .orphan_sources()
            .iter()
            .filter_map(|o| self.library.sources.iter().position(|s| s.slug == o.slug))
            .collect();
        if !orphans.is_empty() {
            rows.push(Row::UnusedHeader);
            rows.extend(orphans.into_iter().map(Row::Unused));
        }

        self.rows = rows;
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
        self.snap_to_selectable(1);
    }

    /// A stable identity for a row, so a refresh can find it again.
    fn row_key(&self, row: &Row) -> String {
        match row {
            Row::Corpus(i) => format!("corpus:{}", self.library.corpora[*i].name),
            Row::Member { corpus, slot } => {
                let c = &self.library.corpora[*corpus];
                format!("member:{}:{}", c.name, c.sources[*slot])
            }
            Row::UnusedHeader => "unused-header".into(),
            Row::Unused(i) => format!("unused:{}", self.library.sources[*i].slug),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let n = self.rows.len() as isize;
        let mut i = self.selected as isize;
        for _ in 0..n {
            i = (i + delta).rem_euclid(n);
            if self.rows[i as usize].selectable() {
                break;
            }
        }
        self.selected = i as usize;
    }

    /// Nudge off an unselectable row in the given direction, without wrapping.
    fn snap_to_selectable(&mut self, delta: isize) {
        while self
            .rows
            .get(self.selected)
            .is_some_and(|r| !r.selectable())
        {
            let next = self.selected as isize + delta;
            if next < 0 || next >= self.rows.len() as isize {
                break;
            }
            self.selected = next as usize;
        }
    }

    /// Fold or unfold the corpus under the cursor. Selecting a member folds its
    /// parent and moves the cursor there, so the fold key never orphans it.
    fn set_collapsed(&mut self, collapse: bool) {
        let Some(i) = self.selected_corpus() else {
            return;
        };
        let name = self.library.corpora[i].name.clone();
        let changed = if collapse {
            self.collapsed.insert(name)
        } else {
            self.collapsed.remove(&name)
        };
        if !changed {
            return;
        }
        if collapse && let Some(row) = self.rows.iter().position(|r| r == &Row::Corpus(i)) {
            self.selected = row;
        }
        let anchor = self.rows.get(self.selected).map(|r| self.row_key(r));
        self.rebuild_rows();
        if let Some(anchor) = anchor
            && let Some(i) = self.rows.iter().position(|r| self.row_key(r) == anchor)
        {
            self.selected = i;
        }
    }

    fn toggle_collapsed(&mut self) {
        let Some(i) = self.selected_corpus() else {
            return;
        };
        let collapsed = self.collapsed.contains(&self.library.corpora[i].name);
        self.set_collapsed(!collapsed);
    }

    fn selection(&self) -> Option<&Row> {
        self.rows.get(self.selected)
    }

    fn select_corpus_named(&mut self, name: &str) -> bool {
        let target = self
            .library
            .corpora
            .iter()
            .position(|c| c.name == name)
            .and_then(|ci| self.rows.iter().position(|r| r == &Row::Corpus(ci)));
        match target {
            Some(i) => {
                self.selected = i;
                true
            }
            None => false,
        }
    }
}

// ----------------------------------------------------------- daemon control

impl App {
    fn selected_corpus(&self) -> Option<usize> {
        match self.selection()? {
            Row::Corpus(i) => Some(*i),
            Row::Member { corpus, .. } => Some(*corpus),
            _ => None,
        }
    }

    fn corpus_port(&self, name: &str) -> Option<u16> {
        self.library
            .corpora
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.port)
    }

    fn corpus_dir(&self, name: &str) -> Option<PathBuf> {
        self.library
            .corpora
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.dir.clone())
    }

    fn start_selected(&mut self) -> Result<()> {
        let Some(i) = self.selected_corpus() else {
            self.status = "select a corpus first".into();
            return Ok(());
        };
        let c = self.library.corpora[i].clone();

        if self.pending.contains_key(&c.name) {
            self.status = format!("{} is busy", c.name);
            return Ok(());
        }
        if let DaemonState::Running { pid } = c.daemon {
            self.status = format!("{} is already running (pid {pid})", c.name);
            return Ok(());
        }

        let fresh = c.chunks.unwrap_or(0) == 0;
        // Indexing is the memory-hungry phase — two daemons is already ~3GB, and
        // a background wait has been killed for memory pressure here before.
        if fresh
            && self
                .pending
                .values()
                .any(|p| matches!(p, Pending::FirstBuild { .. }))
        {
            self.status = "another corpus is mid first build — wait for it".into();
            return Ok(());
        }

        let log_offset = daemon::log_len(&c.dir);
        match daemon::spawn(&c.dir, &self.env) {
            Ok(child) => {
                let pid = child.id();
                self.children.insert(c.name.clone(), child);
                if fresh {
                    self.pending.insert(
                        c.name.clone(),
                        Pending::FirstBuild {
                            pid,
                            log_offset,
                            since: Instant::now(),
                        },
                    );
                    self.status = format!("{}: first build — indexing, then restarting", c.name);
                } else {
                    self.pending.insert(
                        c.name.clone(),
                        Pending::Starting {
                            pid,
                            since: Instant::now(),
                        },
                    );
                    self.status = format!("{} starting (pid {pid}) on :{}", c.name, c.port);
                }
            }
            Err(e) => self.status = format!("{}: {e}", c.name),
        }
        self.refresh()
    }

    fn stop_selected(&mut self) -> Result<()> {
        let Some(i) = self.selected_corpus() else {
            self.status = "select a corpus first".into();
            return Ok(());
        };
        let c = &self.library.corpora[i];
        let (name, dir, state) = (c.name.clone(), c.dir.clone(), c.daemon.clone());

        if self.pending.contains_key(&name) {
            self.status = format!("{name} is busy");
            return Ok(());
        }
        match state {
            DaemonState::Running { pid } => {
                daemon::term(pid);
                self.pending.insert(
                    name.clone(),
                    Pending::Stopping {
                        pid,
                        since: Instant::now(),
                    },
                );
                self.status = format!("{name}: stopping…");
            }
            DaemonState::Stale { pid } => {
                daemon::clear_pidfile(&dir);
                self.status = format!("{name}: cleared stale pidfile ({pid})");
            }
            DaemonState::Stopped => self.status = format!("{name} is not running"),
        }
        self.refresh()
    }

    /// Mirror the corpus's sources into its `documents/`.
    ///
    /// Runs inline: this is a file copy of a few hundred kilobytes, not the
    /// minutes-long model load that everything else here has to work around.
    fn sync_selected(&mut self) {
        let Some(i) = self.selected_corpus() else {
            self.status = "select a corpus first".into();
            return;
        };
        let c = self.library.corpora[i].clone();
        match sync::corpus(&self.library.root, &c) {
            Ok(r) if !r.changed() => {
                self.status = format!("{}: already in sync ({} files)", c.name, r.unchanged)
            }
            Ok(r) => {
                let tail = if c.daemon.is_running() {
                    " — the watcher will reindex"
                } else {
                    ""
                };
                self.status = format!(
                    "{}: {} copied, {} removed{tail}",
                    c.name, r.copied, r.deleted
                );
            }
            Err(e) => self.status = format!("{}: sync failed — {e}", c.name),
        }
        let _ = self.refresh();
    }

    fn restart_selected(&mut self) -> Result<()> {
        let Some(i) = self.selected_corpus() else {
            self.status = "select a corpus first".into();
            return Ok(());
        };
        let c = &self.library.corpora[i];
        let (name, state) = (c.name.clone(), c.daemon.clone());

        if self.pending.contains_key(&name) {
            self.status = format!("{name} is busy");
            return Ok(());
        }
        let DaemonState::Running { pid } = state else {
            // Nothing to restart; starting is what was meant.
            return self.start_selected();
        };
        daemon::term(pid);
        self.pending.insert(
            name.clone(),
            Pending::Restarting {
                pid,
                since: Instant::now(),
            },
        );
        self.status = format!("{name}: restarting…");
        self.refresh()
    }

    /// Advance every daemon mid-transition. Runs on the same 200ms poll that
    /// waits for a keypress, which is why a 900-second first build costs nothing.
    /// Ask the daemon to reindex, and watch it from a thread.
    fn start_reindex(&mut self, kind: job::Kind) {
        let Some(i) = self.selected_corpus() else {
            self.status = "select a corpus first".into();
            return;
        };
        let c = &self.library.corpora[i];
        if self.job.is_some() {
            self.status = "a job is already running".into();
            return;
        }
        if self.pending.contains_key(&c.name) {
            self.status = format!("{} is busy", c.name);
            return;
        }
        if !c.daemon.is_running() {
            self.status = format!("{} is not running — press s first", c.name);
            return;
        }
        self.job = Some(job::Job::reindex(&c.name, c.port, kind));
        self.status = format!("{}: {} started", c.name, kind.label());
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
            let (corpus, kind) = (job.corpus.clone(), job.kind);
            self.status = match job.outcome.as_ref() {
                Some(Ok(s)) => format!("{corpus}: {} finished — {s}", kind.label()),
                Some(Err(e)) => format!("{corpus}: {} failed — {e}", kind.label()),
                None => String::new(),
            };
            self.refresh()?;
        }
        Ok(())
    }

    fn poll_pending(&mut self) -> Result<()> {
        self.reap();
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut changed = false;

        for (name, state) in std::mem::take(&mut self.pending) {
            let Some(dir) = self.corpus_dir(&name) else {
                continue; // the corpus went away underneath us; drop the transition
            };
            match state {
                Pending::FirstBuild {
                    pid,
                    log_offset,
                    since,
                } => {
                    if daemon::indexed_since(&dir, log_offset) {
                        daemon::term(pid);
                        self.status = format!("{name}: indexed — restarting to build BM25 once");
                        self.pending.insert(
                            name,
                            Pending::Restarting {
                                pid,
                                since: Instant::now(),
                            },
                        );
                    } else if since.elapsed() > FIRST_BUILD_TIMEOUT {
                        self.status =
                            format!("{name}: initial indexing stalled — see its daemon.log");
                        changed = true;
                    } else {
                        self.pending.insert(
                            name,
                            Pending::FirstBuild {
                                pid,
                                log_offset,
                                since,
                            },
                        );
                    }
                }
                Pending::Restarting { pid, since } => {
                    if daemon::alive(pid) {
                        self.escalate(&name, pid, since, state, &mut changed);
                    } else {
                        daemon::clear_stale_lock(&dir, pid);
                        match daemon::spawn(&dir, &self.env) {
                            Ok(child) => {
                                let new_pid = child.id();
                                self.children.insert(name.clone(), child);
                                self.pending.insert(
                                    name.clone(),
                                    Pending::Starting {
                                        pid: new_pid,
                                        since: Instant::now(),
                                    },
                                );
                                self.status = format!("{name}: restarted, starting up");
                            }
                            Err(e) => self.status = format!("{name}: restart failed — {e}"),
                        }
                        changed = true;
                    }
                }
                Pending::Stopping { pid, since } => {
                    if daemon::alive(pid) {
                        self.escalate(&name, pid, since, state, &mut changed);
                    } else {
                        daemon::clear_stale_lock(&dir, pid);
                        daemon::clear_pidfile(&dir);
                        self.status = format!("{name}: stopped");
                        changed = true;
                    }
                }
                Pending::Starting { pid, since } => {
                    let port = self.corpus_port(&name);
                    // Both, not either: the port proves it can serve, the lock
                    // proves the process serving is the one we just started.
                    if daemon::serving_pid(&dir) == Some(pid)
                        && port.is_some_and(daemon::listening)
                    {
                        self.status = format!("{name}: up on :{}", port.unwrap_or(0));
                        changed = true;
                    } else if !daemon::alive(pid) {
                        self.status = format!("{name}: exited during startup — see its daemon.log");
                        changed = true;
                    } else if since.elapsed() > STARTUP_TIMEOUT {
                        self.status = format!("{name}: still not serving — see its daemon.log");
                        changed = true;
                    } else {
                        self.pending.insert(name, Pending::Starting { pid, since });
                    }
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
    fn escalate(&mut self, name: &str, pid: u32, since: Instant, state: Pending, changed: &mut bool) {
        if since.elapsed() > KILL_GRACE {
            self.status = format!("{name}: pid {pid} survived SIGKILL — see its daemon.log");
            *changed = true;
            return;
        }
        if since.elapsed() > TERM_GRACE {
            daemon::kill(pid);
        }
        self.pending.insert(name.to_string(), state);
    }

    /// Collect exited children. Until reaped a child is a zombie, and a zombie
    /// still answers `kill(pid, 0)` — every transition above would stall on it.
    fn reap(&mut self) {
        self.children
            .retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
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

        // The log only appears for a corpus, which is the only thing that has
        // one. With no second pane there is no focus to show, so the tree keeps
        // its quiet border rather than being accented against nothing.
        let show_log = self.selected_corpus().is_some();
        self.draw_tree(f, left, show_log && self.focus == Focus::Tree);
        if show_log {
            let log_h = (right.height * 35 / 100).clamp(3, 12);
            let [detail, log] =
                Layout::vertical([Constraint::Min(8), Constraint::Length(log_h)]).areas(right);
            self.draw_detail(f, detail);
            self.draw_log(f, log);
        } else {
            self.draw_detail(f, right);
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
        // Members are nested under their corpus by two spaces in the name cell,
        // which is the only indent left now that the columns are structural.
        let nested = |slug: &str| format!("   {slug}");
        let files = |n: usize| {
            Cell::from(
                Line::styled(format!("{n} f"), Style::new().fg(DIM)).right_aligned(),
            )
        };
        let missing = Cell::from(Line::styled("missing", Style::new().fg(Color::Red)));

        match row {
            Row::Corpus(i) => {
                let c = &self.library.corpora[*i];
                let (glyph, colour) = daemon_glyph(&c.daemon);
                // A corpus with no sources has nothing to fold, so it gets no
                // marker rather than one that does nothing.
                let marker = match (c.sources.is_empty(), self.collapsed.contains(&c.name)) {
                    (true, _) => " ",
                    (false, true) => "\u{25b8}",
                    (false, false) => "\u{25be}",
                };
                TableRow::new([
                    Cell::from(Span::styled(marker, Style::new().fg(DIM))),
                    Cell::from(Span::styled(glyph, Style::new().fg(colour))),
                    Cell::from(Span::styled(
                        format!(" {}", c.name),
                        Style::new().add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(
                        Line::styled(format!(":{}", c.port), Style::new().fg(DIM))
                            .right_aligned(),
                    ),
                ])
            }
            Row::Member { corpus, slot } => {
                let slug = &self.library.corpora[*corpus].sources[*slot];
                TableRow::new([
                    Cell::from(""),
                    Cell::from(""),
                    Cell::from(nested(slug)),
                    match self.source(slug) {
                        Some(s) => files(s.files),
                        None => missing,
                    },
                ])
            }
            Row::UnusedHeader => TableRow::new([
                Cell::from(""),
                Cell::from(""),
                Cell::from(Span::styled(
                    " in no corpus",
                    Style::new().fg(DIM).add_modifier(Modifier::ITALIC),
                )),
                Cell::from(""),
            ]),
            Row::Unused(i) => {
                let s = &self.library.sources[*i];
                TableRow::new([
                    Cell::from(""),
                    Cell::from(""),
                    Cell::from(nested(&s.slug)),
                    files(s.files),
                ])
            }
        }
    }

    fn draw_log(&self, f: &mut ratatui::Frame, area: Rect) {
        let visible = area.height.saturating_sub(1) as usize;
        let end = self.log.1.len().saturating_sub(self.log_scroll);
        let start = end.saturating_sub(visible);

        let lines: Vec<Line> = if self.log.1.is_empty() {
            vec![Line::styled("no log yet", Style::new().fg(DIM))]
        } else {
            self.log.1[start..end]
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
            Some(Row::Corpus(i)) => self.corpus_detail(&self.library.corpora[*i]),
            Some(Row::Member { corpus, slot }) => {
                let c = &self.library.corpora[*corpus];
                self.source_detail(&c.sources[*slot])
            }
            Some(Row::Unused(i)) => self.source_detail(&self.library.sources[*i].slug),
            _ => vec![Line::styled(
                "nothing here yet — no corpora under this root",
                Style::new().fg(DIM),
            )],
        };
        // No border here. The tree's right edge already separates the two, and a
        // second one beside it draws a doubled rule that ratatui cannot join into
        // a T-junction. Padding does the same work and costs no rows.
        let (label, name) = match self.selection() {
            Some(Row::Corpus(i)) => ("CORPUS", self.library.corpora[*i].name.clone()),
            Some(Row::Member { corpus, slot }) => (
                "SOURCE",
                self.library.corpora[*corpus].sources[*slot].clone(),
            ),
            Some(Row::Unused(i)) => ("SOURCE", self.library.sources[*i].slug.clone()),
            _ => ("DETAIL", String::new()),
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

    fn corpus_detail(&self, c: &Corpus) -> Vec<Line<'static>> {
        let (glyph, colour) = daemon_glyph(&c.daemon);
        let daemon = match c.daemon {
            DaemonState::Running { pid } => format!("{glyph} running (pid {pid})"),
            DaemonState::Stale { pid } => format!("{glyph} stale pidfile ({pid})"),
            DaemonState::Stopped => format!("{glyph} stopped"),
        };

        let mut out = vec![field("daemon", Span::styled(daemon, Style::new().fg(colour)))];
        if let Some(p) = self.pending.get(&c.name) {
            out.push(Line::from(vec![
                Span::raw("            "),
                Span::styled(pending_label(p), Style::new().fg(ACCENT)),
            ]));
        }
        out.extend([
            field("port", Span::raw(c.port.to_string())),
            field(
                "chunks",
                match c.chunks {
                    Some(n) => Span::raw(n.to_string()),
                    None => Span::styled("never indexed", Style::new().fg(Color::Yellow)),
                },
            ),
        ]);

        // The reason this tool exists: BM25 is reported nowhere else, and when it
        // is wrong only keyword ranking breaks, so nothing else looks amiss.
        let health = c.bm25_health();
        let bm25 = match (c.bm25, health) {
            (Some(n), _) if !c.bm25_current => Span::styled(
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
        out.push(field("index", Span::raw(human_bytes(c.index_bytes))));
        out.push(field(
            "dir",
            Span::styled(tilde(&c.dir), Style::new().fg(DIM)),
        ));

        out.push(Line::raw(""));
        out.push(Line::styled(
            "sources",
            Style::new().add_modifier(Modifier::BOLD),
        ));
        if c.sources.is_empty() {
            out.push(Line::styled(
                "  (none listed in sources.txt)",
                Style::new().fg(DIM),
            ));
        }
        for slug in &c.sources {
            out.push(match self.source(slug) {
                Some(s) => Line::from(vec![
                    Span::raw(format!("  {}", pad(slug, 20))),
                    Span::styled(
                        format!("{:>4} files  {:>6}", s.files, human_bytes(s.bytes)),
                        Style::new().fg(DIM),
                    ),
                ]),
                None => Line::from(vec![
                    Span::raw(format!("  {}", pad(slug, 20))),
                    Span::styled("missing from sources/", Style::new().fg(Color::Red)),
                ]),
            });
        }
        out
    }

    fn source_detail(&self, slug: &str) -> Vec<Line<'static>> {
        let Some(s) = self.source(slug) else {
            return vec![
                Line::styled(
                    format!("not present under {}", tilde(&self.library.root.join("sources"))),
                    Style::new().fg(Color::Red),
                ),
                Line::raw(""),
                Line::styled(
                    "a corpus lists this slug but nothing was ever converted for it",
                    Style::new().fg(DIM),
                ),
            ];
        };

        let used: Vec<&str> = self
            .library
            .corpora
            .iter()
            .filter(|c| c.sources.contains(&s.slug))
            .map(|c| c.name.as_str())
            .collect();

        vec![
            field("files", Span::raw(s.files.to_string())),
            field("size", Span::raw(human_bytes(s.bytes))),
            field(
                "path",
                Span::styled(tilde(&s.path), Style::new().fg(DIM)),
            ),
            field(
                "used by",
                if used.is_empty() {
                    Span::styled("no corpus", Style::new().fg(Color::Yellow))
                } else {
                    Span::raw(used.join(", "))
                },
            ),
        ]
    }

    fn source(&self, slug: &str) -> Option<&Source> {
        self.library.sources.iter().find(|s| s.slug == slug)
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
        for c in &self.library.corpora {
            let h = c.bm25_health();
            if !matches!(h, Bm25Health::Ok | Bm25Health::Unknown) {
                out.push(Line::styled(
                    format!(
                        "{} — bm25 {} against {} chunks; restart the daemon to rebuild it once",
                        c.name,
                        health_label(h),
                        c.chunks.unwrap_or(0)
                    ),
                    Style::new().fg(Color::Red),
                ));
            }
            if let DaemonState::Stale { pid } = c.daemon
                && !self.pending.contains_key(&c.name)
            {
                out.push(Line::styled(
                    format!("{} — pidfile names pid {pid}, which is not running", c.name),
                    Style::new().fg(Color::Yellow),
                ));
            }
        }
        for (c, slug) in self.library.dangling_refs() {
            out.push(Line::styled(
                format!("{} — lists source '{slug}', which does not exist", c.name),
                Style::new().fg(Color::Red),
            ));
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
        let title = format!(" {}: {} ", j.kind.label(), j.corpus);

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
        let mut items = vec![action("↑↓", "move", true)];

        // Grey out what the selection cannot do, rather than hiding it: a key
        // that appears and disappears is harder to learn than one that dims.
        if let Some(i) = self.selected_corpus() {
            let c = &self.library.corpora[i];
            let busy = self.pending.contains_key(&c.name);
            let up = matches!(c.daemon, DaemonState::Running { .. });
            let down = matches!(c.daemon, DaemonState::Stopped);
            let idle = self.job.is_none();
            items.extend([
                action("s", "start", !busy && !up),
                action("x", "stop", !busy && !down),
                action("R", "restart", !busy),
                action("y", "sync", true),
                action("i", "reindex", idle && !busy && up),
                action("F", "rebuild", idle && !busy && up),
            ]);
        }

        items.push(action(
            "\u{21b5}",
            "fold",
            self.selected_corpus()
                .is_some_and(|i| !self.library.corpora[i].sources.is_empty()),
        ));
        items.push(action("tab", "log", self.selected_corpus().is_some()));
        items.extend([action("r", "refresh", true), action("q", "quit", true)]);
        items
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
