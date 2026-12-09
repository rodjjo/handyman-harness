//! Persistent PTY command-wrapping + output parsing (spec §4.2 / §5.1).
//!
//! The one-shot `bash` tool runs each command in a fresh `bash -c` subshell. The
//! **persistent PTY** modality instead keeps one shell alive across calls so `cd`
//! and exported variables survive between calls. To turn one agent's commands into
//! reliable `(output, exit_code)` pairs over a streamy terminal, the protocol wraps
//! every command in single-line delimiter sentinels before writing it to the PTY
//! master, and the reader extracts the in-between text + trailing digits.
//!
//! This module implements *only* that wrap/parse logic — the parts that are pure and
//! unit-testable without a real PTY ([`wrap_command`], [`escape_for_eval`],
//! [`parse_pty_output`]). The platform PTY allocation, `stty -echo`, scrollback
//! polling, and the shell-death reset marker (spec §4.2 / §5.1) are layered on later
//! ([`crate`]'s Part II); they reuse these helpers once allocated.

/// START delimiter, printed on its own line before a command (spec §4.2). Chosen to
/// be distinctive so it never appears inside ordinary command output.
pub const START_SENTINEL: &str = "__hb_cmd_start__";

/// END delimiter, printed immediately before the command's exit status (spec §4.2).
pub const END_SENTINEL: &str = "__hb_cmd_end__";

/// Wrap `command` for execution inside a persistent PTY (spec §4.2).
///
/// Emits exactly the envelope the reader scans for:
///
/// ```text
/// printf '%s\n' START; eval -- ESCAPED; __status=$?; printf '%s%s\n' END "$__status"
/// ```
///
/// The command is single-quote escaped (`escape_for_eval`) so `eval` runs it verbatim
/// and a shell metacharacter inside it cannot break out of the envelope. `\n` is a real
/// newline in the emitted string, matching the shell `printf`.
pub fn wrap_command(command: &str) -> String {
    format!(
        "printf '%s\\n' {start}; eval -- {escaped}; __status=$?; printf '%s%s\\n' {end} \"$__status\"",
        start = START_SENTINEL,
        end = END_SENTINEL,
        escaped = escape_for_eval(command),
    )
}

