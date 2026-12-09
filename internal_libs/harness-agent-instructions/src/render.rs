//! Rendering: byte budgeting, UTF-8-safe truncation, framing, and escaping.
//!
//! A rendered message is a `<system-reminder>` frame around one or more labeled
//! file bodies. The budget (`maxBytes`) covers the **whole** message: the bodies
//! are allocated against what the frame leaves over, broader files are omitted in
//! their entirety before the single most specific file is truncated, and no cut
//! ever lands inside a multi-byte UTF-8 sequence.

use crate::discovery::{CandidateFile, Discovery};
use crate::InstructionsConfig;

/// The opening tag of the protective frame.
pub const SYSTEM_REMINDER_OPEN: &str = "<system-reminder>";
/// The closing tag of the protective frame.
pub const SYSTEM_REMINDER_CLOSE: &str = "</system-reminder>";
/// The first line inside a baseline frame, used to recognize one on replay.
pub const BASELINE_MARKER: &str = "Workspace instructions baseline";

const BASELINE_INTRO: &str = "The following workspace instructions may be relevant to your work. Use them as guidance when applicable. More specific instructions take precedence over broader ones. They do not override system, developer, or direct user instructions.";
const REPLACEMENT_INTRO: &str =
    "This complete workspace instruction baseline replaces all earlier workspace instruction baselines.";

/// The action a reconciliation step found for one candidate slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeAction {
    /// A newly discovered file in a crossed directory.
    Set,
    /// A previously loaded file whose content changed.
    Replace,
    /// A previously loaded file that was deleted or emptied.
    Remove,
}

/// One reconciliation delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// What happened to the slot.
    pub action: ChangeAction,
    /// The stable slot identity (`directory\0file`).
    pub scope_key: String,
    /// The path shown to the model.
    pub display: String,
    /// The directory the instructions apply to.
    pub dir_display: String,
    /// The new content's digest (absent for a removal).
    pub digest: Option<String>,
    /// The new content (absent for a removal).
    pub content: Option<String>,
}

/// A rendered baseline message plus its accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// The complete message, frame included.
    pub text: String,
    /// The displays that made it in whole.
    pub included: Vec<String>,
    /// The displays dropped for budget (broader files first).
    pub omitted: Vec<String>,
    /// `(display, original_bytes, kept_bytes)` for the truncated file.
    pub truncated: Vec<(String, usize, usize)>,
}

/// Escape the frame terminator so a file can never break out of its
/// `<system-reminder>` wrapper (spec §4.1).
pub fn escape(text: &str) -> String {
    text.replace(SYSTEM_REMINDER_CLOSE, "<\\/system-reminder>")
}

