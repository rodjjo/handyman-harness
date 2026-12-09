//! The runtime view of the library: what a session may see, load and propose.
//!
//! The library is **global** — one enablement serves every session, whatever workspace it
//! works in — so a [`SkillCatalog`] is a thin, cheap handle over the store rather than a
//! per-workspace filter. It answers the three questions the capability needs:
//!
//! 1. **What is available?** — [`SkillCatalog::summaries`] returns the enabled, loadable
//!    skills: `name` + `description` only, which is all the injected catalog block carries.
//! 2. **Load one** — [`SkillCatalog::load`] resolves an enabled name to its full
//!    instruction text and the bundle's base directory, or explains why it cannot
//!    (unknown, disabled, pending, malformed).
//! 3. **Propose one** — [`SkillCatalog::suggest`] stages an agent proposal for review.
//!
//! The catalog is cheap to build and is rebuilt per use from disk, so a skill the operator
//! edits or approves is served fresh the next time the model asks for it — the *catalog*
//! block is the only thing that is snapshotted into the prompt, and that snapshot is taken
//! per turn.

use crate::error::SkillError;
use crate::model::Skill;
use crate::store::{PendingSkill, SkillStore};

/// One entry of the injected catalog block: the metadata the model routes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    /// The identifier the model passes back to the `skill` tool.
    pub name: String,
    /// The one-or-two-sentence summary.
    pub description: String,
}

/// A loaded skill: its instructions plus where its auxiliary resources live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    /// The skill itself.
    pub skill: Skill,
    /// The directory relative paths in the body resolve against (the bundle directory, or
    /// the skills directory for a flat skill).
    pub base_dir: String,
}

/// The library as the runtime sees it: the enabled skills, the loader and the proposer.
#[derive(Debug, Clone)]
pub struct SkillCatalog {
    store: SkillStore,
}

impl SkillCatalog {
    /// The catalog over `store`.
    pub fn new(store: SkillStore) -> Self {
        SkillCatalog { store }
    }

    /// The store behind this catalog.
    pub fn store(&self) -> &SkillStore {
        &self.store
    }

    /// The enabled, loadable skills — what the injected catalog block lists.
    ///
    /// Disabled skills are absent (they cost no context and cannot be loaded); malformed
    /// ones are absent too (they are listed in the Skills tab with a warning, but the model
    /// must never be pointed at a skill that cannot be read).
    pub fn summaries(&self) -> Vec<SkillSummary> {
        self.store
            .inventory()
            .into_iter()
            .filter(|entry| entry.enabled && entry.warning.is_none())
            .map(|entry| SkillSummary { name: entry.name, description: entry.description })
            .collect()
    }

    /// The catalog block injected into the system prompt, or `None` when nothing is enabled.
    ///
    /// The wording is the spec's (§4.1): it must make three things unmistakable — these are
    /// *summaries*, a skill is loaded with the tool, and the body is what carries the
    /// procedure.
    pub fn catalog_block(&self) -> Option<String> {
        let summaries = self.summaries();
        if summaries.is_empty() {
            return None;
        }
        Some(render_catalog_block(&summaries))
    }

    /// Load an enabled skill, with the bundle's base directory for its relative resources.
    pub fn load(&self, name: &str) -> Result<LoadedSkill, SkillError> {
        // A staged proposal is a *pending* skill: the model must not be able to execute
        // unvetted instructions just because the file exists (spec §4.3).
        if self.store.pending().iter().any(|pending| pending.name == name) {
            return Err(SkillError::Pending(name.to_string()));
        }
        let skill = self.store.load(name)?;
        if !self.store.is_enabled(&skill.name) {
            return Err(SkillError::Disabled(skill.name));
        }
        let base_dir = self
            .store
            .skills_dir()
            .join(if self.is_bundle(&skill.name) { skill.name.clone() } else { String::new() });
        Ok(LoadedSkill { skill, base_dir: base_dir.display().to_string() })
    }

    /// Stage an agent proposal. The library is untouched (spec §4.3).
    pub fn suggest(&self, proposal: &PendingSkill) -> Result<PendingSkill, SkillError> {
        self.store.suggest(proposal)?;
        Ok(proposal.clone())
    }

    /// The staged proposals awaiting review.
    pub fn pending(&self) -> Vec<PendingSkill> {
        self.store.pending()
    }

    /// Whether `name` is a directory bundle (rather than a flat markdown file).
    fn is_bundle(&self, name: &str) -> bool {
        self.store.skills_dir().join(name).join(crate::store::SKILL_DOCUMENT).is_file()
    }
}

/// Render the injected catalog block (spec §4.1).
pub fn render_catalog_block(summaries: &[SkillSummary]) -> String {
    let mut lines = String::new();
    for summary in summaries {
        lines.push_str(&format!("- `{}`: {}\n", summary.name, one_line(&summary.description)));
    }
    format!(
        "<system-reminder>\n\
         A skill is a reusable set of task-specific instructions. The following skills are available:\n\n\
         <available_skills>\n\
         {lines}\
         </available_skills>\n\n\
         If the task matches a skill's description, or you require domain guidance, call the `skill` tool with the exact skill name before taking task actions. \
         Load all applicable skills, then follow their full instructions. This catalog contains summaries only; do not infer or follow a skill's instructions until it has been loaded via the `skill` tool.\n\
         </system-reminder>"
    )
}

/// Render the tool result for a loaded skill (spec §4.2).
pub fn render_loaded(loaded: &LoadedSkill) -> String {
    format!(
        "<skill_content name=\"{name}\">\n\
         <skill_resources>\n\
         Base directory for this skill: {base_dir}\n\
         Resolve relative paths mentioned by this skill against the base directory before using them. Load referenced resources only as needed.\n\
         </skill_resources>\n\n\
         <skill_instructions>\n\
         {instructions}\n\
         </skill_instructions>\n\
         </skill_content>",
        name = loaded.skill.name,
        base_dir = loaded.base_dir,
        instructions = loaded.skill.body.trim_end(),
    )
}

/// Collapse a description to one line (the catalog is a list, not a document).
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