/// Single-quote `command` so it survives `eval -- <escaped>` verbatim.
///
/// Wraps the whole command in single quotes and replaces every embedded `'` with the
/// `'\''` idiom (close, escaped quote, reopen), which is the POSIX-correct way to
/// embed a single quote in a single-quoted string.
pub fn escape_for_eval(command: &str) -> String {
    let mut out = String::with_capacity(command.len() + 2);
    out.push('\'');
    for c in command.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Parse one raw PTY scrollback read into `(command_output, exit_code)`.
///
/// Per spec §4.2 the caller discards everything before the START delimiter, takes the
/// text between the sentinels as the command output, and parses the digits following
/// END as the exit status. The wrapper emits `printf '%s\n' START`, so exactly one
/// newline follows START and is not part of the output; and `printf '%s%s\n' END
/// "$__status"`, so the digits immediately follow END.
///
/// Returns [`None`] when a complete envelope has not been captured yet — i.e. the
/// command has not finished — so the caller keeps polling the terminal. The most
/// recent complete envelope is returned, which is what a stream reader wants as it
/// appends new scrollback between polls.
pub fn parse_pty_output(scrollback: &str, start: &str, end: &str) -> Option<(String, i32)> {
    let start_idx = scrollback.rfind(start)?;
    // The wrapper emits `printf '%s\n' START`, so a newline follows START.
    let out_start = start_idx + start.len() + 1;
    if out_start >= scrollback.len() {
        return None; // START present but no room left for output + END yet
    }
    let rest = &scrollback[out_start..];
    let end_rel = rest.rfind(end)?;
    let end_idx = out_start + end_rel;
    let output = scrollback[out_start..end_idx].to_string();
    parse_exit_code(&scrollback[end_idx + end.len()..]).map(|code| (output, code))
}

/// Parse the leading decimal digits of a captured exit status (spec §4.2). Returns
/// [`None`] when no digit follows END yet (the status has not been printed).
fn parse_exit_code(after_end: &str) -> Option<i32> {
    let digits: String = after_end.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_command_emits_the_spec_envelope() {
        assert_eq!(
            wrap_command("echo hi"),
            format!(
                "printf '%s\\n' {s}; eval -- 'echo hi'; __status=$?; printf '%s%s\\n' {e} \"$__status\"",
                s = START_SENTINEL,
                e = END_SENTINEL,
            ),
        );
    }

    #[test]
    fn escape_for_eval_wraps_embedded_single_quotes() {
        // No embedded quote: the command is simply wrapped in single quotes.
        assert_eq!(escape_for_eval("ls -la"), "'ls -la'");

        // The whole command is wrapped in single quotes, and each embedded single quote
        // becomes the `'\''` idiom (close quote, escaped quote, reopen quote). Stripping
        // the outer quotes and turning `'\''` back into `'` recovers the input verbatim.
        let escaped = escape_for_eval("echo 'hi'");
        assert!(escaped.starts_with('\'') && escaped.ends_with('\''), "wrapped in single quotes: {escaped:?}");
        // Pin the exact output bytes so a future edit cannot silently change the idiom,
        // and confirm the round-trip is identity.
        assert_eq!(escaped.as_bytes(), &[39u8, 101, 99, 104, 111, 32, 39, 92, 39, 39, 104, 105, 39, 92, 39, 39, 39]);
        let inner = &escaped[1..escaped.len() - 1];
        assert_eq!(inner.replace("'\\''", "'"), "echo 'hi'", "round-trips back to the input verbatim");
    }

    #[test]
    fn matches_counts_non_overlapping_escapes() {
        // Build the escaped string from bytes so this isolates `str::matches` from the
        // escape implementation: two `'\''` idioms must both count.
        let s = String::from_utf8([39u8, 101, 99, 104, 111, 32, 39, 92, 39, 39, 104, 105, 39, 92, 39, 39, 39].to_vec()).unwrap();
        assert_eq!(s.matches("'\\''").count(), 2, "non-overlapping escapes both count");
    }

    #[test]
    fn escape_then_wrap_survives_a_shell_metacharacter() {
        // A `;` inside the command must not be able to terminate the wrapped line.
        let wrapped = wrap_command("echo a; echo b");
        assert_eq!(
            wrapped,
            format!(
                "printf '%s\\n' {s}; eval -- 'echo a; echo b'; __status=$?; printf '%s%s\\n' {e} \"$__status\"",
                s = START_SENTINEL,
                e = END_SENTINEL,
            ),
        );
    }

    #[test]
    fn parse_crafted_scrollback_extracts_output_and_exit_code() {
        // garbage + START + "\n" + "output\n" + END + "7"  ->  ("output\n", 7).
        let scrollback = format!("garbage{START_SENTINEL}\noutput\n{END_SENTINEL}7");
        let (output, code) = parse_pty_output(&scrollback, START_SENTINEL, END_SENTINEL).expect("complete envelope");
        assert_eq!(output, "output\n", "text between the sentinels is the output");
        assert_eq!(code, 7, "the digits after END are the exit status");
    }

    #[test]
    fn parse_includes_trailing_newline_from_real_printf() {
        // The real wrapper adds a trailing newline after the status; leading digits win.
        let scrollback = format!("{START_SENTINEL}\nhello world\n{END_SENTINEL}0\n");
        assert_eq!(parse_pty_output(&scrollback, START_SENTINEL, END_SENTINEL), Some(("hello world\n".to_string(), 0)));
    }

    #[test]
    fn parse_returns_none_when_start_absent() {
        assert!(parse_pty_output("nothing interesting here", START_SENTINEL, END_SENTINEL).is_none());
    }

    #[test]
    fn parse_returns_none_when_envelope_incomplete() {
        // START seen, output started, but no END yet: the command has not finished.
        let scrollback = format!("garbage{START_SENTINEL}\npartial output with no end sentinel");
        assert!(parse_pty_output(&scrollback, START_SENTINEL, END_SENTINEL).is_none(), "keep polling until END arrives");
    }

    #[test]
    fn parse_returns_none_when_end_has_no_status_yet() {
        // END seen but no digits after it (status not printed yet): treat as incomplete.
        let scrollback = format!("{START_SENTINEL}\noutput{END_SENTINEL}");
        assert!(parse_pty_output(&scrollback, START_SENTINEL, END_SENTINEL).is_none());
    }

    #[test]
    fn parse_returns_most_recent_complete_envelope() {
        // Two complete commands in the scrollback; the reader returns the latest.
        let scrollback = format!("{START_SENTINEL}\nout one\n{END_SENTINEL}1{START_SENTINEL}\nout two\n{END_SENTINEL}0");
        assert_eq!(parse_pty_output(&scrollback, START_SENTINEL, END_SENTINEL), Some(("out two\n".to_string(), 0)));
    }
}