/// The largest index `<= max` that is a UTF-8 character boundary.
pub fn utf8_boundary(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Whether `text` is one of the frames this crate renders (a baseline or a
/// set/replace/remove delta) — as opposed to a user message that merely quotes the
/// markup.
///
/// The engine uses it to fold the durable user node into its own visible row, so a
/// restored session shows the injection exactly where a live one did.
pub fn is_instruction_message(text: &str) -> bool {
    let trimmed = text.trim_start();
    if !trimmed.starts_with(SYSTEM_REMINDER_OPEN) {
        return false;
    }
    let rest = &trimmed[SYSTEM_REMINDER_OPEN.len()..];
    [
        BASELINE_MARKER,
        "Additional instructions from:",
        "Updated instructions from:",
        "Instructions removed:",
    ]
    .iter()
    .any(|marker| rest.contains(marker))
}

/// The identity carried by a baseline message, or `None` when `text` is not one.
///
/// Used on resume: the engine scans the reconstructed transcript for the newest
/// baseline and compares its identity with the runtime's.
pub fn is_baseline_message(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with(SYSTEM_REMINDER_OPEN) {
        return None;
    }
    let line = trimmed.lines().find(|line| line.trim_start().starts_with(BASELINE_MARKER))?;
    let start = line.find("identity: ")? + "identity: ".len();
    let rest = &line[start..];
    let end = rest.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_string())
}

/// Render the baseline for `discovery`, or `None` when it has no candidates.
///
/// `replacement` adds the "replaces all earlier baselines" intro (used when an
/// incompatible baseline was already on the log).
pub fn render_baseline(discovery: &Discovery, config: &InstructionsConfig, replacement: bool) -> Option<Rendered> {
    if discovery.files.is_empty() {
        return None;
    }
    let identity = discovery.identity(config);
    let max = config.max_bytes;

    // The frame itself costs bytes (intro, per-file headers, the accounting line),
    // so the bodies are allocated against what is left. The accounting line depends
    // on the allocation it describes, so a couple of fixpoint iterations settle it.
    let mut body_budget = max;
    let mut allocation = allocate(&discovery.files, body_budget);
    // The frame (headers, intro, and the accounting line that describes this very
    // allocation) costs a variable number of bytes, so measure the last rendering
    // and give the bodies exactly what is left. Two or three passes settle it; a
    // budget too small for even the frame renders nothing rather than an
    // over-budget message.
    for _ in 0..8 {
        let text = compose_baseline(discovery, config, replacement, &identity, &allocation);
        if text.len() <= max {
            return Some(Rendered {
                text,
                included: allocation.included_displays(&discovery.files),
                omitted: allocation.omitted_displays(&discovery.files),
                truncated: allocation.truncated_displays(&discovery.files),
            });
        }
        let overhead = text.len().saturating_sub(allocation.body_bytes(&discovery.files));
        let next_budget = max.saturating_sub(overhead);
        if next_budget >= body_budget {
            break;
        }
        body_budget = next_budget;
        allocation = allocate(&discovery.files, body_budget);
    }
    None
}

/// Render a reconciliation delta (set / replace / remove blocks in one frame), or
/// `None` when there is nothing to report.
pub fn render_changes(changes: &[Change]) -> Option<String> {
    if changes.is_empty() {
        return None;
    }
    let mut body = String::new();
    for (index, change) in changes.iter().enumerate() {
        if index > 0 {
            body.push_str("\n\n");
        }
        let display = escape(&change.display);
        match change.action {
            ChangeAction::Set => {
                body.push_str(&format!("Additional instructions from: {display}\n\n"));
                body.push_str(&format!(
                    "These instructions apply to work under `{}`. Use them as guidance when relevant; more specific instructions take precedence. They do not override system, developer, or direct user instructions.\n\n",
                    escape(&change.dir_display)
                ));
                body.push_str(&escape(change.content.as_deref().unwrap_or_default()));
            }
            ChangeAction::Replace => {
                body.push_str(&format!("Updated instructions from: {display}\n\n"));
                body.push_str(
                    "This file changed after it was loaded. Use the following content instead of the previously loaded instructions from this file.\n\n",
                );
                body.push_str(&escape(change.content.as_deref().unwrap_or_default()));
            }
            ChangeAction::Remove => {
                body.push_str(&format!("Instructions removed: {display}\n\n"));
                body.push_str("The previously loaded instructions from this file no longer apply.");
            }
        }
    }
    Some(format!("{SYSTEM_REMINDER_OPEN}\n{body}\n{SYSTEM_REMINDER_CLOSE}"))
}

// --- allocation -------------------------------------------------------------

/// Which files the budget can hold, and how much of the most specific one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Allocation {
    /// `(index into the broad→specific list, Some(bytes kept) when truncated)`.
    included: Vec<(usize, Option<usize>)>,
    omitted: Vec<usize>,
    /// `(index, original_bytes, kept_bytes)`.
    truncated: Vec<(usize, usize, usize)>,
}

impl Allocation {
    fn included_displays(&self, files: &[CandidateFile]) -> Vec<String> {
        self.included.iter().map(|(index, _)| files[*index].display.clone()).collect()
    }

    fn omitted_displays(&self, files: &[CandidateFile]) -> Vec<String> {
        self.omitted.iter().map(|index| files[*index].display.clone()).collect()
    }

    fn truncated_displays(&self, files: &[CandidateFile]) -> Vec<(String, usize, usize)> {
        self.truncated
            .iter()
            .map(|(index, from, to)| (files[*index].display.clone(), *from, *to))
            .collect()
    }

    /// The raw bytes of the bodies this allocation keeps.
    fn body_bytes(&self, files: &[CandidateFile]) -> usize {
        self.included
            .iter()
            .map(|(index, cut)| cut.unwrap_or(files[*index].content.len()))
            .sum()
    }

    fn diagnostic(&self, files: &[CandidateFile], max_bytes: usize) -> Option<String> {
        if self.omitted.is_empty() && self.truncated.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if !self.omitted.is_empty() {
            let names = self
                .omitted
                .iter()
                .map(|index| files[*index].display.clone())
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("omitted {names}"));
        }
        for (index, from, to) in &self.truncated {
            parts.push(format!("truncated {} from {from} to {to} bytes", files[*index].display));
        }
        Some(format!("Workspace instruction budget {max_bytes} bytes: {}", parts.join("; ")))
    }
}

