//! # harness-skills
//!
//! The **agent skills** capability: reusable, task-specific procedure packages that are
//! discovered cheaply and loaded on demand.
//!
//! The problem it solves is context economy. A harness that pastes every workflow into the
//! system prompt burns its window on instructions the task does not need; a harness that
//! keeps them out forces the model to guess project conventions. Skills split the
//! difference by **progressive disclosure**: the prompt carries a *catalog* (a name and one
//! sentence per enabled skill), and the full procedure enters the conversation only when the
//! model asks for it with the [`skill`](tool::SKILL_TOOL_NAME) tool.
//!
//! ```text
//!   skills/<name>/SKILL.md  ──scan──►  enablement  ──filter──►  <available_skills> block
//!            ▲                            ▲                              │
//!            │ approve                    │ toggle (Skills tab)          │ model reads it
//!   pending-skills/<name>.yml             │                              ▼
//!            ▲                            │                    skill(name) ──► full body
//!            └────────── skill_suggest ───┘
//! ```
//!
//! The pieces:
//!
//! * [`SkillStore`] — the database directory's `skills/`, `pending-skills/` and
//!   `skills-settings.yml`: discovery, validation, atomic writes, the pending queue, and
//!   which skills are switched on.
//! * [`SkillCatalog`] — the runtime view: the enabled summaries, the loader, and the
//!   suggestion path. Built per use from disk, so an edit or an approval is served fresh.
//! * [`skill_tools`] — the two model-facing tools.
//!
//! **The library is global**: enabling a skill makes it available to every session, whatever
//! workspace it works in. There is no per-project enablement to get out of step with.
//!
//! Three properties are load-bearing:
//!
//! * **Disabled means invisible.** A skill that is not enabled is absent from the
//!   catalog *and* rejected by the loader: the model is never pointed at a procedure the
//!   operator did not sanction.
//! * **Unapproved means unexecutable.** An agent proposal lives in `pending-skills/`, which
//!   is never scanned for the catalog; the loader refuses it with an explicit "pending
//!   review" error until a human promotes it.
//! * **One bad file cannot break the library.** A malformed document is skipped (and shown
//!   with its warning in the Skills tab); every other skill keeps working.

pub mod catalog;
pub mod error;
pub mod model;
pub mod store;
pub mod tool;

pub use catalog::{render_catalog_block, render_loaded, LoadedSkill, SkillCatalog, SkillSummary};
pub use error::SkillError;
pub use model::{is_valid_name, parse_skill, validate_description, validate_name, Skill, SkillOrigin, DESCRIPTION_MAX, DESCRIPTION_MIN};
pub use store::{skill_from_proposal, PendingSkill, SkillEntry, SkillStore, SkillsSettings, SKILL_DOCUMENT, SKILLS_SETTINGS_FILE};
pub use tool::{skill_from_parts, skill_suggest_tool, skill_tool, skill_tools, SKILL_SUGGEST_TOOL_NAME, SKILL_TOOL_NAME};

#[cfg(test)]
mod tests;
