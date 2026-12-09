//! The console: the machine's serial line, as a tty the agent and the operator both read.
//!
//! QEMU is started with `-serial unix:<runtime>/console.sock,server=on,wait=off` (§3.2), so the
//! machine's tty is a socket. This module holds three things:
//!
//! - [`ConsoleHub`]: a bounded scrollback per machine, a **rendered window** per machine, and a
//!   **cursor per reader**. The agent's cursor and the operator's viewer advance independently, and a
//!   reader that falls behind is told it was truncated rather than being handed a hole (§5).
//! - [`ConsoleLink`]: the connection to the socket, read non-blockingly. Reads happen when somebody
//!   asks for bytes (the tools, the websocket relay), so a machine nobody is watching costs nothing.
//! - **The lifecycle**: a console session is one boot (`specs/vm-console-specs.md` §5). Every clear
//!   bumps a **generation**, and a reader holding a cursor from an older generation is told
//!   (`reset`) instead of being silently clamped into a stream whose beginning it never saw.
//!
//! The console is a **tty**, not a log file: a guest that never writes to its serial line legitimately
//! produces nothing, and the UI says so instead of looking broken.
//!
//! Two projections of the one stream, on purpose (`specs/vm-console-specs.md` §4.1):
//!
//! - the **ring** is the bytes, cursor-addressed, for a caller that wants the stream (`mode: raw`);
//! - the **grid** is a [`vt100`] parser fed the same bytes, so a full-screen program reads as its
//!   window and a 30 kB `dmesg` reads as a bounded tail (240 kB a day is a flood of tokens).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// How much of a machine's console is kept for a reader that wants the stream: the last 256 KiB.
pub const DEFAULT_SCROLLBACK: usize = 256 * 1024;

/// The window a machine's console is rendered in (`specs/vm-console-specs.md` §7.1). The *guest* is
/// told nothing by a serial line — this is the harness's view of what a terminal would be showing.
pub const DEFAULT_ROWS: u16 = 24;
/// The default window's width.
pub const DEFAULT_COLS: u16 = 80;

/// How many rendered rows are kept above the window (`§4.3`): enough to answer "the last 50 lines"
/// honestly, and ~80 KiB rather than the ring's 256 KiB.
pub const DEFAULT_HISTORY: usize = 1000;

/// How many rendered lines a `history` read returns when the caller does not say.
pub const DEFAULT_LINES: usize = 50;
/// The most a `history` read may ask for.
pub const MAX_LINES: usize = 500;

/// What one reader asked for and got from the **byte stream**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleSlice {
    /// The bytes written since the reader's cursor, lossily decoded as UTF-8 (a tty is text).
    pub data: String,
    /// The position to pass in next time.
    pub cursor: u64,
    /// The generation of the session these bytes belong to (`§5.2`), and whether the reader's stored
    /// position belonged to an **older** one — a new boot, from its beginning.
    pub generation: u64,
    /// The reader's cursor was from a previous session: this answer starts at the new stream's
    /// beginning and the reader is told so rather than being clamped silently.
    pub reset: bool,
    /// Bytes the reader never saw: it fell behind the scrollback (`§7.3`).
    pub dropped: bool,
    /// There is more waiting than this answer carries: ask again with `cursor`.
    pub more: bool,
}

impl ConsoleSlice {
    /// Whether this answer is not the whole story — either kind of cut (`§7.3`).
    pub fn truncated(&self) -> bool {
        self.dropped || self.more
    }
}

/// How a console read is rendered (`specs/vm-console-specs.md` §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// `screen` when the guest is on the alternate screen (a TUI is drawing), `history` otherwise.
    Auto,
    /// The window as it is now, position-independent: like `tmux capture-pane`.
    Screen,
    /// The last N rendered lines.
    History,
    /// The bytes, unchanged: today's behaviour, for scripts and for a caller that wants the stream.
    Raw,
}

impl ReadMode {
    /// The mode a caller named, or the sentence naming the ones we know.
    pub fn parse(text: &str) -> Result<ReadMode, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(ReadMode::Auto),
            "screen" => Ok(ReadMode::Screen),
            "history" => Ok(ReadMode::History),
            "raw" => Ok(ReadMode::Raw),
            other => Err(format!("{other:?} is not a console read mode (auto, screen, history, raw)")),
        }
    }

    /// How this mode is named in an answer.
    pub fn as_str(self) -> &'static str {
        match self {
            ReadMode::Auto => "auto",
            ReadMode::Screen => "screen",
            ReadMode::History => "history",
            ReadMode::Raw => "raw",
        }
    }
}

/// How a written line ends (`specs/vm-console-specs.md` §6.3).
///
/// A tty submits on **CR** (`ICRNL`): appending an LF, which is what `newline: true` used to do, is
/// silently ignored by a shell — the measured defect of §1.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enter {
    /// `\r`, what a shell's Enter is, and the default.
    Cr,
    /// `\n`, for a guest that wants it (a `getty` that takes LF, an installer's menu).
    Lf,
    /// Nothing: the text is written as it comes.
    None,
}

impl Enter {
    /// The ending a caller named, or the sentence naming the ones we know.
    pub fn parse(text: &str) -> Result<Enter, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "cr" | "enter" | "return" => Ok(Enter::Cr),
            "lf" | "newline" => Ok(Enter::Lf),
            "none" | "nothing" => Ok(Enter::None),
            other => Err(format!("{other:?} is not a line ending (cr, lf, none)")),
        }
    }

    /// The bytes this ending is.
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Enter::Cr => b"\r",
            Enter::Lf => b"\n",
            Enter::None => b"",
        }
    }

    /// How this ending is named in an answer.
    pub fn as_str(self) -> &'static str {
        match self {
            Enter::Cr => "cr",
            Enter::Lf => "lf",
            Enter::None => "none",
        }
    }
}

/// What a caller asked a machine's console for (`§6.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleRequest {
    /// How to render the answer.
    pub mode: ReadMode,
    /// `history`: how many rendered lines (clamped to [`MAX_LINES`]).
    pub lines: usize,
    /// `raw`: at most this many bytes.
    pub max_bytes: usize,
    /// `raw`: an explicit position, for a caller that keeps its own (the operator's terminal). When
    /// `Some`, the session's stored cursor is neither read nor written.
    pub from: Option<u64>,
    /// `raw`: `true` keeps the bytes exactly as they arrived; `false` drops the escape sequences and
    /// keeps the stream's own text (`ansi: strip`).
    pub keep_ansi: bool,
    /// `history`/`screen`: fold runs of identical lines into `… (x12)`.
    pub collapse: bool,
    /// Put the truncation notes **inside the text** (`§7.3`). For `raw` this is what keeps the note
    /// out of a stream a terminal parses (the operator's pane, a script), so only the tools ask for
    /// it; a **rendered** answer's notes are always in its text, because there is nothing else to parse.
    pub notes: bool,
}

