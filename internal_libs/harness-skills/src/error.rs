//! The error taxonomy of the skills capability.
//!
//! Every failure a caller can hit is a variant here, each with a stable `kind()` code (the
//! tool errors the model sees) and a human sentence. The two audiences are different: the
//! *model* needs to know what to do differently (`InvalidName` means "pick another name"),
//! and the *operator* needs to know which file is malformed — so the messages name the
//! skill and, for a parse failure, the reason.

use std::fmt;

/// What can go wrong while discovering, validating, storing or loading a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillError {
    /// The name is not kebab-case (`^[a-z0-9]+(?:-[a-z0-9]+)*$`).
    InvalidName(String),
    /// A skill (or a pending suggestion) with that name already exists.
    AlreadyExists(String),
    /// The description is missing, or outside 10–300 characters.
    InvalidDescription(usize),
    /// `whenToUse` was given but is blank.
    EmptyWhenToUse,
    /// The instruction body is empty.
    EmptyInstructions,
    /// No skill by that name is present in the library.
    Unavailable(String),
    /// The skill exists but is still a pending suggestion awaiting review.
    Pending(String),
    /// The skill exists but is not enabled.
    Disabled(String),
    /// The skill file could not be parsed (missing frontmatter, missing fields, bad YAML).
    Malformed { name: String, reason: String },
    /// The skill store could not read or write a file (the reason names the path).
    Io { reason: String },
}

impl SkillError {
    /// The stable code a tool result carries (the model-visible taxonomy).
    pub fn kind(&self) -> &'static str {
        match self {
            SkillError::InvalidName(_) => "SKILL_INVALID_NAME",
            SkillError::AlreadyExists(_) => "SKILL_ALREADY_EXISTS",
            SkillError::InvalidDescription(_) => "SKILL_INVALID_DESCRIPTION",
            SkillError::EmptyWhenToUse => "SKILL_EMPTY_WHEN_TO_USE",
            SkillError::EmptyInstructions => "SKILL_EMPTY_INSTRUCTIONS",
            SkillError::Unavailable(_) => "SKILL_UNAVAILABLE",
            SkillError::Pending(_) => "SKILL_PENDING_APPROVAL",
            SkillError::Disabled(_) => "SKILL_DISABLED",
            SkillError::Malformed { .. } => "SKILL_MALFORMED",
            SkillError::Io { .. } => "SKILL_IO",
        }
    }
}

impl fmt::Display for SkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The wording the spec pins for the two name/description failures.
            SkillError::InvalidName(name) => write!(
                f,
                "Invalid skill name '{name}': must be lowercase alphanumeric with single hyphens"
            ),
            SkillError::AlreadyExists(name) => write!(f, "Skill already exists: '{name}'"),
            SkillError::InvalidDescription(len) => {
                write!(f, "Description must be between 10 and 300 characters (got {len})")
            }
            SkillError::EmptyWhenToUse => write!(f, "When to use cannot be empty"),
            SkillError::EmptyInstructions => write!(f, "Skill instructions cannot be empty"),
            // The wording the spec pins for an unavailable skill (grounding table: "Model
            // requests non-existent or disabled skill"). A disabled skill is its own code —
            // `SKILL_DISABLED`, so a caller can tell "exists but not switched on" from
            // "gone" — but it wears the same sentence, which already says *disabled*.
            SkillError::Unavailable(name) | SkillError::Disabled(name) => {
                write!(f, "skill \"{name}\" is unknown, disabled, or not available in this workspace")
            }
            SkillError::Pending(name) => write!(f, "skill \"{name}\" is pending user review and cannot be loaded yet"),
            SkillError::Malformed { name, reason } => write!(f, "skill '{name}' is malformed: {reason}"),
            SkillError::Io { reason } => write!(f, "skill store: {reason}"),
        }
    }
}

impl std::error::Error for SkillError {}
