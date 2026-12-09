# Feature spec — the VM console, as a terminal the agent can work in

> *"Sometimes the console is flooded with text, maybe it could behave like a terminal with a window. I
> really do not know, we have console read and console write tool calls."* — and, on the lifecycle:
> *"if the vm reboot, is stopped, restarted do we clear the console output? include that on the spec, we
> need ensure we clear it for the next usage session of the vm."*

**Status:** **implemented** — §4 (the screen model), §5 (the lifecycle, Option B), §6 (the tool surface)
and §7 (the smaller decisions) landed, and `specs/qemu-vms-specs.md` §5 was amended from here. §7.1 (the
guest's own winsize) and §5.5(2) (the previous-session slot) are **not** implemented: both are the
operator's call and §10 records them as open. §12 lists every place the implementation chose differently
from the proposal, and §13 is the evidence: which test pins which claim.

This spec changes two things — **what the agent reads** (a window, not a byte stream) and **when the
console is forgotten** (a reboot is a new session too) — and adds one tool. It assumes the reader knows
§5 of the VM spec (the console is a tty on a unix socket; the agent and the operator are independent
readers of one bounded scrollback).

---

## 1. The problem, measured

### 1.1 Flooding is real, and it is measured in tokens

`vm_console_read` today returns **raw bytes from a cursor** (`harness-qemu-tools/src/lib.rs:883`), up to
`max_bytes` (default **64 KiB**). `ConsoleHub` keeps the last **256 KiB** per machine
(`console.rs:20`). There is no line mode, no window, no filter and no wait.

Measured on this host, with a real guest (`temp/vm-console-audit.sh` boots Alpine on the harness's own
network and measures the console bytes each command produces):

| what | console bytes | ≈ tokens (chars ÷ 4) |
|---|---|---|
| one **Ubuntu live-server boot** (`temp/vm-ubuntu-live/console.log`, captured earlier) | 46 867 | ~11 700 |
| `dmesg` — the whole kernel ring, one command | 29 557 | ~7 400 |
| `ls -R /` bounded to 200 kB | ~200 000 (the transcript's own size: 203 165) | ~50 000 |
| **the hub's whole scrollback** (256 KiB) | 262 144 | ~65 500 |
| **one default read** (64 KiB) | 65 536 | ~16 400 |
| one window of text — 24 rows × 80 cols | 1 920 | ~480 |

So one boot fills a large slice of a context window, one `dmesg` is 7 k tokens, and a single `ls -R /`
**saturates the 256 KiB ring** — a reader that is even slightly behind is told `truncated` and has lost
the middle. The model's only defence today is to pass a small `max_bytes` and page by hand with the
cursor, which it cannot do meaningfully because it does not know where the interesting part is.

*Honest note on method:* the `ls -R` row is the transcript's own byte count (the flood saturated the
256 KiB ring). The per-command splits *after* it are contaminated — a saturated ring leaves a backlog
that keeps arriving and the next measurement counts it — so the audit must be repeated with a longer
quiet window (or by counting the guest's own bytes) before those splits are quoted. Every other row, and
the order of magnitude, is exact.

### 1.2 A byte stream is the wrong shape for a terminal

A tty is not a log file. It is a **window that is repainted**:

- **A full-screen program is one window, many repaints.** `top`, `vim`, `nano`, `dialog`, and every
  distro installer repaint the same 80×24 area with `ESC[H ESC[J` and redraw. The raw stream is
  therefore N× the window it draws. Observed in the audit on a real Alpine guest: the `top` frame on the
  wire is `ESC[H ESC[J` + 24 rows + `ESC[7m…ESC[m` — and that frame repeats every interval. A reader
  given the stream must reconstruct the screen itself, which no language model does reliably.
- **The alternate screen is invisible in the stream.** A TUI's screen replaces the shell's; a raw tail
  interleaves both and shows neither.
- **`\r` progress is noise.** `10%\r20%\r…` is one line on screen and dozens of "lines" in the stream.
- **Escapes are paid for.** A colour-using guest puts SGR sequences in every line; the model pays
  tokens for them and can misread them.
- **A serial console has no window size at all.** Measured on a real Alpine guest: `TERM=vt100`,
  `tty` = `/dev/ttyS0`, and `stty size` answers `stty: standard input` with **no dimensions**, while
  `tput cols`/`tput lines` are empty. Nothing negotiates a winsize over a serial line, so a TUI draws
  into whatever the guest guessed (or into nothing at all).

### 1.3 "Type a command, read its answer" costs two calls and a guess

`vm_console_write` sends `text` + optional `newline` (`lib.rs:897`) and returns only how many bytes were
written. The agent must then call `vm_console_read`, and if the guest has not answered yet, call it
again — there is no wait. Worse, `newline: true` appends **LF**, and a shell on a tty **submits on CR**
(the line discipline translates CR→NL with `ICRNL`; a bare LF is echoed but not executed). This was
verified live while building the built-in NTP server: a command typed into the Alpine shell with `\n`
was echoed and never run; the same command with `\r` ran. So the tool's own "send a line" is wrong for
the most common case — a shell — and right only for the few guests (a `getty`/login prompt, an
installer's menu) that accept LF.

### 1.4 The console is not cleared for the next session

The operator's requirement. Today:

| event | `ConsoleHub` | why |
|---|---|---|
| `stop` (agent or operator) | **reset** — ring + cursors dropped | `manager.rs:1837`, outside the running check |
| the machine exits / fails | **reset** | `manager.rs:999` |
| the *Reset* action (power cycle) | **reset** (it is `stop` + `start`) | `manager.rs:1894` |
| `remove` | reset via its `stop`, but **not explicitly** | `manager.rs:1968` — it forgets the network, not the console |
| **a guest-initiated `reboot`** | **nothing** | QEMU resets the guest and keeps running: no code path sees it |
| `start` | nothing (relies on `stop` having cleared) | `manager.rs:1428` |

So the one hole the operator named is real: after `reboot` (or `shutdown -r now`), the previous boot log
stays in the ring **and the new boot is appended to it**. A reader with a cursor sees only the new part,
but a *fresh* reader — the agent's next session, or the operator opening the pane — starts at
`cursor: 0` and replays **two boots concatenated**, with nothing to say where one ends. The pane is worse
still: the viewer's own `xterm.js` scrollback is never reset, so a pane left open across a restart draws
the new boot after the old one and the `\r\n[machine stopped]\r\n` notice
(`harness-httpd/src/vm.rs:1010`).

The guarantee the operator wants is:

> **A console session is one boot.** Nothing a reader asks for — a window, a tail, or the whole
> scrollback — may span two of them, and the operator's pane must not either.

---

## 2. What exists (so the change is additive)

| piece | where | today |
|---|---|---|
| the byte ring + a cursor per `(vm, session)` | `console.rs:39-179` | 256 KiB per machine; `read`, `read_at`, `forget`, `reset`, `held` |
| the socket link, read when asked | `console.rs:181+` | non-blocking; a machine nobody watches costs nothing |
| the manager's read/write | `manager.rs:1991`, `2042` | `console_read`, `console_read_at`, `console_write`, `console_attached` |
| the agent's tools | `lib.rs:883` (`read`), `897` (`write`) | `{vm, max_bytes}` → `{vm, data, cursor, truncated}`; `{vm, text, newline}` |
| the operator's API | `vm.rs:706` (GET), `735` (POST) | `?cursor=&max_bytes=`; `{status, cursor, data, truncated, attached}` |
| the relay | `vm.rs:1009-1021` | text frames = the guest's bytes; **binary** frame = the cursor (8 bytes LE); `[machine stopped]` on exit |
| the pane | `frontend/src/VmConsole.jsx` | `xterm.js`, first read `cursor: 0`, follows the answered cursor, disposed on unmount |
| the QMP control channel | `manager.rs:460`, `2382`, `2410` | **one-shot** per call: connect, `qmp_capabilities`, command, close (used for input injection and powerdown) |

Two constraints that decide the design:

- **The hub already parses nothing.** It is a byte ring; the human's terminal parses (xterm.js), the
  model does not. A grid in the hub is a *second* projection of the same bytes, not a replacement.
- **QEMU's QMP chardev takes one client at a time** (to be verified against this QEMU when the watcher
  is written). The harness's one-shot `inject` opens a connection per call, so an event watcher cannot
  simply open a second one on the same socket: they must share a connection, or the watcher gets its own
  `-qmp` (§5.3).

---

## 3. Goals and non-goals

**Goals**

1. A console read costs a **bounded, predictable** number of tokens, whatever the guest is doing.
2. A full-screen program is readable **as a screen** — the window, colours stripped, with its cursor.
3. The agent can wait for output **in one call** instead of polling with sleeps.
4. `vm_console_write` sends what a terminal actually accepts: CR for Enter, and named keys.
5. **A console session is one boot** (§1.4): reboot, stop, restart and remove all clear it, and every
   reader and viewer is told.
6. Nothing about the operator's terminal changes: same transport, same raw bytes, same view-only gate.

**Non-goals**

- No shell protocol, no prompt detection as a *requirement* (a guest may be a kernel console, a `getty`
  or an installer; §5 already refuses to pretend otherwise). `until` is a caller-supplied pattern, not a
  prompt oracle.
- No remote-execution API: the console stays a tty, and `vm_console_send` is still just bytes plus a
  wait.
- No change to the human viewer's wire format beyond the reset notice (§5.4).
- No persistence of console output across machines or to disk; the ring stays in memory and bounded.
- No attempt to fix the *guest's* winsize from the host beyond a documented best effort (§7).

---

## 4. The screen model

### 4.1 One parser per machine, fed the same bytes

`ConsoleHub` gains, per machine, a terminal grid beside the ring. Everything the link pumps is appended
to both:

```rust
/// One machine's console: the byte ring (for readers that want the stream), the rendered window (for
/// readers that want what a terminal shows), and the session it belongs to.
struct MachineConsole {
    ring: Ring,                 // unchanged: 256 KiB of raw bytes, cursor-addressed
    screen: Screen,             // new: rows x cols grid + a bounded rendered history
    generation: u64,            // new: bumped by every reset (5.2)
    notify: Arc<Notify>,        // new: woken on every append (6.1)
}
```

The grid is **not** a second source of truth about the bytes: it is a projection, produced by the one
component that already owns the stream. The operator's pane keeps parsing the raw bytes itself (xterm.js)
— the harness cannot and should not render for it.

### 4.2 The crate

**Recommendation: [`vt100`](https://docs.rs/vt100/latest/vt100/struct.Screen.html)** (`Parser::new(rows,
cols, scrollback)` → `Screen`), MIT, three light dependencies (`itoa`, `unicode-width`, `vte`). It gives
exactly the projections this spec needs, without writing a VT emulator:

| need | API |
|---|---|
| the window, plain text | `Screen::contents()` |
| the cursor | `Screen::cursor_position()` → `(row, col)` |
| a TUI vs a shell | `Screen::alternate_screen()` |
| a bounded rendered history | `Parser::new(rows, cols, scrollback)` + `set_scrollback` |
| wrapped-row truth | `Screen::row_wrapped(row)` |
| a diff, if we ever want one | `contents_diff(prev)`, `state_diff(prev)` |
| a resize | `Screen::set_size(rows, cols)` |

The alternative, `alacritty_terminal` (`Term<VoidListener>` + `vte::ansi::Processor`), is what a sibling
agent substrate uses for exactly this purpose — see [`fno-agents`' `screen.rs`](https://docs.rs/fno-agents/latest/src/fno_agents/screen.rs.html),
which documents that 0.26's tree is `vte` + `parking_lot`, `polling`, `rustix-openpty`,
`regex-automata` and a cfg-gated `windows-sys` — **no winit, no GUI** — and that it chose the richer
cell model deliberately. Its `snapshot()` (trimmed visible rows + cursor + OSC title/progress) is the
same shape proposed here. We prefer `vt100` for weight and because our reader wants **plain text**; we
revisit if tool output ever needs colour fidelity.

The third option — a hand-written VT parser — is rejected: `vte` is the parser both crates wrap, and a
termcap subset would be a permanent bug farm for no gain.

### 4.3 What the grid keeps

- **The visible window**: `rows × cols` (default **80×24**, configurable per deployment; see §7).
- **A rendered history**: enough rows to answer "the last 50 lines" honestly — proposed **1 000 rows**
  (~80 KB of cells per machine at 80 cols), separate from and much smaller than the byte ring.
- **Nothing else**: no colour retention beyond what the projection needs, no scrollback of the raw
  stream (the ring has that).

---

## 5. The lifecycle: a console session is one boot

### 5.1 The rule

**One boot, one session.** Every event that ends a boot — the harness stopping the machine, the machine
dying, a guest `reboot`, a removal — clears the console, and a `start` clears it again as the guarantee.
No reader may ever be handed bytes from two boots in one answer.

### 5.2 The `generation`

`ConsoleHub` keeps a **generation counter** per machine, starting at 1 and incremented by `reset`. It is
returned by every read and by the API:

```jsonc
{ "vm": "debian", "data": "…", "cursor": 1234, "generation": 3,
  "reset": true,      // your cursor belonged to generation 2: this is a new boot, from its beginning
  "dropped": false,   // you fell behind the ring (you were told, not silently skipped)
  "more": true }      // there is more waiting than this answer carries
```

- A reader's stored cursor carries its generation. On read, a mismatch means **reset**: the cursor is
  discarded, the answer starts at the new stream's beginning, and `reset: true` says so. (Today a stale
  cursor is silently clamped — `console.rs:64-68` — which is why a reader can miss that a new boot
  started.)
- The agent's `vm_console_read`/`vm_console_send` return `generation` and `reset`, so the model is told
  "this is a new boot" in the same answer that gives it the boot.

### 5.3 Detecting a guest reboot (the one missing signal)

QEMU resets the guest and keeps running, so nothing in the harness sees a `reboot` today. QEMU does emit
a QMP **`RESET`** event (and `SHUTDOWN`, `POWERDOWN`, `GUEST_PANICKED`). Two ways to hear it, and the
constraint that decides between them: **the QMP chardev serves one client at a time**, and `inject`
currently opens its own one-shot connection per keystroke (`manager.rs:2410`).

- **Option A (recommended): one persistent control task per machine.** The manager connects once after
  `qmp_capabilities`, owns the channel for the machine's life, and:
  - reads events in a loop: `RESET` → `console.reset` + generation bump; `SHUTDOWN`/`POWERDOWN` → record
    *"the guest powered off"* (today a clean `poweroff` is reported as a **failure**: *"the machine
    exited with exit status: 0"*), `GUEST_PANICKED` → a failure note that says so;
  - serves input injection over a small command channel, so the per-keystroke connect disappears.
  This is the tidier design and it removes a connect-per-key; it is a real refactor of `inject`'s callers
  and the display tools' tests.
- **Option B (cheap): a second QMP chardev for events.** QEMU accepts more than one `-qmp`; the manager
  adds one (argv golden in `argv.rs` + §3.2) and a watcher thread owns it exclusively while `inject`
  keeps its one-shot connection. Smaller, less tidy, one more socket per machine.

Rejected: sniffing a boot banner on the serial line (guest-specific, and it would miss a reboot of a
guest that does not print one before the agent looks).

### 5.4 Clearing the other readers

- **`start` resets** (idempotent), so a machine that was left running by `--vm-shutdown leave`, or whose
  ring survived some path that did not clear, still begins clean. `start` is the operator's "new usage
  session" boundary; the guarantee belongs there rather than in `stop` alone.
- **`remove` resets explicitly** after its `stop` (`manager.rs:1968`), so deleting a machine and creating
  a new one with the same id can never inherit the old ring.
- **The pane is reset, not just appended to.** When a viewer's generation differs from the one it last
  drew, the relay sends an **xterm full reset** plus a sentence, before any new output:

  ```
  \x1bc[console cleared: this machine started a new session]\r\n
  ```

  `ESC c` (RIS) clears xterm's screen *and its scrollback*, so an open pane stops showing the previous
  boot; the sentence tells the operator why. The relay's binary frame grows a generation alongside the
  cursor (or a second binary frame carries it) so a viewer that reconnects is told rather than guessing.
- **The "not writing to its console" sentence stays honest**: `held() == 0` after a clear means the new
  session has printed nothing yet, which is exactly what the pane already says.

### 5.5 The post-mortem question

Clearing on every boundary means a stopped machine's last words are gone from the console. That is
already today's behaviour for `stop`, and the machine's failure note plus its `qemu.log` carry the
reason. Two options, for the operator to choose:

1. **Keep today's semantics** (nothing survives a session) — simplest, and the guarantee is absolute.
2. **Keep one previous session in a bounded slot**: on reset, the *rendered tail* of the ending session
   (say the last 200 rows, ~16 KB) is moved to a `previous` slot, and `vm_console_read` gains
   `session: "current" | "previous"` (default `current`). The next session never inherits it, the agent's
   default is unaffected, and *"why did it die?"* still has an answer that is not a log file.

The slot is bounded by construction, per machine, and is dropped on `remove`. **Recommended: 2**, as a
later stage (§9), because it is the honest way to satisfy both halves of the requirement.

---

## 6. The tool surface

### 6.1 `vm_console_read` — extended

```jsonc
{
  "vm": "debian",
  "mode": "auto",       // auto | screen | history | raw   (default: auto)
  "lines": 50,          // history: how many rendered lines (default 50, max 500)
  "max_bytes": 65536,   // raw only (unchanged meaning)
  "cursor": 1234,       // raw only: an explicit position (unchanged)
  "ansi": "strip",      // strip | keep   (default strip; keep is a debugging aid)
  "collapse": true,     // fold runs of identical lines ("… x12") and CR-overwritten progress
  "wait_ms": 15000,     // wait for output/until, up to this (default 0: answer now)
  "until": "# $"        // return as soon as this (plain-text) pattern appears
}
```

- **`auto`** (the new default): `screen` when the guest is on the **alternate screen** (a TUI is
  drawing), else `history`. This is the "behave like a terminal with a window" default: a full-screen
  program reads as its window; a shell or a boot log reads as a bounded tail.
- **`screen`** returns the window: `text` (plain, `rows × cols` at most), `cursor`, `alternate`, `title`
  (the OSC window title, which is how a build shows its progress), `rows`, `cols`. **Position-independent**:
  like `tmux capture-pane`, it is the *current* state, not "since your cursor".
- **`history`** returns the last `lines` **rendered** rows (plain text, wrapped lines joined, CR
  progress collapsed). Bounded tokens by construction.
- **`raw`** is today's behaviour, unchanged (`data`, `cursor`, `dropped`/`more`), for scripts and for a
  caller that wants the stream.
- The answer always carries `generation` and `reset` (§5.2), and a truncation note **inside the text**
  when anything was cut (`[console: showing the last 50 of 812 lines]`), because the model reads the
  text, not the JSON envelope.

`until` matches the **rendered** text (screen or history), so a pattern like `login:` or `# ` works with
escapes interleaved. `wait_ms` is how a caller stops polling: the hub is woken on append (a `Notify` on
`MachineConsole`), the tool awaits it with a timeout, and returns whatever arrived plus `matched`.

### 6.2 `vm_console_send` — new

The common interaction as one call: write, then wait for the answer.

```jsonc
{
  "vm": "debian",
  "text": "ip -4 addr show eth0",
  "enter": "cr",        // cr (default) | lf | none
  "keys": ["ctrl+c"],   // optional named keys, before/after the text (7.2)
  "wait_ms": 15000,
  "until": "# ",
  "mode": "auto",       // how to read the answer (6.1)
  "lines": 50
}
```

Returns the write count **and** the read in the same envelope as `vm_console_read`. This is the call
that replaces "write, then read, then read again, then sleep".

### 6.3 `vm_console_write` — fixed

`newline: bool` becomes **`enter: "cr" | "lf" | "none"`**:

- **`cr`** is the Enter a tty submits on (`ICRNL`) and the default when the caller asks for a line — the
  measured defect of §1.3 disappears.
- **`lf`** stays available for the guests that want it (a `getty` that takes LF, an installer menu that
  documents LF).
- **`none`** writes the text as typed.
- `newline: true` is accepted for compatibility and means **`enter: "cr"`** — a behaviour change, called
  out in the tool description and in the release notes, because the old meaning ("append LF") is the one
  that silently did nothing on a shell.
- `keys` accepts the names the display tools already use (`ctrl+c`, `up`, `tab`, `f12`, …) so an agent
  driving an installer's menu does not have to inline raw control bytes, which models emit unreliably.

### 6.4 Tool budget

The agent's machine tools are **twelve** and deliberately so (`harness_qemu::VM_TOOL_NAMES`). This spec
adds **one** (`vm_console_send` → thirteen) and extends two. Considered and rejected: a separate
`vm_console_screen` (it is `mode: screen`) and a separate `vm_console_wait` (it is `wait_ms`/`until` on
read/send) — each would be a tool the model must learn for something an argument already says.

---

## 7. Smaller decisions

### 7.1 The window size

The grid's size is **ours** (default 80×24; a deployment may prefer 120×40 for a more useful window).
The **guest's** winsize is a separate, best-effort matter, because a serial line negotiates nothing
(§1.2):

- `vm_console_resize(vm, rows, cols)` (or a `rows`/`cols` pair on write): sets the grid, and *tries* to
  tell the guest, in this order: `stty rows R cols C` if a shell is at the prompt; otherwise the xterm
  sequence `ESC[8;R;Ct`, which `resize(1)` and some shells honour. The tool's answer says which one was
  used, and says *"the grid is R×C; the guest's own size is unchanged"* when neither worked.
- The spec makes no promise here: a kernel console has no size, and a guest with no shell cannot be told.

### 7.2 Named keys

Reuse the vocabulary `harness-vm-display` already owns (`keys` module: `ctrl+shift+t`, the shifted set,
the keypad) rather than inventing a second one. A serial console takes the *bytes* a terminal sends
(`0x03` for `Ctrl+C`, `ESC[A` for Up), which is what the display tools' position tables already produce.

### 7.3 Truncation: `dropped` vs `more`

Today's `truncated` conflates two different things (`console.rs:72-74`): *you fell behind the ring* and
*there is more than you asked for*. Split them in the API (both are already computed) so a caller can
tell "I lost the middle" from "call again with the cursor". `raw`'s text also gains the note the rest of
the harness uses (`[console: N bytes dropped at the start; cursor=…]`).

### 7.4 Retention

Per **running** machine: 256 KiB ring (unchanged) + 1 000 rendered rows (~80 KB) + the previous-session
tail if 5.5(2) is adopted (~16 KB). Everything is dropped on `remove`.

---

## 8. Test plan

**The grid (`console.rs` unit tests, fed bytes directly — no QEMU):**

- escapes are **interpreted, not echoed**: `ESC[1;1H`, `ESC[2K`, `ESC[7m…ESC[m` produce the rendered
  rows and never appear in the text (the same assertion `fno-agents` makes);
- a sequence **split across two appends** is buffered, not lost (the parser's own guarantee, pinned by
  us);
- **CR progress** collapses: `p 10%\rp 20%\rp 100%\n` is one line;
- the **alternate screen**: `ESC[?1049h` + a TUI frame → `mode: auto` answers the TUI's screen, and
  leaving it restores the primary;
- **wrap** and `row_wrapped` (a 200-column line at 80 columns is 3 rows and reads as one logical line in
  `history`);
- a **resize** clamps and reflows (0 → 1);
- `history` is bounded: 1 000 rows retained, the last 50 returned, with the "showing the last N of M"
  note;
- `raw` is byte-for-byte today's behaviour (cursor, `dropped`, `more`).

**The lifecycle (`console.rs` + `manager.rs`):**

- `reset` bumps the **generation**, drops every cursor, and the next read starts at the new stream's
  beginning with `reset: true`;
- `start` on a machine with a stale ring begins clean (the guarantee, independent of `stop`);
- `remove` forgets the console, so a same-id recreate starts clean;
- a **QMP `RESET`** clears it: driven by a stub QMP (the repo already stubs QEMU and `qemu-img` for these
  tests) that emits the event on demand — this is the test the operator's requirement is *about*;
- a clean `poweroff` is reported as *"the guest powered off"*, not as an exit-0 failure;
- `previous` (if 5.5(2)) survives one reset and is dropped on the next.

**The tools (`harness-qemu-tools`):**

- `mode` defaults and bounds: `auto` picks `screen` on the alternate screen and `history` otherwise;
  `lines` is clamped; `history` on an empty console is an empty string, not an error;
- `enter: "cr"` **runs a shell command where `lf` does not** — a scripted tty (a socketpair and a toy
  line discipline) proves the defect and its fix;
- `keys: ["ctrl+c"]` reaches the guest as `0x03`;
- `until` matches the rendered text, and `wait_ms` returns early on a match, late on a timeout, and
  immediately when there is nothing to wait for;
- `send` writes and reads in one call, and reports `matched`/`timed_out` honestly;
- truncation notes appear **inside** the text.

**HTTP and the pane:**

- the API's new query parameters (`mode`, `lines`, `until`, `wait_ms`, `session`) and the answer's
  `generation`/`reset`;
- the relay sends `ESC c` + the sentence on a generation change, and the pane's terminal is cleared
  (`frontend/tests/VmConsole.test.jsx`, xterm mocked): a pane left open across a restart shows the new
  boot **only**;
- the view-only gate is unchanged (the reset notice is output, not input).

**Live** (`temp/vm-console-audit.sh`, already written, plus a reboot step):

- a real Alpine guest: `dmesg` (29.5 kB measured), `ls -R /` (the ring saturating), `top` for six frames
  with the drain-until-quiet loop, `vi`/`less` on the alternate screen — read in each mode, with the
  byte/token table before and after in the report;
- **a guest `reboot`**: the next read answers `reset: true` with only the new boot, and an open pane is
  cleared;
- an Ubuntu installer's TUI read as a window, driven with `keys`;
- a `stty size` check before/after a resize to prove §7.1's honesty.

---

## 9. Rollout

*(Landed: 1, 2 and 3, in that order, in one change. 4 is not implemented — §10.5/§10.6 are the
operator's calls. See §12 for the deviations.)*

The three halves are independent; the recommended order puts the flooding fix and the lifecycle first
because they are what the operator asked for.

1. **The screen model and the read modes** (§4, §6.1): `vt100` in `ConsoleHub`, `mode`/`lines`/`ansi`/
   `collapse` with `auto` as the default, the truncation notes, `dropped`/`more`. This is the token fix;
   no tool is added.
2. **The lifecycle** (§5): the generation, `start`/`remove` resets, the QMP watcher (Option A or B), the
   pane's reset. Small, and it closes the hole the operator named.
3. **The write fixes and `send`** (§6.2-6.3): `enter`, `keys`, `vm_console_send` (+1 tool),
   `wait_ms`/`until`.
4. **Polish** (§5.5, §7): the previous-session slot, `vm_console_resize`, colour on request.

Each stage keeps `specs/qemu-vms-specs.md` §5 true as it lands (amend that section from this document),
adds its rows to `docs/regression-coverage.md`, and updates `docs/testing.md`'s counts.

---

## 10. Open questions

1. **`vt100` or `alacritty_terminal`?** *Resolved: `vt100`.* Revisit only if tool output ever needs
   colour or the richer cell model.
2. **Should the pane and the grid share a parser?** No: the pane's parser is xterm.js in the browser and
   must stay (it is the human's terminal). The harness parses for the *agent*. Two projections of one
   stream is the honest architecture, and it is what §4.1 says.
3. **Auto vs explicit default.** *Resolved: `auto` is the default*, and the answer says which mode it
   resolved to (`mode`), so a caller that wanted the other one can retry without guessing.
4. **Does `until` belong on `read`, or is a prompt heuristic worth having?** *Resolved: `until` only* —
   on `read` and on `send`, caller-supplied. No heuristic was added, and the tools say why: the rendered
   text still holds what came before the write, so a pattern the *answer* carries is the one to give.
5. **Previous-session slot: keep it?** **Open, not implemented.** It is ~16 KB per running machine and
   answers the post-mortem question the clear creates. The operator's call (§5.5(2)).
6. **Default window size.** **Implemented as 80×24** (`ConsoleHub::with_size` takes another size, and a
   manager could take it from settings), but no deployment flag exists yet: 120×40 costs nothing and
   shows more, and it is a one-line change when somebody wants it.
7. **Should a *stopped* machine's console be readable at all?** **No**, and that is now deliberate: a
   console session is one boot (§5.1). If the previous-session slot is adopted, the answer becomes "yes,
   as `session: previous`" — a nicer story for the operator's *"why did it die"*.

---

## 11. Acceptance criteria

1. One `dmesg`-sized flood (29.5 kB) read with the default arguments costs **≤ ~600 tokens** (a bounded
   history) where it costs ~7 400 today; a `screen` read is `≤ rows × cols` characters by construction.
2. `ls -R /` saturating the ring cannot flood a reader: the answer is a window or a tail plus a note, and
   `dropped`/`more` say exactly what happened.
3. A full-screen program (`top`, an installer's menu) is readable **as its window**, with its cursor and
   its alternate-screen state, with no escape bytes in the text.
4. "Type a command, read its answer" is **one tool call** (`vm_console_send`), and it works on a shell —
   which means CR, not LF (§1.3).
5. **A console session is one boot**: after `reboot`, `stop`/`start`, or `remove`, no reader and no pane
   sees a single byte of the previous session, and every read says which generation it is (the
   operator's requirement, §5).
6. The operator's terminal is unchanged except that it is **cleared and told** when a session ends —
   same transport, same bytes, same view-only gate.
7. `cargo test --workspace` and the frontend suite cover all of it (the grid, the lifecycle, the tools,
   the HTTP answers, the pane's reset), with the live audit above as the operator-facing evidence.

**Where each of these is pinned:** §13.

---

## 12. What was implemented, and where it differs

The proposal above is kept as written; this is what the code does. Numbered by the section it amends.

1. **§4 — the grid.** `vt100` (0.16, MIT: `itoa`, `unicode-width`, `vte`) in `ConsoleHub`, one parser
   per machine, fed the same bytes as the ring, 80×24 with 1 000 rendered rows. `history` is read one
   window at a time from the live screen upwards (`vt100` shows a window, not the whole buffer), which
   is bounded by the parser's own retention rather than by what the guest printed. The OSC **title** is
   kept through `vt100`'s callbacks.
2. **§5.3 — a second QMP monitor (Option B), not a shared connection (Option A).** The machine gets
   `-qmp unix:/tmp/qmp-events.sock` beside the control one (`argv.rs`, with the golden updated), and one
   watcher thread owns it for the machine's life: `RESET` → the console is cleared and the generation
   bumped, `SHUTDOWN`/`POWERDOWN` → *the guest powered off*, `GUEST_PANICKED` → a failure note. The
   input path (`inject`, one connection per burst) and `qmp_powerdown` are untouched, which is why this
   option was chosen: the alternative rewrote the keystroke path and its tests for the same signal.
   The watcher ignores an event whose session is no longer the console's (a newer `start` owns it) and
   ends when QEMU does.
3. **§5.3 — a clean `poweroff` is `stopped`, not `failed`.** With the guest's own shutdown recorded,
   `status_of` no longer turns an exit-0 into *"the machine exited with exit status: 0"*; the sentence
   goes to the log, and the status is what it is — a stopped machine.
4. **§6.1 — `ansi` and the API's `mode`.** For the **tool**, `raw` defaults to `strip` (the agent reads
   text; the escapes are tokens that say nothing) and `ansi: keep` is the stream byte-for-byte. For the
   **API and the relay**, the default is the opposite — `keep` — because those bytes are the operator's
   terminal's (`xterm.js` parses them) and `ansi=strip` is there for an API caller that wants the text.
   The API's **mode** default also stays `raw` rather than following the tool's `auto`: the pane's
   polling fallback reads that route with a cursor, and a rendered answer there would neither carry the
   guest's bytes nor advance the stream — it would repeat the same tail for ever. `mode=screen|history`
   is opt-in on the API, which is how a script asks for what the agent sees.
5. **§6.1 — `wait_ms` and `until`.** `vm_console_read` with `wait_ms` returns on the **first** output
   (§6.1 as written). `vm_console_send` defaults to a **settle**: after output arrives, it waits until
   nothing new has arrived for 700 ms, because "the echo arrived" is not an answer to a command. A raw
   wait accumulates the bytes since the call began (capped by `max_bytes`), so `until` can match a
   pattern that spans chunks. `until` without `wait_ms` is refused rather than silently checked once.
6. **§6.2/§6.3 — the defaults.** `vm_console_write` writes the text as it comes (`enter` defaults to
   `none`: it is typing), and `vm_console_send` ends the line with CR. `newline: true` means **CR** in
   both, which is the behaviour change §6.3 calls out.
7. **§7.2 — named keys are the bytes a terminal sends**, not QEMU qcodes: `keys::tty_bytes` in
   `harness-vm-display` (a serial console has no keymap). `ctrl+c` is `0x03`, `up` is `ESC [ A`,
   `shift+tab` is `ESC [ Z`, `backspace` is DEL (`0x7f`) with `ctrl+h` for `0x08`. A modifier a line
   cannot carry is refused by name.
8. **§5.4 — the pane.** The relay sends the **text** `ESC c` + the sentence on a generation change, so
   the wire format is unchanged (8-byte cursor frames, text frames otherwise) and no frontend code
   changed; `frontend/tests/VmConsole.test.jsx` pins that xterm clears and shows the sentence. The one
   residual: a viewer that *falls back to polling* with a stale cursor after a reboot is clamped to the
   new stream's end (the session cursor path is told instead — `reset: true` — which is what the agent
   and a re-opened pane use).
9. **A bug found on the way.** `ConsoleLink::write` put the console socket into **blocking** mode
   (correct for a write) and the read that followed inherited it, so a read blocked until the guest
   happened to type — `serial_in_use`, the tools and the relay's tick all wait on that read. Reads now
   put the socket back into non-blocking mode, pinned by
   `console::tests::a_read_after_a_write_does_not_wait_for_the_guest`.
10. **A second bug found on the way, in the keyboard's path.** The events monitor showed that QEMU
    puts an event (`RTC_CHANGE`, `RESET`) **between a command and its reply** even on the same monitor.
    `inject` read exactly one line after `input-send-event` and looked for `error` in it, so an event
    ahead of the reply made a **refused keystroke look successful** — a key the operator pressed and the
    guest never saw. It now reads until a `return` or an `error`
    (`manager::tests::an_event_ahead_of_the_reply_does_not_hide_a_refused_keystroke`).
11. **§7.3/§7.4 — the notes and the retention.** The notes go inside the text. For **`raw`** they are
    there only when the caller asks (`notes` on the request), because those bytes may be a stream a
    terminal parses — the pane's, a script's; a **rendered** answer's own note (`showing the last 50 of
    812`) is always in its text, because there is nothing else to parse. `truncated` stays in the JSON
    beside the new `dropped`/`more` so nothing that read it breaks. Retention is the ring (256 KiB)
    plus the grid's 1 000 rows; the previous-session slot does not exist.

## 13. Evidence — which test pins which claim

| claim | test |
|---|---|
| escapes are interpreted, not echoed (§8) | `console::tests::escapes_are_interpreted_and_never_echoed` |
| a sequence split across appends | same test, second half |
| CR progress is one line | `console::tests::carriage_return_progress_collapses_by_itself` |
| the alternate screen, and `auto` following it | `console::tests::a_tui_reads_as_its_window_and_leaving_it_restores_the_primary` |
| a wrapped line is one logical line | `console::tests::a_wrapped_line_is_one_logical_line_in_history` |
| `history` is bounded, with the note | `console::tests::history_is_bounded_and_says_what_it_left_out` |
| folding, and that two lines are not folded | `console::tests::identical_lines_are_folded_but_two_of_them_are_not` |
| `raw` byte-for-byte, `strip` its text | `console::tests::a_raw_read_is_the_bytes_and_strip_gives_its_text` |
| `dropped` vs `more`, and the notes | `console::tests::the_text_of_a_raw_read_says_what_was_dropped_and_what_is_waiting` |
| a clear is a new generation, told once | `console::tests::a_new_boot_is_a_new_generation_and_the_reader_is_told` |
| a rendered read does not consume the stream | `console::tests::a_rendered_read_does_not_consume_the_stream` |
| a read after a write does not wait | `console::tests::a_read_after_a_write_does_not_wait_for_the_guest` |
| `start` clears the console (the guarantee) | `manager::tests::a_start_begins_a_new_console_session` |
| a **guest reboot** clears it (QMP `RESET`) | `manager::tests::a_guest_reboot_clears_the_console` |
| a clean poweroff is not a failure | `manager::tests::a_clean_poweroff_is_a_guest_that_powered_off_and_not_a_failure` |
| `remove` forgets the console, keeps the session | `manager::tests::removing_a_machine_forgets_its_console_and_keeps_the_session_it_was` |
| CR runs a line, LF does not, `send` answers in one call | `manager::tests::a_send_runs_a_line_writes_it_with_cr_and_answers_in_one_call` |
| the second events monitor is in the argv | `argv::tests::an_installed_machine_boots_its_disk_with_nothing_else_attached` |
| the serial vocabulary | `harness-vm-display` `keys::tests::a_serial_console_gets_the_bytes_a_terminal_sends` |
| the tools: modes, a flood bounded, `keys`, `enter`, the session | `harness-qemu-tools` `tests::the_console_tools_answer_a_window_a_tail_or_the_stream` |
| the API's modes/`until`/`wait_ms`, and the pane's reset notice | `harness-httpd` `tests::the_console_api_answers_a_tail_and_the_pane_is_cleared_for_a_new_session` |
| the pane clears on `ESC c` | `frontend/tests/VmConsole.test.jsx` “is cleared and told when the machine starts a new console session” |
| an event ahead of a QMP reply does not hide a refused key | `manager::tests::an_event_ahead_of_the_reply_does_not_hide_a_refused_keystroke` |

**Live, against a real guest** (`temp/vm-console-live.py`, `temp/vm-reboot-live.py`,
`temp/vm-console-flood-live.py`: their own server, database and port, driving the HTTP API; Alpine
`virt` 3.21 under KVM):

- the machine's runtime `/tmp` holds `console.sock`, **`qmp-events.sock`**, `qmp.sock` and `vnc.sock`:
  a real QEMU accepts the second `-qmp` monitor, and the watcher owns it (connecting to it from the
  outside gets no greeting);
- a guest's own `reboot`, typed on the console, arrives on the monitor as
  `{"event": "RESET", "data": {"guest": true, "reason": "guest-reset"}}` — **twice**, which is why the
  watcher acts once and then treats the session as no longer its own;
- after that reboot the console answered `generation 2 -> 3`, `reset: true`, **nothing of the previous
  boot** (`REBOOT-MARKER-42` and the old shell's `LIVE-SHELL-22` both gone), and `total_lines: 3` — the
  new session, from its own boot;
- a `dmesg` read with the defaults came back as a bounded tail (27 rendered lines, no escape bytes in
  it), and `until: "login:"` with `wait_ms` matched on the new session;
- one honest limit of *this* guest: busybox `top` and `vi` do **not** use the alternate screen
  (`ESC[?1049h` never appears), so `mode: auto` correctly answered `history` for them; the
  alternate-screen decision is pinned by `console::tests::a_tui_reads_as_its_window_and_leaving_it_restores_the_primary`,
  and `mode: screen` read the live `top` window explicitly.
