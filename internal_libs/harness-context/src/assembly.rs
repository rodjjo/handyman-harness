//! System-prompt assembly (spec §4.2 / §5.4, Layer 1).
//!
//! The system prompt is assembled **once per step** from an ordered registry of
//! prompt sections. Sections are sorted by ascending priority and concatenated,
//! then every `{{variable_name}}` placeholder is substituted from a per-call
//! variable registry.
//!
//! The system prompt is intentionally static for a given step: the volatile facts
//! (workspace rules, runtime telemetry, clock timestamps) are injected as surface
//! messages instead, so the provider's warm KV-cache is never invalidated.

use std::collections::HashMap;

/// One ordered section of the system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Lower priorities sort first. The spec reserves:
    /// `-1000` core identity/safety · `0` deployment persona · `500` planning ·
    /// `900` file-reference guidance · `1000..=2300` tool definitions.
    pub priority: i64,
    /// Human-readable section name (for diagnostics/tests).
    pub name: String,
    /// The section text, which may contain `{{variable}}` placeholders.
    pub text: String,
}

/// A registry of [`Section`]s rendered into a single system prompt.
#[derive(Debug, Default, Clone)]
pub struct SectionRegistry {
    sections: Vec<Section>,
}

impl SectionRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        SectionRegistry { sections: Vec::new() }
    }

    /// A registry pre-sized for `capacity` sections.
    pub fn with_capacity(capacity: usize) -> Self {
        SectionRegistry { sections: Vec::with_capacity(capacity) }
    }

    /// Add a section. Priority ordering is applied at render time, so insertion
    /// order is only significant for sections that share a priority.
    pub fn add(&mut self, priority: i64, name: impl Into<String>, text: impl Into<String>) -> &mut Self {
        self.sections.push(Section { priority, name: name.into(), text: text.into() });
        self
    }

    /// The number of registered sections.
    pub fn len(&self) -> usize {
        self.sections.len()
    }

    /// Whether no sections are registered.
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// The registered sections in insertion order.
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// Render the registry into a single system prompt.
    ///
    /// Sections are sorted by ascending priority (a stable sort, so sections that
    /// share a priority keep their insertion order), each section's placeholders
    /// are interpolated, and the sections are joined with `\n\n`.
    pub fn render(&self, vars: &HashMap<String, String>) -> String {
        let mut ordered: Vec<&Section> = self.sections.iter().collect();
        ordered.sort_by_key(|s| s.priority);
        ordered
            .iter()
            .map(|s| interpolate(&s.text, vars))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Replace every `{{name}}` in `text` with the value registered for `name`.
///
/// Matching is trimmed of surrounding whitespace (`{{ name }}` == `name`). Names
/// with no registered value — or a stray opening `{{` with no closing `}}` — are
/// left untouched so callers never lose placeholder text silently.
pub fn interpolate(text: &str, vars: &HashMap<String, String>) -> String {
    if !text.contains("{{") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        match after.find("}}") {
            Some(close) => {
                // Preserve the inner text verbatim (whitespace included) so an
                // unknown placeholder round-trips exactly as it appeared.
                let inner = &after[..close];
                match vars.get(inner.trim()) {
                    Some(value) => out.push_str(value),
                    None => {
                        out.push_str("{{");
                        out.push_str(inner);
                        out.push_str("}}");
                    }
                }
                rest = &after[close + 2..];
            }
            // No closing `}}`: emit the literal remainder from `{{` onward.
            None => {
                out.push_str(&rest[open..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn empty_registry_renders_empty() {
        let reg = SectionRegistry::new();
        assert_eq!(reg.render(&vars(&[])), "");
    }

    #[test]
    fn sections_sort_by_ascending_priority() {
        let mut reg = SectionRegistry::new();
        reg.add(900, "file", "@path guidance");
        reg.add(500, "planning", "planning policy");
        reg.add(-1000, "core", "core identity");
        reg.add(0, "persona", "deployment persona");

        let rendered = reg.render(&vars(&[]));
        assert_eq!(
            rendered,
            "core identity\n\ndeployment persona\n\nplanning policy\n\n@path guidance"
        );
    }

    #[test]
    fn equal_priority_keeps_insertion_order() {
        let mut reg = SectionRegistry::new();
        reg.add(0, "first", "A");
        reg.add(0, "second", "B");
        assert_eq!(reg.render(&vars(&[])), "A\n\nB");
    }

    #[test]
    fn interpolates_known_variables_and_trims_whitespace() {
        let mut reg = SectionRegistry::new();
        reg.add(0, "persona", "Welcome, {{ display_name }}!");
        let out = reg.render(&vars(&[("display_name", "Ada")]));
        assert_eq!(out, "Welcome, Ada!");
    }

    #[test]
    fn unknown_placeholder_is_left_untouched() {
        let mut reg = SectionRegistry::new();
        reg.add(0, "x", "{{ known }} {{ unknown }}");
        assert_eq!(reg.render(&vars(&[("known", "yes")])), "yes {{ unknown }}");
    }

    #[test]
    fn dangling_open_brace_is_literal() {
        assert_eq!(interpolate("a {{ b", &HashMap::new()), "a {{ b");
    }
}