impl Default for ConsoleRequest {
    fn default() -> Self {
        ConsoleRequest {
            mode: ReadMode::Auto,
            lines: DEFAULT_LINES,
            max_bytes: 64 * 1024,
            from: None,
            keep_ansi: false,
            collapse: true,
            notes: false,
        }
    }
}

/// What a rendered read answers (`§6.1`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConsoleView {
    /// Which mode produced this: `auto` resolves to `screen` or `history`, and this says which.
    pub mode: &'static str,
    /// The text: the window, the tail, or (for `raw`) the stream.
    pub text: String,
    /// The position in the **byte stream** this reader is at, for a later `raw` read.
    pub cursor: u64,
    /// The generation of the session this console belongs to (`§5.2`).
    pub generation: u64,
    /// The reader's position belonged to an older session (`§5.2`).
    pub reset: bool,
    /// `raw`: bytes the reader never saw.
    pub dropped: bool,
    /// `raw`: more is waiting than this answer carries.
    pub more: bool,
    /// Whether the guest is on the **alternate screen** (a full-screen program is drawing).
    pub alternate: bool,
    /// The OSC window title, which is how a build or a TUI names itself.
    pub title: String,
    /// The window's size, in rows and columns.
    pub rows: u16,
    /// The window's width.
    pub cols: u16,
    /// `history`: how many rendered lines this answer carries.
    pub shown_lines: usize,
    /// `history`: how many rendered lines the terminal holds.
    pub total_lines: usize,
}

/// How long to wait for a console answer, and for what (`specs/vm-console-specs.md` §6.1).
#[derive(Debug, Clone)]
pub struct ConsoleWait {
    /// The longest to wait for the answer.
    pub wait: std::time::Duration,
    /// Return as soon as this appears in the rendered text.
    pub until: Option<String>,
    /// With no `until`: return once the output has been **quiet** for this long — "the command
    /// finished", without the caller having to guess a prompt. Zero means "the first output".
    pub settle: std::time::Duration,
}

impl Default for ConsoleWait {
    fn default() -> Self {
        ConsoleWait { wait: std::time::Duration::ZERO, until: None, settle: std::time::Duration::ZERO }
    }
}

impl ConsoleWait {
    /// Whether the caller asked to wait at all.
    pub fn is_immediate(&self) -> bool {
        self.wait.is_zero()
    }
}

/// What a **wait** (or a send) answered: the console, whether the pattern was seen, and whether time
/// ran out first (`§6.1`).
#[derive(Debug, Clone)]
pub struct ConsoleAnswer {
    /// The console, rendered in the mode the caller asked for.
    pub view: ConsoleView,
    /// `until` was found in the rendered text.
    pub matched: bool,
    /// The wait ended because its time ran out, with the pattern unmatched and nothing new.
    pub timed_out: bool,
    /// Bytes written by this call (a send; a bare wait writes nothing).
    pub written: usize,
}

/// The OSC window title a guest set, kept from the stream (`§6.1`).
///
/// `vt100` reports these through callbacks because they have no place in the grid; the harness keeps
/// the last one, which is what a build tool's progress (`20%`) shows up as.
#[derive(Debug, Default)]
struct TitleSink {
    title: String,
}

impl vt100::Callbacks for TitleSink {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }

    /// A guest that sets only the icon name (OSC 1) is naming the window too, unless it set a title.
    fn set_window_icon_name(&mut self, _: &mut vt100::Screen, name: &[u8]) {
        if self.title.is_empty() {
            self.title = String::from_utf8_lossy(name).into_owned();
        }
    }
}

/// A reader's position in one machine's console.
type CursorKey = (String, String);

/// One machine's scrollback: the bytes, and how many have ever arrived.
#[derive(Debug, Default)]
struct Ring {
    data: VecDeque<u8>,
    /// Every byte ever appended. A cursor is a position in this sequence, so two readers can be at
    /// different places in the same stream.
    total: u64,
}

impl Ring {
    /// The sequence number of the oldest byte still held.
    fn start(&self) -> u64 {
        self.total - self.data.len() as u64
    }

    /// Append, dropping the oldest bytes past the limit.
    fn append(&mut self, bytes: &[u8], limit: usize) {
        self.data.extend(bytes);
        self.total += bytes.len() as u64;
        while self.data.len() > limit {
            self.data.pop_front();
        }
    }

    /// The bytes from `cursor` to the end, at most `max_bytes`: the bytes, the position they end at,
    /// how many the reader never saw, and whether more is waiting.
    fn slice(&self, cursor: u64, max_bytes: usize) -> (Vec<u8>, u64, u64, bool) {
        let start = self.start();
        // A position past the end is clamped back to it: a caller that kept a cursor across a machine
        // that stopped and started again would otherwise be handed nothing for ever.
        let from = cursor.max(start).min(self.total);
        let offset = (from - start) as usize;
        let available = self.data.len().saturating_sub(offset);
        let take = available.min(max_bytes.max(1));
        let bytes: Vec<u8> = self.data.iter().skip(offset).take(take).copied().collect();
        let next = from + take as u64;
        let dropped = from.saturating_sub(cursor);
        let more = take < available;
        (bytes, next, dropped, more)
    }
}

/// One machine's console: the byte ring, the rendered terminal, and which boot it is (`§4.1`).
struct MachineConsole {
    ring: Ring,
    terminal: vt100::Parser<TitleSink>,
}

impl MachineConsole {
    fn new(rows: u16, cols: u16, history: usize) -> Self {
        MachineConsole { ring: Ring::default(), terminal: terminal(rows, cols, history) }
    }
}

/// A fresh parser: rows and columns of at least one, and no more than `history` rendered rows kept.
fn terminal(rows: u16, cols: u16, history: usize) -> vt100::Parser<TitleSink> {
    vt100::Parser::new_with_callbacks(rows.max(1), cols.max(1), history, TitleSink::default())
}

/// Where one reader is, and which boot it has seen (`§5.2`).
#[derive(Debug, Clone, Copy)]
struct CursorState {
    at: u64,
    seen: u64,
}

/// The hub's shared state: an `Arc` so a watcher (the QMP events thread, `§5.3`) can clear a machine's
/// console while a request is being answered.
struct Hub {
    limit: usize,
    rows: u16,
    cols: u16,
    history: usize,
    machines: Mutex<HashMap<String, MachineConsole>>,
    cursors: Mutex<HashMap<CursorKey, CursorState>>,
    /// Which boot each machine's console is on (`§5.2`), kept **apart from the console**: a machine
    /// that was removed and created again under the same id is a new session, even though its console
    /// is new too, and a reader that watched the old one is told rather than clamped.
    generations: Mutex<HashMap<String, u64>>,
    /// Woken on every append, so a waiting reader looks again (`§6.1`).
    appended: tokio::sync::Notify,
}

