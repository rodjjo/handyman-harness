//! The skill model: frontmatter, the instruction body, and the validation rules the spec
//! pins down.
//!
//! A skill is a markdown document whose **frontmatter** carries the metadata the runtime
//! indexes on (`name`, `description`, optional `whenToUse`, an optional free-form
//! `metadata` map) and whose **body** is the procedural instruction text the model reads
//! when it loads the skill.
//!
//! ```markdown
//! ---
//! name: database-migration
//! description: PostgreSQL schema updates, rollback checks, and replica integrity tests.
//! whenToUse: Use when touching /migrations or modifying SQL schema definitions.
//! metadata:
//!   origin: agent
//! ---
//!
//! 1. Verify the target connection…
//! ```
//!
//! Parsing is deliberately forgiving about *extra* frontmatter keys (an author may carry
//! whatever they like in `metadata`) and strict about the two required ones, because a
//! skill without a name or a description cannot be catalogued.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::SkillError;

/// The longest a description may be, in characters (spec §4.3).
pub const DESCRIPTION_MAX: usize = 300;
/// The shortest a description may be, in characters (spec §4.3).
pub const DESCRIPTION_MIN: usize = 10;

/// Who authored a skill: the operator (hand-written or edited in the modal) or the agent
/// (an approved suggestion). Surfaced in the Skills tab, and carried in frontmatter so it
/// survives the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SkillOrigin {
    /// Written by the operator.
    #[default]
    User,
    /// Proposed by the agent and approved by the operator.
    Agent,
}

impl SkillOrigin {
    /// The frontmatter/JSON spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            SkillOrigin::User => "user",
            SkillOrigin::Agent => "agent",
        }
    }

    /// Parse the spelling (anything unknown is treated as `User`, the safe default).
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "agent" => SkillOrigin::Agent,
            _ => SkillOrigin::User,
        }
    }
}

/// A complete skill: its metadata and its instruction body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Unique, kebab-case identifier.
    pub name: String,
    /// One or two sentences: what it does and when to choose it. This is what the model
    /// reads in the catalog.
    pub description: String,
    /// Optional heuristics for the edge cases where this skill applies over alternatives.
    pub when_to_use: Option<String>,
    /// Free-form author metadata (`origin` is written here for agent suggestions).
    pub metadata: BTreeMap<String, String>,
    /// The procedural instructions (markdown), without the frontmatter.
    pub body: String,
}

impl Skill {
    /// A skill with just the required fields (no `whenToUse`, no metadata).
    pub fn new(name: impl Into<String>, description: impl Into<String>, body: impl Into<String>) -> Self {
        Skill {
            name: name.into(),
            description: description.into(),
            when_to_use: None,
            metadata: BTreeMap::new(),
            body: body.into(),
        }
    }

    /// Where the skill came from, from its metadata (`user` unless recorded otherwise).
    pub fn origin(&self) -> SkillOrigin {
        self.metadata.get("origin").map(|value| SkillOrigin::parse(value)).unwrap_or_default()
    }

    /// Record the origin in the metadata written to the file.
    pub fn with_origin(mut self, origin: SkillOrigin) -> Self {
        self.metadata.insert("origin".to_string(), origin.as_str().to_string());
        self
    }

    /// Validate the skill's own fields (the same rules a suggestion is held to).
    pub fn validate(&self) -> Result<(), SkillError> {
        validate_name(&self.name)?;
        validate_description(&self.description)?;
        if self.when_to_use.as_ref().is_some_and(|text| text.trim().is_empty()) {
            return Err(SkillError::EmptyWhenToUse);
        }
        if self.body.trim().is_empty() {
            return Err(SkillError::EmptyInstructions);
        }
        Ok(())
    }

    /// Serialize the skill back to its on-disk form: YAML frontmatter plus the body.
    pub fn to_markdown(&self) -> String {
        let mut front = String::from("---\n");
        front.push_str(&format!("name: {}\n", yaml_scalar(&self.name)));
        front.push_str(&format!("description: {}\n", yaml_scalar(&self.description)));
        if let Some(when) = self.when_to_use.as_deref().filter(|text| !text.trim().is_empty()) {
            front.push_str(&format!("whenToUse: {}\n", yaml_scalar(when)));
        }
        if !self.metadata.is_empty() {
            front.push_str("metadata:\n");
            for (key, value) in &self.metadata {
                front.push_str(&format!("  {}: {}\n", yaml_scalar(key), yaml_scalar(value)));
            }
        }
        front.push_str("---\n\n");
        front.push_str(self.body.trim_start_matches('\n'));
        if !front.ends_with('\n') {
            front.push('\n');
        }
        front
    }
}