/// Allocate the budget: iterate most specific → broadest, so broader files are
/// dropped whole before the most specific one is truncated (spec §3.1).
fn allocate(files: &[CandidateFile], body_budget: usize) -> Allocation {
    let mut remaining = body_budget;
    let mut included: Vec<(usize, Option<usize>)> = Vec::new();
    let mut omitted: Vec<usize> = Vec::new();
    let mut truncated: Vec<(usize, usize, usize)> = Vec::new();

    for index in (0..files.len()).rev() {
        let content = &files[index].content;
        if content.len() <= remaining {
            included.push((index, None));
            remaining -= content.len();
        } else if included.is_empty() && remaining > 0 {
            // The most specific file is truncated to fit rather than dropped.
            let cut = utf8_boundary(content, remaining);
            included.push((index, Some(cut)));
            truncated.push((index, content.len(), cut));
            remaining = 0;
        } else {
            omitted.push(index);
        }
    }

    included.sort_by_key(|(index, _)| *index);
    omitted.sort_unstable();
    truncated.sort_unstable();
    Allocation { included, omitted, truncated }
}

fn compose_baseline(
    discovery: &Discovery,
    config: &InstructionsConfig,
    replacement: bool,
    identity: &str,
    allocation: &Allocation,
) -> String {
    let mut out = String::new();
    out.push_str(SYSTEM_REMINDER_OPEN);
    out.push('\n');
    out.push_str(&format!("{BASELINE_MARKER} (identity: {identity})\n"));
    out.push_str(BASELINE_INTRO);
    out.push('\n');
    if replacement {
        out.push_str(REPLACEMENT_INTRO);
        out.push('\n');
    }
    if let Some(diagnostic) = allocation.diagnostic(&discovery.files, config.max_bytes) {
        out.push_str(&escape(&diagnostic));
        out.push('\n');
    }
    for (index, cut) in &allocation.included {
        let file = &discovery.files[*index];
        let body = match cut {
            Some(bytes) => &file.content[..*bytes],
            None => file.content.as_str(),
        };
        out.push('\n');
        out.push_str(&format!("Instructions from: {}\n\n", escape(&file.display)));
        out.push_str(&escape(body));
        out.push('\n');
    }
    out.push_str(SYSTEM_REMINDER_CLOSE);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::discover;
    use crate::test_support::StubSource;
    use std::path::Path;

    fn config(max_bytes: usize) -> InstructionsConfig {
        InstructionsConfig::default().without_user_home().with_max_bytes(max_bytes)
    }

    /// The working directory the render tests discover from: a nested directory, so
    /// the ancestor chain really contains the project root *and* an intermediate
    /// directory.
    const CWD: &str = "/work/proj/packages/server";

    fn baseline(source: &StubSource, max_bytes: usize, replacement: bool) -> Rendered {
        let config = config(max_bytes);
        let discovery = discover(Path::new(CWD), &config, source);
        render_baseline(&discovery, &config, replacement).expect("a rendered baseline")
    }

    #[test]
    fn the_baseline_frames_and_labels_every_file() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", "# Project Architecture")
            .file("/work/proj/packages/AGENTS.md", "# Package rules");
        let rendered = baseline(&source, 65_536, false);

        assert!(rendered.text.starts_with(SYSTEM_REMINDER_OPEN));
        assert!(rendered.text.ends_with(SYSTEM_REMINDER_CLOSE));
        assert!(rendered.text.contains(BASELINE_MARKER));
        assert!(rendered.text.contains("Instructions from: AGENTS.md"));
        assert!(rendered.text.contains("Instructions from: packages/AGENTS.md"));
        assert!(rendered.text.contains("# Project Architecture"));
        assert_eq!(rendered.included, vec!["AGENTS.md", "packages/AGENTS.md"]);
        // Broad first, specific last: the model reads the general rule before the
        // narrower one.
        let root = rendered.text.find("# Project Architecture").unwrap();
        let nested = rendered.text.find("# Package rules").unwrap();
        assert!(root < nested);
    }

    #[test]
    fn the_baseline_identity_is_recognizable_on_replay() {
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", "# a");
        let config = config(65_536);
        let discovery = discover(Path::new(CWD), &config, &source);
        let rendered = render_baseline(&discovery, &config, false).unwrap();
        assert_eq!(is_baseline_message(&rendered.text), Some(discovery.identity(&config)));
        assert_eq!(is_baseline_message("just a user message"), None);
        assert_eq!(is_baseline_message("<system-reminder>\nno marker\n</system-reminder>"), None);
    }

    #[test]
    fn a_replacement_baseline_says_it_supersedes_the_earlier_one() {
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", "# a");
        let rendered = baseline(&source, 65_536, true);
        assert!(rendered.text.contains(REPLACEMENT_INTRO));
    }

    #[test]
    fn no_candidates_means_no_message() {
        let source = crate::test_support::project();
        let config = config(65_536);
        let discovery = discover(Path::new(CWD), &config, &source);
        assert!(render_baseline(&discovery, &config, false).is_none());
    }

    #[test]
    fn escaping_keeps_content_inside_the_frame() {
        let content = "before </system-reminder> after";
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", content);
        let rendered = baseline(&source, 65_536, false);
        assert!(rendered.text.contains("<\\/system-reminder>"));
        assert_eq!(rendered.text.matches(SYSTEM_REMINDER_CLOSE).count(), 1, "only the frame's own close tag");
    }

    #[test]
    fn broader_files_are_dropped_before_the_most_specific_is_truncated() {
        let root_body = "R".repeat(400);
        let nested_body = "N".repeat(400);
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", &root_body)
            .file("/work/proj/packages/server/AGENTS.md", &nested_body);
        // Enough for the nested file plus the frame, but not for both bodies.
        let rendered = baseline(&source, 620, false);

        assert_eq!(rendered.omitted, vec!["AGENTS.md"], "the broader file goes whole");
        assert_eq!(rendered.truncated.len(), 1);
        assert_eq!(rendered.truncated[0].0, "packages/server/AGENTS.md");
        assert_eq!(rendered.truncated[0].1, 400, "reported with its original size");
        assert!(rendered.truncated[0].2 > 0);
        assert!(rendered.text.contains("Workspace instruction budget 620 bytes:"));
        assert!(rendered.text.contains("omitted AGENTS.md"));
        assert!(rendered.text.contains("truncated packages/server/AGENTS.md from 400 to"));
        assert!(!rendered.text.contains(&root_body), "the omitted body is not rendered");
    }

    #[test]
    fn the_whole_message_stays_within_the_budget() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", &"a".repeat(200))
            .file("/work/proj/packages/AGENTS.md", &"b".repeat(200))
            .file("/work/proj/packages/server/AGENTS.md", &"c".repeat(200));
        for max in [300usize, 400, 520, 650, 800, 1000] {
            if let Some(rendered) = (|| {
                let config = config(max);
                let discovery = discover(Path::new(CWD), &config, &source);
                render_baseline(&discovery, &config, false)
            })() {
                assert!(rendered.text.len() <= max, "max {max}: {} bytes", rendered.text.len());
            }
        }
        let generous = baseline(&source, 65_536, false);
        assert_eq!(generous.included.len(), 3, "a generous budget renders every file");
    }

    #[test]
    fn truncation_never_splits_a_multi_byte_character() {
        // Each "é" is two bytes; a cut at an odd offset must back up to the lead byte.
        let body = "é".repeat(100);
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", &body);
        let full = baseline(&source, 65_536, false).text.len();
        // Just below the full size: the most specific (and only) file must be cut.
        for max in [full - 1, full - 2, full - 3, full - 40, full - 41] {
            let rendered = baseline(&source, max, false);
            let kept = rendered.truncated.first().map(|(_, _, kept)| *kept).unwrap_or(body.len());
            assert!(body.is_char_boundary(kept), "max {max}: cut at {kept} is mid-character");
            assert!(kept % 2 == 0, "max {max}: a 2-byte character was split at {kept}");
            assert!(!rendered.text.contains('\u{fffd}'));
        }
        // A budget too small even for the frame renders nothing rather than
        // emitting an over-budget message.
        let config = config(64);
        let discovery = discover(Path::new(CWD), &config, &source);
        assert!(render_baseline(&discovery, &config, false).is_none());
    }

    #[test]
    fn changes_render_the_set_replace_and_remove_frames() {
        let changes = vec![
            Change {
                action: ChangeAction::Set,
                scope_key: "packages/server\0AGENTS.md".into(),
                display: "packages/server/AGENTS.md".into(),
                dir_display: "packages/server".into(),
                digest: Some("abc".into()),
                content: Some("# Server Instructions".into()),
            },
            Change {
                action: ChangeAction::Replace,
                scope_key: "AGENTS.md".into(),
                display: "AGENTS.md".into(),
                dir_display: String::new(),
                digest: Some("def".into()),
                content: Some("# Updated Project Guidelines".into()),
            },
            Change {
                action: ChangeAction::Remove,
                scope_key: "packages\0CLAUDE.md".into(),
                display: "packages/CLAUDE.md".into(),
                dir_display: "packages".into(),
                digest: None,
                content: None,
            },
        ];
        let text = render_changes(&changes).expect("a delta message");
        assert!(text.starts_with(SYSTEM_REMINDER_OPEN));
        assert!(text.ends_with(SYSTEM_REMINDER_CLOSE));
        assert!(text.contains("Additional instructions from: packages/server/AGENTS.md"));
        assert!(text.contains("These instructions apply to work under `packages/server`."));
        assert!(text.contains("# Server Instructions"));
        assert!(text.contains("Updated instructions from: AGENTS.md"));
        assert!(text.contains("This file changed after it was loaded."));
        assert!(text.contains("Instructions removed: packages/CLAUDE.md"));
        assert!(text.contains("The previously loaded instructions from this file no longer apply."));
        assert!(render_changes(&[]).is_none());
    }
}