/// Every machine's console, and every reader's cursor. Cheap to clone: the state is shared.
#[derive(Clone)]
pub struct ConsoleHub {
    inner: Arc<Hub>,
}

impl std::fmt::Debug for ConsoleHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ConsoleHub").field("limit", &self.inner.limit).finish_non_exhaustive()
    }
}

impl Default for ConsoleHub {
    fn default() -> Self {
        ConsoleHub::new(DEFAULT_SCROLLBACK)
    }
}

impl ConsoleHub {
    /// A hub that keeps `limit` bytes per machine, with the default 80×24 window and 1 000 rendered
    /// rows (`§4.3`).
    pub fn new(limit: usize) -> Self {
        ConsoleHub::with_size(limit, DEFAULT_ROWS, DEFAULT_COLS, DEFAULT_HISTORY)
    }

    /// A hub with an explicit window and history (`§7.1`).
    pub fn with_size(limit: usize, rows: u16, cols: u16, history: usize) -> Self {
        ConsoleHub {
            inner: Arc::new(Hub {
                limit,
                rows,
                cols,
                history,
                machines: Mutex::new(HashMap::new()),
                cursors: Mutex::new(HashMap::new()),
                generations: Mutex::new(HashMap::new()),
                appended: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Append what a guest wrote: into the ring (`raw` readers) and into the grid (`screen`/`history`).
    pub fn append(&self, vm: &str, bytes: &[u8]) -> usize {
        if bytes.is_empty() {
            return 0;
        }
        let (rows, cols, history) = (self.inner.rows, self.inner.cols, self.inner.history);
        {
            let mut machines = self.inner.machines.lock().expect("the console buffers");
            let machine = machines
                .entry(vm.to_string())
                .or_insert_with(|| MachineConsole::new(rows, cols, history));
            machine.ring.append(bytes, self.inner.limit);
            // The parser is fed the same bytes: escapes are interpreted, not echoed (`§8`). A sequence
            // split across two appends is the parser's own state, which is why the parser is kept.
            machine.terminal.process(bytes);
        }
        self.inner.appended.notify_waiters();
        bytes.len()
    }

    /// What a reader has not seen yet (`mode: raw`, the session's own cursor).
    ///
    /// A reader that is **new** starts at the scrollback's beginning: opening a viewer should show the
    /// boot log, not just what happens next.
    pub fn read(&self, vm: &str, session: &str, max_bytes: usize) -> ConsoleSlice {
        self.read_at(vm, session, None, max_bytes)
    }

    /// What a reader has not seen yet, from an **explicit position** when one is given.
    ///
    /// The operator's terminal is the caller that passes one (`§5`): its first read asks for `0`, which
    /// replays the whole retained scrollback — that is what makes closing the viewer and opening it
    /// again show what the guest printed in the meantime, and what makes the sentence "this guest is
    /// not writing to its serial console" mean it. Every later read follows the cursor the harness
    /// answered with. A caller with no position of its own — the agent's `vm_console_read` — keeps the
    /// cursor stored under its session, which is what lets two readers of one tty advance separately.
    pub fn read_at(&self, vm: &str, session: &str, from: Option<u64>, max_bytes: usize) -> ConsoleSlice {
        let request = ConsoleRequest {
            mode: ReadMode::Raw,
            max_bytes,
            from,
            // The operator's terminal parses the bytes itself (xterm.js): this path is the stream.
            keep_ansi: true,
            ..ConsoleRequest::default()
        };
        let view = self.read_view(vm, session, &request);
        ConsoleSlice {
            data: view.text,
            cursor: view.cursor,
            generation: view.generation,
            reset: view.reset,
            dropped: view.dropped,
            more: view.more,
        }
    }

    /// Answer one read in the mode the caller asked for (`§6.1`).
    pub fn read_view(&self, vm: &str, session: &str, request: &ConsoleRequest) -> ConsoleView {
        let (rows, cols, history) = (self.inner.rows, self.inner.cols, self.inner.history);
        let mut machines = self.inner.machines.lock().expect("the console buffers");
        let machine = machines
            .entry(vm.to_string())
            .or_insert_with(|| MachineConsole::new(rows, cols, history));
        let generation = self.generation(vm);
        let start = machine.ring.start();
        let (from, reset, fresh) = self.position(vm, session, generation, start, request.from);
        let (window_rows, window_cols) = machine.terminal.screen().size();

        let mut view = ConsoleView {
            mode: request.mode.as_str(),
            generation,
            reset,
            alternate: machine.terminal.screen().alternate_screen(),
            title: machine.terminal.callbacks().title.clone(),
            rows: window_rows,
            cols: window_cols,
            cursor: from,
            ..ConsoleView::default()
        };

        // Where this reader ends up. A rendered read is **position-independent** (`§6.1`): it reports
        // the reader's position but does not consume the stream, so a later `raw` read is not handed a
        // hole where the window used to be.
        let next = if request.mode == ReadMode::Raw {
            let (bytes, next, dropped, more) = machine.ring.slice(from, request.max_bytes);
            view.text = if request.keep_ansi {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                strip_ansi(&bytes)
            };
            view.cursor = next;
            // A brand-new reader whose scrollback begins past zero has already missed bytes: it is told
            // so rather than being handed a stream that looks complete.
            view.dropped = dropped > 0 || (fresh && start > 0);
            view.more = more;
            view.shown_lines = view.text.lines().count();
            view.total_lines = view.shown_lines;
            // The note goes **inside the text** (`§7.3`): the model reads the text, not the envelope.
            let mut note = String::new();
            if view.dropped {
                note.push_str(&format!(
                    "[console: {} bytes dropped (the scrollback keeps the last {} bytes); cursor={}]\n",
                    dropped.max(if fresh { start } else { 0 }),
                    self.inner.limit,
                    next
                ));
            }
            if view.more {
                note.push_str(&format!("[console: more is waiting; read again with cursor={}]\n", next));
            }
            if request.notes && !note.is_empty() {
                view.text = format!("{note}{}", view.text);
            }
            next
        } else {
            // `auto` is what a person would see: a TUI reads as its window, anything else as a tail.
            let mode = match request.mode {
                ReadMode::Auto => {
                    if view.alternate {
                        ReadMode::Screen
                    } else {
                        ReadMode::History
                    }
                }
                other => other,
            };
            view.mode = mode.as_str();
            match mode {
                ReadMode::Screen => {
                    // The window, plain and joined, with the blank rows below the cursor trimmed: it is
                    // `rows × cols` characters at most by construction.
                    view.text = machine.terminal.screen().contents();
                    view.shown_lines = view.text.lines().count();
                    view.total_lines = view.shown_lines;
                }
                _ => {
                    let lines = request.lines.clamp(1, MAX_LINES);
                    let rendered = logical_lines(rendered_rows(&mut machine.terminal), false);
                    view.total_lines = rendered.len();
                    let all =
                        if request.collapse { collapse_runs(&rendered) } else { rendered };
                    let shown = if all.len() > lines { &all[all.len() - lines..] } else { &all[..] };
                    view.shown_lines = shown.len();
                    view.text = shown.join("\n");
                    if all.len() > shown.len() {
                        view.text = format!(
                            "[console: showing the last {} of {} rendered lines]\n{}",
                            shown.len(),
                            all.len(),
                            view.text
                        );
                    }
                }
            }
            from
        };

        self.remember(vm, session, next, generation, request.from.is_some());
        view.cursor = if request.mode == ReadMode::Raw { next } else { from };
        view
    }

    /// Wait until something is appended to any machine, or `timeout` passes (`§6.1`).
    ///
    /// A reader that waits still **checks** rather than observes: nothing pumps a machine's socket on
    /// its own (a machine nobody watches costs nothing), so the caller pumps and re-reads between
    /// waits, and this only decides how long it sleeps for.
    pub async fn wait_appended(&self, timeout: std::time::Duration) {
        let _ = tokio::time::timeout(timeout, self.inner.appended.notified()).await;
    }

    /// Where a reader is now, and whether the position it kept belongs to an older boot (`§5.2`).
    fn position(&self, vm: &str, session: &str, generation: u64, start: u64, explicit: Option<u64>) -> (u64, bool, bool) {
        if let Some(from) = explicit {
            // An explicit position is the caller's own: nothing is read out of, or written into, the
            // session's stored cursor to answer it.
            return (from, false, false);
        }
        let cursors = self.inner.cursors.lock().expect("the console cursors");
        match cursors.get(&(vm.to_string(), session.to_string())) {
            Some(state) if state.seen != generation => (start, true, false),
            Some(state) => (state.at, false, false),
            // A reader that has never read starts at the scrollback's beginning, so opening a viewer
            // shows the boot log rather than only what happens next.
            None => (start, false, true),
        }
    }

    /// Remember where a reader is. An explicit position is the caller's own and is not stored.
    fn remember(&self, vm: &str, session: &str, at: u64, generation: u64, explicit: bool) {
        if explicit {
            return;
        }
        self.inner
            .cursors
            .lock()
            .expect("the console cursors")
            .insert((vm.to_string(), session.to_string()), CursorState { at, seen: generation });
    }

    /// Forget a reader's cursor (a session that stops watching re-reads the scrollback next time).
    pub fn forget(&self, vm: &str, session: &str) {
        self.inner
            .cursors
            .lock()
            .expect("the console cursors")
            .remove(&(vm.to_string(), session.to_string()));
    }

    /// Clear a machine's console because its session ended: the next boot starts a new one (`§5.1`).
    ///
    /// The bytes, the rendered window and every reader's cursor go; the **generation** stays and is
    /// bumped, so a reader that comes back is told the console starts over rather than being clamped
    /// into a stream it never saw the beginning of (`§5.2`).
    pub fn reset(&self, vm: &str) {
        // The lock order is the same everywhere — the consoles first, then their generations and
        // cursors — so a read that holds the consoles cannot see a half-cleared machine, and a clear
        // cannot land between a read's own two lookups.
        let mut machines = self.inner.machines.lock().expect("the console buffers");
        {
            let mut generations = self.inner.generations.lock().expect("the console generations");
            // A console nobody has cleared is session 1 (what `generation` answers), and every clear
            // is the **next** one: the invariant a reader depends on is that clearing always changes
            // the number, so a reader with an older one is always told (`§5.2`).
            let generation = generations.entry(vm.to_string()).or_insert(1);
            *generation += 1;
        }
        // The bytes and the window go; the entry itself is dropped, so a machine whose console nobody
        // reads costs nothing but its generation.
        machines.remove(vm);
        drop(machines);
        // Every reader keeps its **record** but not its position: the next read is told the session
        // changed (`reset`) instead of being silently clamped into the new stream (`§5.2`).
        for ((key, _), state) in self.inner.cursors.lock().expect("the console cursors").iter_mut() {
            if key == vm {
                state.at = 0;
            }
        }
        self.inner.appended.notify_waiters();
    }

    /// Forget a machine's console entirely (the machine was removed).
    ///
    /// The **generation is kept**: a machine created again under the same id is a new session, and a
    /// reader that watched the old one is told so rather than picking up where the old console left off.
    pub fn forget_machine(&self, vm: &str) {
        self.inner.machines.lock().expect("the console buffers").remove(vm);
        // (No generation bump: the machine is gone rather than cleared, and `remove` has already been
        // through `reset` — the number is kept so a machine created again is a **new** session.)
        // The readers keep their records, with no position: the machine is gone, so the next time they
        // read it — a machine created again under the same id — they are told (`reset`).
        for ((key, _), state) in self.inner.cursors.lock().expect("the console cursors").iter_mut() {
            if key == vm {
                state.at = 0;
            }
        }
    }

    /// How many bytes are held for a machine (a test and a status field both read this).
    pub fn held(&self, vm: &str) -> usize {
        self.inner
            .machines
            .lock()
            .expect("the console buffers")
            .get(vm)
            .map(|machine| machine.ring.data.len())
            .unwrap_or(0)
    }

    /// How many bytes the guest has written in this session: what a wait compares against to know
    /// that output arrived (`§6.1`). It restarts at zero with every clear.
    pub fn bytes_seen(&self, vm: &str) -> u64 {
        self.inner
            .machines
            .lock()
            .expect("the console buffers")
            .get(vm)
            .map(|machine| machine.ring.total)
            .unwrap_or(0)
    }

    /// Which boot a machine's console is on (`§5.2`).
    pub fn generation(&self, vm: &str) -> u64 {
        self.inner.generations.lock().expect("the console generations").get(vm).copied().unwrap_or(1)
    }
}

/// One rendered row as the terminal holds it: its text, and whether the next row continues it.
#[derive(Debug)]
struct RenderedRow {
    text: String,
    wrapped: bool,
}

/// Every rendered row the terminal still holds: the retained scrollback, then the live window.
///
/// `vt100` shows a **window** onto its buffer, so the whole of it is read one window at a time, from
/// the live screen upwards, and the overlap of the last (partly clamped) page is trimmed. The result
/// is bounded by the parser's own history (1 000 rows by default), never by how much the guest printed.
fn rendered_rows(terminal: &mut vt100::Parser<TitleSink>) -> Vec<RenderedRow> {
    let screen = terminal.screen_mut();
    let (rows, cols) = screen.size();
    let rows = rows.max(1) as usize;
    // The top of the retained buffer: `set_scrollback` clamps, and the clamped value is how many rows
    // are held above the window.
    screen.set_scrollback(usize::MAX);
    let scrollback = screen.scrollback();
    let mut collected: VecDeque<RenderedRow> = VecDeque::new();
    // The smallest buffer index collected so far: the next page contributes only what is above it.
    let mut lowest = scrollback;
    let mut offset = 0usize;
    let mut first = true;
    loop {
        screen.set_scrollback(offset);
        let view: &vt100::Screen = screen;
        let start = scrollback - offset;
        let page: Vec<RenderedRow> = view
            .rows(0, cols)
            .enumerate()
            .map(|(index, text)| RenderedRow { text, wrapped: view.row_wrapped(index as u16) })
            .collect();
        let keep = if first { page.len() } else { lowest.saturating_sub(start).min(page.len()) };
        let mut kept: VecDeque<RenderedRow> = page.into_iter().take(keep).collect();
        kept.append(&mut collected);
        collected = kept;
        if keep > 0 {
            lowest = start;
        }
        if offset == scrollback {
            break;
        }
        first = false;
        offset = (offset + rows).min(scrollback);
    }
    // Leave the screen where a caller expects it: the live window at the bottom. (The screen is a
    // projection; the scroll position is the view's, and a reader must not leave it scrolled back.)
    screen.set_scrollback(0);
    collected.into_iter().collect()
}

/// The logical lines of a rendered terminal: a wrapped row is joined to the row below it (`§6.1`), the
/// blank rows past the last thing the guest printed are dropped, and (optionally) runs of identical
/// lines are folded.
///
/// A carriage return's progress (`p 10%\rp 20%`) is already collapsed **by the terminal**, not here:
/// the grid holds one row per line, and it holds the last thing written to it.
fn logical_lines(rows: Vec<RenderedRow>, collapse: bool) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for row in rows {
        current.push_str(&row.text);
        if !row.wrapped {
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    while lines.last().map(|line| line.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    if collapse {
        collapse_runs(&lines)
    } else {
        lines
    }
}

/// Fold a run of three or more identical non-blank lines into one that says how many (`§6.1`).
///
/// Three, not two: two identical lines are a normal thing for a build to print, and losing both would
/// be a worse answer than the tokens saved.
fn collapse_runs(lines: &[String]) -> Vec<String> {
    let mut folded = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let line = &lines[index];
        let mut run = 1;
        while index + run < lines.len() && lines[index + run] == *line {
            run += 1;
        }
        if !line.trim().is_empty() && run >= 3 {
            folded.push(format!("{line} … (x{run})"));
        } else {
            for _ in 0..run {
                folded.push(line.clone());
            }
        }
        index += run;
    }
    folded
}

/// The **text** of a byte stream with its escape sequences removed (`ansi: strip`, `§6.1`).
///
/// The stream's text, not its rendering: the bytes a line carries (CR, LF, Tab, Backspace) are kept
/// and everything the terminal would have acted on is dropped, so the answer stays the same stream with
/// the same cursor semantics. What a terminal would *show* is `mode: screen` — this makes no claim
/// about that. `vte` is the parser `vt100` itself wraps; this is only its "print" and "execute" half.
fn strip_ansi(bytes: &[u8]) -> String {
    /// The perforer that keeps the text and the line controls, and nothing else.
    #[derive(Default)]
    struct Text(String);

    impl vte::Perform for Text {
        fn print(&mut self, character: char) {
            self.0.push(character);
        }

        fn execute(&mut self, byte: u8) {
            // Only the controls a line's text carries: a bell or a NUL is not text.
            if matches!(byte, b'\n' | b'\r' | b'\t' | 0x08) {
                self.0.push(byte as char);
            }
        }
    }

    let mut text = Text::default();
    let mut parser = vte::Parser::new();
    parser.advance(&mut text, bytes);
    text.0
}

/// The connection to one machine's console socket.
#[derive(Debug)]
pub struct ConsoleLink {
    path: PathBuf,
    #[cfg(unix)]
    stream: Option<std::os::unix::net::UnixStream>,
    /// Whether the socket is in blocking mode, which [`ConsoleLink::write`] needs (a full buffer must
    /// wait, not fail) and a **read** must never inherit: a read is "what is waiting now", and the
    /// console is read when somebody asks, never by waiting for the guest to type.
    #[cfg(unix)]
    blocking: bool,
}

impl ConsoleLink {
    /// A link to a machine's console socket (connected lazily, because QEMU creates it while it
    /// starts).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        ConsoleLink {
            path: path.into(),
            #[cfg(unix)]
            stream: None,
            #[cfg(unix)]
            blocking: false,
        }
    }

    /// The socket this link talks to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the socket is connected right now.
    pub fn connected(&self) -> bool {
        #[cfg(unix)]
        {
            self.stream.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Whether the socket exists at all (QEMU has started far enough to create it).
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Read whatever is waiting, appending it to `out`. Returns how many bytes arrived.
    ///
    /// A missing socket is not an error — the machine may still be starting, or may never write to its
    /// serial line — so this answers `0` rather than failing.
    #[cfg(unix)]
    pub fn read_available(&mut self, out: &mut Vec<u8>) -> Result<usize, String> {
        use std::io::Read as _;
        if let Some(stream) = self.stream.as_ref() {
            if self.blocking {
                stream
                    .set_nonblocking(true)
                    .map_err(|err| format!("cannot set the console socket non-blocking: {err}"))?;
                self.blocking = false;
            }
        }
        if self.stream.is_none() {
            if !self.path.exists() {
                return Ok(0);
            }
            match std::os::unix::net::UnixStream::connect(&self.path) {
                Ok(stream) => {
                    stream
                        .set_nonblocking(true)
                        .map_err(|err| format!("cannot set the console socket non-blocking: {err}"))?;
                    self.stream = Some(stream);
                }
                Err(err) => return Err(format!("cannot connect to the console socket '{}': {err}", self.path.display())),
            }
        }
        let mut total = 0;
        let mut buffer = [0u8; 8192];
        loop {
            let stream = self.stream.as_mut().expect("connected above");
            match stream.read(&mut buffer) {
                Ok(0) => {
                    // The guest closed its side (QEMU exited): drop the connection so a later read can
                    // reconnect to a restarted machine.
                    self.stream = None;
                    break;
                }
                Ok(read) => {
                    out.extend_from_slice(&buffer[..read]);
                    total += read;
                    if read < buffer.len() {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("cannot read the console socket '{}': {err}", self.path.display())),
            }
        }
        Ok(total)
    }

    /// Read whatever is waiting (not supported off unix).
    #[cfg(not(unix))]
    pub fn read_available(&mut self, _out: &mut Vec<u8>) -> Result<usize, String> {
        Err("the console needs unix sockets (this platform has none)".to_string())
    }

    /// Write bytes to the guest's serial line.
    #[cfg(unix)]
    pub fn write(&mut self, bytes: &[u8]) -> Result<usize, String> {
        use std::io::Write as _;
        if !self.path.exists() {
            return Err(format!(
                "the console socket '{}' does not exist: the machine is not running",
                self.path.display()
            ));
        }
        if self.stream.is_none() {
            let stream = std::os::unix::net::UnixStream::connect(&self.path)
                .map_err(|err| format!("cannot connect to the console socket '{}': {err}", self.path.display()))?;
            stream
                .set_nonblocking(false)
                .map_err(|err| format!("cannot set the console socket blocking: {err}"))?;
            self.blocking = true;
            self.stream = Some(stream);
        }
        let stream = self.stream.as_mut().expect("connected above");
        stream
            .write_all(bytes)
            .map_err(|err| format!("cannot write to the console socket '{}': {err}", self.path.display()))?;
        Ok(bytes.len())
    }

    /// Write bytes (not supported off unix).
    #[cfg(not(unix))]
    pub fn write(&mut self, _bytes: &[u8]) -> Result<usize, String> {
        Err("the console needs unix sockets (this platform has none)".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hub with a small ring and a small window, so a test can see the window's edges.
    fn hub(limit: usize) -> ConsoleHub {
        ConsoleHub::with_size(limit, 4, 20, 100)
    }

    fn screen(hub: &ConsoleHub, vm: &str) -> ConsoleView {
        hub.read_view(vm, "s", &ConsoleRequest { mode: ReadMode::Screen, ..ConsoleRequest::default() })
    }

    fn history(hub: &ConsoleHub, vm: &str, lines: usize) -> ConsoleView {
        hub.read_view(vm, "s", &ConsoleRequest { mode: ReadMode::History, lines, ..ConsoleRequest::default() })
    }

    #[test]
    fn two_readers_keep_independent_cursors() {
        // The agent's cursor and the operator's viewer must not consume each other's bytes (§5).
        let hub = ConsoleHub::new(1024);
        hub.append("vm1", b"boot: linux 6.1\n");

        let agent = hub.read("vm1", "session-a", 4096);
        assert_eq!(agent.data, "boot: linux 6.1\n");
        assert!(!agent.truncated());

        // The agent read it; the operator's viewer, which just connected, still sees the scrollback.
        let viewer = hub.read("vm1", "session-b", 4096);
        assert_eq!(viewer.data, "boot: linux 6.1\n");

        // Nothing new for the agent.
        assert_eq!(hub.read("vm1", "session-a", 4096).data, "");

        hub.append("vm1", b"login: ");
        assert_eq!(hub.read("vm1", "session-a", 4096).data, "login: ");
        assert_eq!(hub.read("vm1", "session-b", 4096).data, "login: ");
    }

    #[test]
    fn a_small_read_says_more_is_waiting_and_moves_only_by_what_was_read() {
        let hub = ConsoleHub::new(1024);
        hub.append("vm1", b"abcdefghij");
        let first = hub.read("vm1", "s", 4);
        assert_eq!(first.data, "abcd");
        assert!(first.more, "there is more waiting");
        assert!(!first.dropped, "nothing was lost: the reader can come back for it");
        assert!(first.truncated());
        let second = hub.read("vm1", "s", 100);
        assert_eq!(second.data, "efghij");
        assert!(!second.truncated());
        assert_eq!(second.cursor, 10);
    }

    #[test]
    fn a_reader_that_falls_behind_is_told_it_was_truncated() {
        // The scrollback is bounded: an agent that comes back after a megabyte of boot spam is told
        // what it lost rather than being handed a hole.
        let hub = ConsoleHub::new(8);
        hub.append("vm1", b"0123456789");
        let slice = hub.read("vm1", "s", 1024);
        assert_eq!(slice.data, "23456789");
        assert!(slice.dropped, "the oldest bytes were dropped");
        assert!(!slice.more, "and there is nothing more waiting");
        // The byte count is in the text, where the model reads it (§7.3).
        assert!(slice.dropped, "{slice:?}");
    }

    #[test]
    fn the_text_of_a_raw_read_says_what_was_dropped_and_what_is_waiting() {
        let hub = ConsoleHub::new(8);
        hub.append("vm1", b"0123456789");
        let dropped = hub.read_view(
            "vm1",
            "s",
            &ConsoleRequest { mode: ReadMode::Raw, notes: true, ..ConsoleRequest::default() },
        );
        assert!(dropped.text.starts_with("[console: 2 bytes dropped"), "{}", dropped.text);
        assert!(dropped.text.contains("the scrollback keeps the last 8 bytes"), "{}", dropped.text);
        // A caller that parses the bytes itself (the operator's terminal, a script) is not handed the
        // note: it would be *shown as output*.
        let clean = hub.read_at("vm1", "viewer:s", Some(0), 1024);
        assert_eq!(clean.data, "23456789", "no note in a stream a terminal parses");

        // And the *other* kind of cut says how to carry on rather than what was lost.
        let hub = ConsoleHub::new(1024);
        hub.append("vm1", b"0123456789");
        let view = hub.read_view(
            "vm1",
            "s",
            &ConsoleRequest { mode: ReadMode::Raw, max_bytes: 4, notes: true, ..ConsoleRequest::default() },
        );
        assert!(view.text.contains("more is waiting; read again with cursor=4"), "{}", view.text);
        assert_eq!(view.cursor, 4);
    }

    #[test]
    fn a_terminal_that_asks_from_zero_replays_what_it_missed() {
        // The operator's terminal (§5) positions itself instead of owning a cursor: closing the viewer
        // and opening it again asks for `0` again, which is what brings the output that arrived while
        // it was shut back onto the screen.
        let hub = ConsoleHub::new(1024);
        hub.append("vm1", b"boot\n");
        let viewer = hub.read_at("vm1", "viewer:s", Some(0), 4096);
        assert_eq!(viewer.data, "boot\n");
        assert_eq!(viewer.cursor, 5);
        assert!(!viewer.truncated(), "the whole scrollback is still held");

        // It follows its own cursor afterwards, and does not see the same bytes twice.
        hub.append("vm1", b"login: ");
        assert_eq!(hub.read_at("vm1", "viewer:s", Some(viewer.cursor), 4096).data, "login: ");
        assert_eq!(hub.read_at("vm1", "viewer:s", Some(5), 4096).data, "login: ");

        // The **agent's** cursor is the session's own and is untouched by the viewer's reads: it still
        // sees everything since its last read, and the viewer's explicit position did not move it.
        assert_eq!(hub.read("vm1", "agent", 4096).data, "boot\nlogin: ");
        assert_eq!(hub.read("vm1", "agent", 4096).data, "");
    }

    #[test]
    fn a_position_past_the_end_is_clamped_to_it() {
        // A terminal that kept its cursor across a machine that stopped and started again asks for a
        // position the new tty never reaches: it is handed the end rather than nothing for ever.
        let hub = ConsoleHub::new(1024);
        hub.append("vm1", b"hi");
        let slice = hub.read_at("vm1", "viewer:s", Some(9999), 4096);
        assert_eq!(slice.data, "");
        assert_eq!(slice.cursor, 2, "the cursor is brought back to the end of the stream");
        hub.append("vm1", b"! ");
        assert_eq!(hub.read_at("vm1", "viewer:s", Some(slice.cursor), 4096).data, "! ");
    }

    #[test]
    fn a_terminal_that_asks_from_zero_is_told_what_the_ring_dropped() {
        let hub = ConsoleHub::new(4);
        hub.append("vm1", b"0123456789");
        let slice = hub.read_at("vm1", "viewer:s", Some(0), 4096);
        assert_eq!(slice.data, "6789");
        assert!(slice.truncated(), "the oldest bytes are gone and the viewer is told so");
    }

    #[test]
    fn escapes_are_interpreted_and_never_echoed() {
        // The class of bug the grid exists for (§8): a cursor-addressed TUI must read as its window,
        // not as a stream of escapes. `ESC[1;1H` is a position, `ESC[2K` erases a line, `ESC[7m` is a
        // colour — none of them is text.
        let hub = hub(4096);
        hub.append("vm1", b"\x1b[1;1H\x1b[2Khello\x1b[7m!\x1b[m");
        let view = screen(&hub, "vm1");
        assert_eq!(view.text, "hello!", "{:?}", view.text);
        assert!(!view.text.contains('\x1b'));
        // The cursor is where the guest left it: just after the `!`.
        assert_eq!(view.shown_lines, 1);

        // A sequence split across two appends is the parser's state, not two broken sequences.
        hub.append("vm1", b"\x1b[");
        hub.append("vm1", b"1;1Hsecond");
        assert_eq!(screen(&hub, "vm1").text, "second");
    }

    #[test]
    fn carriage_return_progress_collapses_by_itself() {
        // `p 10%\rp 20%\rp 100%` is one row: the carriage return moves the cursor, and the grid keeps
        // the last thing written there. No post-processing needed.
        let hub = hub(4096);
        hub.append("vm1", b"p 10%\rp 20%\rp 100%\r\n");
        assert_eq!(history(&hub, "vm1", 50).text, "p 100%");
    }

    #[test]
    fn a_tui_reads_as_its_window_and_leaving_it_restores_the_primary() {
        let hub = hub(4096);
        hub.append("vm1", b"$ ls\r\n");
        // The alternate screen, a frame drawn on it: `auto` answers the window (§6.1).
        hub.append("vm1", b"\x1b[?1049h\x1b[2J\x1b[1;1Htop - 12:00\x1b[2;1H  cpu  3%");
        let auto = hub.read_view("vm1", "s", &ConsoleRequest::default());
        assert_eq!(auto.mode, "screen", "a full-screen program is what a person would see");
        assert_eq!(auto.text, "top - 12:00\n  cpu  3%");
        assert!(auto.alternate);
        // `history` on the alternate screen is its window too: a TUI has no scrollback of its own.
        assert_eq!(history(&hub, "vm1", 50).text, "top - 12:00\n  cpu  3%");
        // Leaving it brings the shell back, and `auto` follows the guest.
        hub.append("vm1", b"\x1b[?1049l");
        let auto = hub.read_view("vm1", "s", &ConsoleRequest::default());
        assert_eq!(auto.mode, "history");
        assert_eq!(auto.text, "$ ls");
    }

    #[test]
    fn the_window_title_is_kept() {
        // How a build tool names its progress: `ESC]2;…BEL`. It is not part of the grid.
        let hub = hub(4096);
        hub.append("vm1", b"\x1b]2;make: 40%\x07building");
        assert_eq!(screen(&hub, "vm1").title, "make: 40%");
        assert_eq!(screen(&hub, "vm1").text, "building");
    }

    #[test]
    fn a_wrapped_line_is_one_logical_line_in_history() {
        // 20 columns of window, 50 characters of output: three physical rows, one line (§8).
        let hub = hub(4096);
        hub.append("vm1", &[b'x'; 50]);
        hub.append("vm1", b"\r\ndone");
        let view = history(&hub, "vm1", 50);
        assert_eq!(view.text, format!("{}\ndone", "x".repeat(50)));
        assert_eq!(view.total_lines, 2, "two logical lines, not four rows");
    }

    #[test]
    fn history_is_bounded_and_says_what_it_left_out() {
        let hub = hub(4096);
        for index in 0..30 {
            hub.append("vm1", format!("line {index}\n").as_bytes());
        }
        let view = history(&hub, "vm1", 10);
        assert_eq!(view.shown_lines, 10);
        assert!(view.total_lines >= 30, "the terminal holds the whole run: {}", view.total_lines);
        assert!(view.text.starts_with("[console: showing the last 10 of"), "{}", view.text);
        assert!(view.text.ends_with("line 29"), "{}", view.text);
        assert!(view.text.contains("line 20\n"), "and it is the *last* ten: {}", view.text);
        assert!(!view.text.contains("line 19"), "{}", view.text);
        assert!(view.text.lines().count() == 11, "the note plus ten lines: {}", view.text);
    }

    #[test]
    fn an_empty_console_answers_empty_and_not_an_error() {
        let hub = hub(4096);
        let view = history(&hub, "nothing", 50);
        assert_eq!(view.text, "");
        assert_eq!(view.total_lines, 0);
        let view = screen(&hub, "nothing");
        assert_eq!(view.text, "");
        assert_eq!(hub.read("nothing", "s", 4096).data, "");
    }

    #[test]
    fn identical_lines_are_folded_but_two_of_them_are_not() {
        let hub = hub(4096);
        hub.append("vm1", b"a\r\nb\r\nb\r\nc\r\nc\r\nc\r\nc\r\nd\r\n");
        let plain = hub.read_view(
            "vm1",
            "s",
            &ConsoleRequest { mode: ReadMode::History, collapse: false, ..ConsoleRequest::default() },
        );
        assert_eq!(plain.text, "a\nb\nb\nc\nc\nc\nc\nd", "unfolded on request");
        let folded = history(&hub, "vm1", 50);
        assert_eq!(folded.text, "a\nb\nb\nc … (x4)\nd", "{}", folded.text);
        assert_eq!(folded.total_lines, 8, "the count is of rendered lines, before folding");
    }

    #[test]
    fn a_raw_read_is_the_bytes_and_strip_gives_its_text() {
        let hub = hub(4096);
        hub.append("vm1", b"\x1b[31mred\x1b[0m\r\nplain\n");
        let kept = hub.read_view(
            "vm1",
            "s",
            &ConsoleRequest { mode: ReadMode::Raw, keep_ansi: true, ..ConsoleRequest::default() },
        );
        assert_eq!(kept.text, "\x1b[31mred\x1b[0m\r\nplain\n", "byte-for-byte, today's behaviour");
        let stripped = hub.read_view(
            "vm1",
            "text",
            &ConsoleRequest { mode: ReadMode::Raw, keep_ansi: false, ..ConsoleRequest::default() },
        );
        assert_eq!(stripped.text, "red\r\nplain\n", "the escapes go, the line controls stay");
        // The cursor semantics are the stream's either way: the same position, the same bytes counted.
        // (The second read is another session's: one reader's cursor is its own, §5.)
        assert_eq!(kept.cursor, stripped.cursor);
    }

    #[test]
    fn a_new_boot_is_a_new_generation_and_the_reader_is_told() {
        // The operator's requirement (§5.1): after a clear, no reader is handed bytes from two boots.
        let hub = hub(4096);
        hub.append("vm1", b"first boot\n");
        let first = hub.read("vm1", "s", 4096);
        assert_eq!(first.generation, 1);
        assert!(!first.reset, "a first read is not a reset");
        assert_eq!(hub.read("vm1", "s", 4096).data, "", "and the cursor follows");

        hub.reset("vm1");
        assert_eq!(hub.generation("vm1"), 2);
        assert_eq!(hub.held("vm1"), 0, "the bytes of the old session are gone");
        hub.append("vm1", b"second boot\n");
        let second = hub.read("vm1", "s", 4096);
        assert!(second.reset, "the reader's cursor was from generation 1");
        assert_eq!(second.data, "second boot\n", "and it starts at the new stream's beginning");
        assert_eq!(second.generation, 2);
        // Only once: the next read is the ordinary one.
        assert!(!hub.read("vm1", "s", 4096).reset);

        // A rendered read is told as well, and tells only once: a model that asks for the window of a
        // machine that just rebooted learns that it is a new boot.
        hub.reset("vm1");
        hub.append("vm1", b"third\n");
        let view = history(&hub, "vm1", 50);
        assert!(view.reset);
        assert_eq!(view.text, "third");
        assert!(!history(&hub, "vm1", 50).reset);
    }

    #[test]
    fn a_rendered_read_does_not_consume_the_stream() {
        // `mode: screen` is position-independent (`§6.1`): asking for the window must not make a later
        // `raw` read skip what the window was showing.
        let hub = hub(4096);
        hub.append("vm1", b"boot\r\nlogin: ");
        assert_eq!(screen(&hub, "vm1").text, "boot\nlogin: ");
        assert_eq!(screen(&hub, "vm1").text, "boot\nlogin: ", "the window is the same twice");
        let raw = hub.read_view("vm1", "s", &ConsoleRequest { mode: ReadMode::Raw, keep_ansi: true, ..ConsoleRequest::default() });
        assert_eq!(raw.text, "boot\r\nlogin: ", "the stream is still there, from its beginning");
    }

    #[test]
    fn a_machines_console_is_cleared_when_its_session_ends() {
        let hub = ConsoleHub::new(64);
        hub.append("vm1", b"hello");
        hub.read("vm1", "s", 64);
        assert_eq!(hub.held("vm1"), 5);
        hub.reset("vm1");
        assert_eq!(hub.generation("vm1"), 2);
        hub.forget_machine("vm1");
        assert_eq!(hub.held("vm1"), 0);
        assert_eq!(hub.generation("vm1"), 2, "a machine removed and created again is still a new session");
        // The same session reads the machine again: it is told this is not the console it watched.
        hub.append("vm1", b"bye");
        let again = hub.read("vm1", "s", 64);
        assert!(again.reset, "{again:?}");
        assert_eq!(again.data, "bye");
    }

    #[test]
    fn the_modes_are_named_as_the_tool_names_them() {
        assert_eq!(ReadMode::parse("").unwrap(), ReadMode::Auto);
        assert_eq!(ReadMode::parse(" SCREEN ").unwrap(), ReadMode::Screen);
        assert_eq!(ReadMode::parse("history").unwrap(), ReadMode::History);
        assert_eq!(ReadMode::parse("raw").unwrap(), ReadMode::Raw);
        let err = ReadMode::parse("pane").unwrap_err();
        assert!(err.contains("auto, screen, history, raw"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_read_after_a_write_does_not_wait_for_the_guest() {
        // The bug this pins: `write` puts the socket into **blocking** mode (a full buffer has to wait
        // rather than fail), and the read that came after it inherited that mode — so a console read
        // blocked until the guest happened to type something. Everything that reads a console (the
        // agent's tools, the operator's pane, `serial_in_use`) reads it *now*.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../temp/q-nb");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("console.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        let guest = std::thread::spawn(move || {
            // The guest takes the connection, writes nothing at all, and holds it: a read by the
            // harness must still answer "nothing is waiting" at once.
            let (_stream, _) = listener.accept().expect("accept");
            std::thread::sleep(std::time::Duration::from_millis(700));
        });

        let mut link = ConsoleLink::new(&socket);
        let started = std::time::Instant::now();
        assert_eq!(link.write(b"ls\n").unwrap(), 3, "the write connects");
        let mut out = Vec::new();
        assert_eq!(link.read_available(&mut out).unwrap(), 0, "and the read answers at once");
        assert!(out.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "a read that waited for the guest would still be waiting: {:?}",
            started.elapsed()
        );
        guest.join().expect("the guest finishes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_reads_what_the_guest_wrote_and_writes_back() {
        // The socket half, against a real unix listener standing in for QEMU's serial line.
        use std::io::{Read as _, Write as _};
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../temp/qemu-console-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("console.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");

        // A read before anybody is listening is not an error: the machine may still be starting.
        let mut link = ConsoleLink::new(root.join("nothing-yet.sock"));
        let mut out = Vec::new();
        assert_eq!(link.read_available(&mut out).unwrap(), 0);
        assert!(out.is_empty());

        // A missing socket is an error to *write* to, with the sentence the tool reports.
        assert!(link.write(b"hi").unwrap_err().contains("does not exist"));

        let writer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream.write_all(b"login: ").unwrap();
            let mut request = [0u8; 3];
            stream.read_exact(&mut request).unwrap();
            stream.write_all(b"ok\n").unwrap();
            request
        });

        let mut link = ConsoleLink::new(&socket);
        // Wait for the guest's first bytes: the link connects on the first successful read.
        let mut seen = Vec::new();
        for _ in 0..200 {
            link.read_available(&mut seen).unwrap();
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(String::from_utf8_lossy(&seen), "login: ");
        assert_eq!(link.write(b"ls\n").unwrap(), 3);
        let mut reply = Vec::new();
        for _ in 0..200 {
            link.read_available(&mut reply).unwrap();
            if !reply.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(String::from_utf8_lossy(&reply), "ok\n");
        let request = writer.join().expect("the writer finishes");
        assert_eq!(&request, b"ls\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