/// Parse a skill document: leading `---` frontmatter, then the instruction body.
///
/// `fallback_name` is the file's own name (the bundle directory, or the flat file's stem):
/// a document whose frontmatter omits `name` takes it from the filesystem, which is what
/// makes a hand-written `skills/database-migration/SKILL.md` work without ceremony. The
/// description is *not* inferred — a skill with no description cannot be routed to.
pub fn parse_skill(fallback_name: &str, text: &str) -> Result<Skill, SkillError> {
    let malformed = |reason: &str| SkillError::Malformed { name: fallback_name.to_string(), reason: reason.to_string() };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text.strip_prefix("---").ok_or_else(|| malformed("it does not start with a frontmatter block"))?;
    // The block ends at the next line that is exactly `---`.
    let end = rest
        .find("\n---")
        .ok_or_else(|| malformed("the frontmatter block is not closed with '---'"))?;
    let (front, body) = rest.split_at(end);
    let body = body.trim_start_matches('\n').strip_prefix("---").unwrap_or(body);
    let front = front.trim_start_matches(['\n', '\r']);

    let raw: RawFrontmatter = serde_yaml::from_str(front).map_err(|err| malformed(&format!("frontmatter is not valid YAML: {err}")))?;
    let name = raw.name.map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).unwrap_or_else(|| fallback_name.to_string());
    let description = raw
        .description
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .ok_or_else(|| malformed("it has no description (the catalog needs one to route to it)"))?;
    let when_to_use = raw
        .when_to_use
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    Ok(Skill {
        name,
        description,
        when_to_use,
        metadata: raw.metadata,
        // Leading blank lines separate the frontmatter from the document; trailing ones are
        // noise. Trimming both ends keeps the parse/serialize round trip stable (the writer
        // always ends the file with one newline).
        body: body.trim_start_matches('\n').trim_end().to_string(),
    })
}

/// The frontmatter as written, before validation (all optional so the *validation* errors
/// are the ones the author sees, not serde's).
#[derive(Debug, Default, Deserialize)]
struct RawFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "whenToUse", alias = "when_to_use", alias = "whentouse")]
    when_to_use: Option<String>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

/// Whether `name` is a valid kebab-case skill identifier.
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let mut previous_hyphen = true; // forbids a leading hyphen
    for byte in bytes {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' => previous_hyphen = false,
            b'-' if !previous_hyphen => previous_hyphen = true,
            _ => return false,
        }
    }
    !previous_hyphen // forbids a trailing hyphen
}

/// Validate a skill name, with the spec's failure message.
pub fn validate_name(name: &str) -> Result<(), SkillError> {
    if is_valid_name(name) {
        Ok(())
    } else {
        Err(SkillError::InvalidName(name.to_string()))
    }
}

/// Validate a description's length (on the trimmed text).
pub fn validate_description(description: &str) -> Result<(), SkillError> {
    let len = description.trim().chars().count();
    if (DESCRIPTION_MIN..=DESCRIPTION_MAX).contains(&len) {
        Ok(())
    } else {
        Err(SkillError::InvalidDescription(len))
    }
}

/// Quote a YAML scalar when it would otherwise parse as something else (a leading `-`,
/// a `:` inside it, a value that looks like a number or a bool, an empty string).
fn yaml_scalar(value: &str) -> String {
    let needs_quoting = value.is_empty()
        || value.contains('\n')
        || value.starts_with(['-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '%', '@', '`', '"', '\''])
        || value.contains(": ")
        || value.ends_with(':')
        || value.trim() != value
        || matches!(value.to_ascii_lowercase().as_str(), "true" | "false" | "null" | "yes" | "no" | "on" | "off")
        || value.parse::<f64>().is_ok();
    if !needs_quoting {
        return value.to_string();
    }
    // A double-quoted YAML scalar: escape the two characters that would end it.
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}
