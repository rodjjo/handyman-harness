//! The per-job output buffer: a chronologically multiplexed stdout/stderr stream with
//! a single-consumer cursor, a bounded unread window, and a disk spill of the whole
//! stream (spec §3.2 / §8.2).
//!
//! Two readers are always kept:
//!
//! - the **unread window** the model consumes through `job_output` — bounded, so a
//!   runaway command can never grow the harness's memory, with the oldest bytes
//!   dropped (and flagged `[output truncated; full output: …]`) when it overflows;
//! - the **UI tail** — the most recent bytes regardless of the cursor, so the browser
//!   can show what a job is doing without stealing the model's unread chunk.
//!
//! Every byte, in both cases, also goes to the spill file, so truncation never loses
//! data: the model is told where the whole stream is.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// How many unread bytes a job retains in memory before dropping the oldest
/// (spec §3.2.4 suggests a 512 KB bound).
pub const DEFAULT_MEMORY_CAP_BYTES: usize = 512 * 1024;

/// How many recent bytes the UI tail keeps.
pub const UI_TAIL_BYTES: usize = 8 * 1024;

/// The environment variable that redirects spill files (tests use it; the app points
/// it at the project scratch directory).
pub const SPILL_DIR_ENV: &str = "HARNESS_JOBS_SPILL_DIR";

/// Where a job's full stream is written.
#[derive(Debug, Clone)]
pub struct SpillDir {
    dir: PathBuf,
}

impl SpillDir {
    /// The configured spill directory, or the system temp directory.
    pub fn resolve() -> Self {
        let dir = std::env::var_os(SPILL_DIR_ENV)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(std::env::temp_dir);
        SpillDir { dir }
    }

    /// A spill directory rooted at `dir` (tests).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        SpillDir { dir: dir.into() }
    }

    /// The directory itself.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The spill file for one job. The process id keeps concurrent harness runs from
    /// colliding on the same job id.
    fn file_for(&self, job_id: &str) -> PathBuf {
        self.dir.join(format!("harness-jobs-{}-{job_id}.log", std::process::id()))
    }
}

/// One incremental read: the bytes appended since the previous read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk {
    /// The new bytes (lossy-decoded), empty when nothing was appended.
    pub text: String,
    /// Whether bytes were dropped from the unread window before this chunk, so the
    /// caller can append the truncation marker.
    pub truncated: bool,
    /// The spill file holding the complete stream, when one exists.
    pub spill_path: Option<String>,
    /// How many bytes this chunk carries.
    pub bytes: usize,
}

impl OutputChunk {
    /// Whether this read produced no output at all.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// The output stream of one job.
pub(crate) struct Output {
    /// Unread bytes retained in memory (bounded by `cap`).
    unread: Vec<u8>,
    /// Whether bytes were dropped from the front of `unread`.
    dropped: bool,
    /// The most recent bytes, for the UI (independent of the read cursor).
    tail: Vec<u8>,
    /// The complete stream.
    spill_path: PathBuf,
    spill: Option<std::fs::File>,
    cap: usize,
}

impl Output {
    /// Open a job's output stream, creating its spill file.
    pub(crate) fn open(spill: &SpillDir, job_id: &str, cap: usize) -> Self {
        let spill_path = spill.file_for(job_id);
        let file = std::fs::File::create(&spill_path).ok();
        Output { unread: Vec::new(), dropped: false, tail: Vec::new(), spill_path, spill: file, cap }
    }

    /// Append bytes as they arrive (called from the stdout/stderr reader tasks, so the
    /// order here is the order the harness observed them — the chronological
    /// interleave of the two streams).
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(file) = self.spill.as_mut() {
            let _ = file.write_all(bytes);
            let _ = file.flush();
        }
        self.unread.extend_from_slice(bytes);
        if self.unread.len() > self.cap {
            // Drop the oldest bytes of the unread window; the spill keeps them.
            let excess = self.unread.len() - self.cap;
            self.unread.drain(..excess);
            self.dropped = true;
        }
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > UI_TAIL_BYTES {
            let excess = self.tail.len() - UI_TAIL_BYTES;
            self.tail.drain(..excess);
        }
    }

    /// Take everything appended since the previous read, advancing the cursor.
    pub(crate) fn take_unread(&mut self) -> OutputChunk {
        let bytes = std::mem::take(&mut self.unread);
        let truncated = std::mem::take(&mut self.dropped);
        OutputChunk {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
            spill_path: if truncated || !bytes.is_empty() { Some(self.spill_path.to_string_lossy().into_owned()) } else { None },
            bytes: bytes.len(),
        }
    }

    /// The recent output, for the UI (never advances the model's cursor).
    pub(crate) fn tail_text(&self) -> String {
        String::from_utf8_lossy(&self.tail).into_owned()
    }

    /// The complete stream's location.
    pub(crate) fn spill_path(&self) -> &Path {
        &self.spill_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> SpillDir {
        let dir = std::env::temp_dir().join(format!("harness-jobs-out-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        SpillDir::at(dir)
    }

    #[test]
    fn reads_are_incremental_and_advance_the_cursor() {
        let spill = scratch("incremental");
        let mut out = Output::open(&spill, "bash-1", DEFAULT_MEMORY_CAP_BYTES);
        out.append(b"first\n");
        let chunk = out.take_unread();
        assert_eq!(chunk.text, "first\n");
        assert!(!chunk.truncated);
        // No new output: the next read is empty (not a repeat).
        out.append(b"");
        assert!(out.take_unread().is_empty());
        out.append(b"second\n");
        assert_eq!(out.take_unread().text, "second\n");
        let _ = std::fs::remove_dir_all(spill.path());
    }

    #[test]
    fn the_unread_window_is_bounded_and_flags_truncation() {
        let spill = scratch("bounded");
        let mut out = Output::open(&spill, "bash-1", 16);
        out.append(b"0123456789");
        out.append(b"abcdefghij");
        let chunk = out.take_unread();
        assert!(chunk.truncated, "the oldest bytes were dropped");
        assert_eq!(chunk.text, "456789abcdefghij", "the window keeps its cap worth of the tail");
        assert!(chunk.spill_path.is_some());
        let _ = std::fs::remove_dir_all(spill.path());
    }

    #[test]
    fn the_whole_stream_lands_in_the_spill_file() {
        let spill = scratch("spill");
        let mut out = Output::open(&spill, "bash-1", 4);
        out.append(b"aaaa");
        out.append(b"bbbb");
        out.append(b"cccc");
        let _ = out.take_unread();
        let written = std::fs::read_to_string(out.spill_path()).expect("spill file");
        assert_eq!(written, "aaaabbbbcccc", "truncation never loses the stream");
        let _ = std::fs::remove_dir_all(spill.path());
    }

    #[test]
    fn the_ui_tail_tracks_recent_output_without_consuming_it() {
        let spill = scratch("tail");
        let mut out = Output::open(&spill, "bash-1", DEFAULT_MEMORY_CAP_BYTES);
        out.append(b"building...");
        assert_eq!(out.tail_text(), "building...");
        // Reading for the model does not clear the UI tail.
        let _ = out.take_unread();
        assert_eq!(out.tail_text(), "building...");
        // …and the tail stays bounded.
        out.append(&vec![b'x'; UI_TAIL_BYTES * 2]);
        assert_eq!(out.tail_text().len(), UI_TAIL_BYTES);
        let _ = std::fs::remove_dir_all(spill.path());
    }
}
