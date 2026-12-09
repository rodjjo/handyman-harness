//! Dynamic runtime-context projection (spec §4.3).
//!
//! Volatile environment telemetry (active background jobs, sandbox container
//! status, ...) is *never* folded into the static system prompt. Instead it is
//! projected as a user message onto the surface, but only when it actually
//! changes:
//!
//! - current text **differs** from the retained snapshot → append an attributed
//!   `dynamic snapshot` user message;
//! - current text is **cleared** → append the canonical "none / no longer apply"
//!   user message;
//! - current text is **identical** to what was already injected → emit nothing
//!   (0-token overhead).

/// The canonical message appended when a dynamic context has been cleared.
pub const CLEARED_MESSAGE: &str =
    "Current runtime context: none. Earlier runtime-context snapshots no longer apply.";

/// The marker prepended to a dynamic-snapshot user message so it is trivially
/// identifiable on the surface.
pub const SNAPSHOT_MARKER: &str = "## Dynamic Runtime Context (snapshot)";

/// Tracks the most-recently-injected dynamic context and decides, for a given
/// current telemetry snapshot, whether a new message must be injected.
///
/// The zero-cost property holds here: calling [`DynamicContext::evaluate`] with
/// unchanged telemetry returns `None` and mutates nothing.
#[derive(Debug, Default, Clone)]
pub struct DynamicContext {
    /// The text that was most recently injected onto the surface, if any.
    retained: Option<String>,
}

impl DynamicContext {
    /// An empty tracker: nothing injected yet, so the first real snapshot is a
    /// change, but the first *empty* snapshot is not.
    pub fn new() -> Self {
        DynamicContext { retained: None }
    }

    /// Classify the telemetry `current` against what was last injected and record
    /// the decision as the new retained snapshot.
    ///
    /// Returns the user-message text to append to the surface — an attributed
    /// snapshot, or the canonical cleared message — or `None` when nothing has
    /// changed and no message should be emitted.
    ///
    /// Blank-or-whitespace text is treated as cleared.
    pub fn evaluate(&mut self, current: Option<String>) -> Option<String> {
        let normalized = match current {
            Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            _ => None,
        };
        let changed = normalized.as_deref() != self.retained.as_deref();
        if !changed {
            return None;
        }
        let message = match &normalized {
            Some(text) => format!("{SNAPSHOT_MARKER}\n{text}"),
            None => CLEARED_MESSAGE.to_string(),
        };
        self.retained = normalized;
        Some(message)
    }

    /// The currently retained snapshot, if any (used by callers/tests).
    pub fn retained(&self) -> Option<&str> {
        self.retained.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_empty_snapshot_emits_nothing() {
        let mut ctx = DynamicContext::new();
        assert_eq!(ctx.evaluate(None), None);
        assert_eq!(ctx.evaluate(Some("".into())), None);
        assert_eq!(ctx.evaluate(Some("   ".into())), None);
    }

    #[test]
    fn first_real_snapshot_emits_attributed_snapshot() {
        let mut ctx = DynamicContext::new();
        let msg = ctx.evaluate(Some("jobs: [build, test]".into())).unwrap();
        assert!(msg.starts_with(SNAPSHOT_MARKER));
        assert!(msg.contains("jobs: [build, test]"));
        assert_eq!(ctx.retained(), Some("jobs: [build, test]"));
    }

    #[test]
    fn unchanged_snapshot_emits_nothing() {
        let mut ctx = DynamicContext::new();
        assert!(ctx.evaluate(Some("x".into())).is_some());
        assert_eq!(ctx.evaluate(Some("x".into())), None, "identical text must not re-emit");
    }

    #[test]
    fn changed_snapshot_emits_again() {
        let mut ctx = DynamicContext::new();
        assert!(ctx.evaluate(Some("x".into())).is_some());
        let msg = ctx.evaluate(Some("y".into())).unwrap();
        assert!(msg.contains("y"));
    }

    #[test]
    fn clearing_emits_canonical_message() {
        let mut ctx = DynamicContext::new();
        assert!(ctx.evaluate(Some("x".into())).is_some());
        let msg = ctx.evaluate(None).unwrap();
        assert_eq!(msg, CLEARED_MESSAGE);
    }

    #[test]
    fn clearing_twice_emits_only_once() {
        let mut ctx = DynamicContext::new();
        assert!(ctx.evaluate(Some("x".into())).is_some());
        assert!(ctx.evaluate(None).is_some(), "the first clear emits the canonical message");
        assert_eq!(ctx.evaluate(None), None, "a second clear of an already-cleared context is a no-op");
    }
}
