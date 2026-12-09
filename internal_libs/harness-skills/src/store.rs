//! The skill store: discovery, validation and the library's lifecycle, on top of
//! [`harness_database`].
//!
//! **Persistence belongs to `harness-database`**, like every other operator setting:
//!
//! ```text
//! <database_dir>/
//! ├── skills/
//! │   ├── database-migration/      # a directory bundle…
//! │   │   ├── SKILL.md             # …whose document is MARKDOWN (with YAML frontmatter)
//! │   │   ├── scripts/
//! │   │   └── references/
//! │   └── api-contract-test.md     # …or a flat markdown document
//! ├── pending-skills/
//! │   └── docker-multi-stage-build.yml    # an agent proposal awaiting review (YAML)
//! └── skills-settings.yml          # which skills are switched on (YAML)
//! ```
//!
//! A skill's *document* is markdown — that is what the model reads when it loads one — and
//! everything the runtime persists *about* skills is YAML. This module owns the skill
//! semantics (the layout, the frontmatter, the enablement rules, the pending queue)
//! and delegates every byte to the database, so the harness has one place that writes files
//! and one place that decides what a skill is.
//!
//! **The library is global.** A skill is not owned by a workspace or a session: one
//! enablement decides what every agent in this deployment can see, so a procedure is written
//! once and is available to all of them.
//!
//! A missing file is never an error (the feature is opt-in); a *malformed* skill is skipped
//! with a warning so one bad file cannot take the library down (spec §2.1), and the warning
//! travels with the inventory so the Skills tab can show it.

use std::collections::BTreeSet;
use std::path::PathBuf;

use harness_database::{Database, DatabaseError};

use crate::error::SkillError;
use crate::model::{parse_skill, validate_description, validate_name, Skill, SkillOrigin};

pub use harness_database::{PendingSkill, SkillsSettings, SKILL_DOCUMENT, SKILLS_SETTINGS_FILE};

/// The skill a pending proposal would become: the agent's instructions, marked as
/// agent-authored. Approval writes this (or the operator's edited version of it).
pub fn skill_from_proposal(proposal: &PendingSkill) -> Skill {
    let mut skill = Skill::new(proposal.name.clone(), proposal.description.clone(), proposal.instructions.clone());
    skill.when_to_use = proposal.when_to_use.clone();
    skill.with_origin(SkillOrigin::Agent)
}

/// One skill as the Skills tab lists it: the metadata the catalog routes on, plus what the
/// runtime knows about its state on disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkillEntry {
    /// Unique identifier.
    pub name: String,
    /// The short summary the agent catalog shows.
    pub description: String,
    /// The optional selection heuristics — `whenToUse` on the wire, matching the rest of
    /// the skills payloads the tab exchanges.
    #[serde(rename = "whenToUse", skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    /// `user` or `agent`.
    pub origin: String,
    /// Whether this skill is a directory bundle (`skills/<name>/SKILL.md`) or a flat file.
    pub bundle: bool,
    /// The instruction body (markdown).
    ///
    /// The inventory already parses every document to validate it, so carrying the body
    /// costs nothing extra and lets the tab's editor open a skill without a second round
    /// trip (and without ever loading *stale* text: the entry it edits is the one it read).
    /// Empty for a malformed document, whose warning explains why there is nothing to edit.
    pub body: String,
    /// Whether it is enabled (globally: what one enablement grants, every session sees).
    pub enabled: bool,
    /// Why the skill cannot be used, when its document is malformed (it may not be enabled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// The skill library, rooted at the harness database.
#[derive(Debug, Clone)]
pub struct SkillStore {
    db: Database,
}

impl SkillStore {
    /// Open the store over the harness database.
    pub fn new(db: Database) -> Self {
        SkillStore { db }
    }

    /// Open the store at a database directory (creating it if needed).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, SkillError> {
        let db = Database::new(root).map_err(SkillError::from)?;
        Ok(SkillStore::new(db))
    }

    /// The database this store reads and writes.
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// `<database_dir>/skills` — where the markdown documents live.
    pub fn skills_dir(&self) -> PathBuf {
        self.db.skills_dir()
    }

    /// `<database_dir>/pending-skills` — where the YAML proposals wait.
    pub fn pending_dir(&self) -> PathBuf {
        self.db.pending_skills_dir()
    }

    // --- enablement ------------------------------------------------------------

    /// The persisted enablement (the whole setting).
    pub fn settings(&self) -> Result<SkillsSettings, SkillError> {
        self.db.load_skills_settings().map_err(SkillError::from)
    }

    /// The skills enabled for every session.
    pub fn enabled_names(&self) -> BTreeSet<String> {
        self.db.enabled_skills()
    }

    /// Whether `name` is enabled (unknown and disabled are the same answer here: the catalog
    /// only publishes names it can load).
    pub fn is_enabled(&self, name: &str) -> bool {
        self.enabled_names().contains(name)
    }

    /// Enable or disable `name` for every session.
    ///
    /// Enabling a skill that is not on disk (or is malformed) is refused: the catalog can
    /// only publish what can be loaded.
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), SkillError> {
        validate_name(name)?;
        if enabled {
            self.load(name)?; // unknown or malformed → the caller hears why
        }
        self.db.set_skill_enabled(name, enabled).map_err(SkillError::from)
    }

    // --- the library ----------------------------------------------------------

    /// Every skill in the library, in name order, with its enablement applied.
    ///
    /// A malformed document is **kept** in the list with its warning (the tab shows it and
    /// refuses to enable it) rather than vanishing: an author who broke a file needs to see
    /// which one. Its name comes from the filesystem, so it can still be listed and deleted.
    pub fn inventory(&self) -> Vec<SkillEntry> {
        let enabled = self.enabled_names();
        let mut entries = Vec::new();
        for document in self.db.skill_documents() {
            let entry = match self.read(&document.name) {
                Ok(skill) => SkillEntry {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    when_to_use: skill.when_to_use.clone(),
                    origin: skill.origin().as_str().to_string(),
                    bundle: document.bundle,
                    body: skill.body,
                    enabled: enabled.contains(&skill.name),
                    warning: None,
                },
                Err(err) => SkillEntry {
                    name: document.name.clone(),
                    description: String::new(),
                    when_to_use: None,
                    origin: SkillOrigin::User.as_str().to_string(),
                    bundle: document.bundle,
                    body: String::new(),
                    // A malformed skill cannot be enabled, so it is never "enabled" here.
                    enabled: false,
                    warning: Some(err.to_string()),
                },
            };
            entries.push(entry);
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    /// Load a skill by name (parsing and validating its markdown document).
    pub fn load(&self, name: &str) -> Result<Skill, SkillError> {
        validate_name(name)?;
        self.read(name)
    }

    /// Write a skill as a directory bundle (`skills/<name>/SKILL.md`).
    ///
    /// `previous_name` renames. A rename is a change of *identity*, so it carries the
    /// enablement with it: the enabled set follows the new name, and a stale name can never
    /// be resurrected by accident later.
    pub fn save(&self, skill: &Skill, previous_name: Option<&str>) -> Result<(), SkillError> {
        skill.validate()?;
        // Editing a skill in place is the one case where the name already existing is
        // expected; creating, or renaming *onto* another skill, would silently replace it.
        let editing_in_place = previous_name == Some(skill.name.as_str());
        if !editing_in_place && self.exists(&skill.name) {
            return Err(SkillError::AlreadyExists(skill.name.clone()));
        }
        // The new document is committed first, so a failed write never loses the original.
        self.db.write_skill_document(&skill.name, &skill.to_markdown()).map_err(SkillError::from)?;
        if let Some(previous) = previous_name.filter(|previous| *previous != skill.name) {
            self.db.remove_skill_document(previous).map_err(SkillError::from)?;
            self.rename_in_settings(previous, &skill.name)?;
        }
        Ok(())
    }

    /// Delete a skill: its document, and its name from the enablement.
    pub fn delete(&self, name: &str) -> Result<(), SkillError> {
        validate_name(name)?;
        self.db.remove_skill_document(name).map_err(SkillError::from)?;
        let mut settings = self.settings()?;
        if settings.enabled.remove(name) {
            self.db.save_skills_settings(&settings).map_err(SkillError::from)?;
        }
        Ok(())
    }

    // --- pending suggestions --------------------------------------------------

    /// The staged agent proposals, newest first.
    pub fn pending(&self) -> Vec<PendingSkill> {
        self.db.list_pending_skills()
    }

    /// Stage an agent proposal. It never joins the library until approved.
    pub fn suggest(&self, proposal: &PendingSkill) -> Result<(), SkillError> {
        validate_name(&proposal.name)?;
        validate_description(&proposal.description)?;
        if proposal.instructions.trim().is_empty() {
            return Err(SkillError::EmptyInstructions);
        }
        if self.exists(&proposal.name) {
            return Err(SkillError::AlreadyExists(proposal.name.clone()));
        }
        if self.pending().iter().any(|pending| pending.name == proposal.name) {
            return Err(SkillError::AlreadyExists(format!("{} (already pending review)", proposal.name)));
        }
        self.db.save_pending_skill(proposal).map_err(SkillError::from)
    }

    /// Promote a pending proposal into the library (optionally with the operator's edits) and
    /// enable it — the spec's "becomes an official skill" path.
    pub fn approve(&self, name: &str, edited: Option<Skill>) -> Result<Skill, SkillError> {
        let proposal = self
            .pending()
            .into_iter()
            .find(|pending| pending.name == name)
            .ok_or_else(|| SkillError::Unavailable(name.to_string()))?;
        let skill = match edited {
            Some(skill) => skill,
            None => skill_from_proposal(&proposal),
        };
        // An approved suggestion is an agent-authored skill: record where it came from.
        let skill = skill.with_origin(SkillOrigin::Agent);
        // Approving under a new name creates that skill (the proposal is the draft).
        self.save(&skill, Some(name))?;
        self.db.remove_pending_skill(name).map_err(SkillError::from)?;
        self.set_enabled(&skill.name, true)?;
        Ok(skill)
    }

    /// Discard a pending proposal. The library is untouched (spec §3.2).
    pub fn reject(&self, name: &str) -> Result<(), SkillError> {
        validate_name(name)?;
        self.db.remove_pending_skill(name).map_err(SkillError::from)
    }

    // --- internals ------------------------------------------------------------

    /// Read and parse the skill whose layout-derived name is `name`.
    fn read(&self, name: &str) -> Result<Skill, SkillError> {
        let document = self
            .db
            .skill_documents()
            .into_iter()
            .find(|document| document.name == name)
            .ok_or_else(|| SkillError::Unavailable(name.to_string()))?;
        let text = self.db.read_skill_document(&document).map_err(SkillError::from)?;
        let skill = parse_skill(&document.name, &text)?;
        // A document is validated as a whole: a bad description would break the catalog.
        validate_description(&skill.description)?;
        if skill.body.trim().is_empty() {
            return Err(SkillError::Malformed { name: name.to_string(), reason: "it has no instruction body".to_string() });
        }
        Ok(skill)
    }

    /// Whether any skill file answers to `name` (valid or not).
    fn exists(&self, name: &str) -> bool {
        self.db.skill_documents().iter().any(|document| document.name == name)
    }

    /// Carry an enabled name across a rename.
    fn rename_in_settings(&self, previous: &str, name: &str) -> Result<(), SkillError> {
        let mut settings = self.settings()?;
        if settings.enabled.remove(previous) {
            settings.enabled.insert(name.to_string());
            self.db.save_skills_settings(&settings).map_err(SkillError::from)?;
        }
        Ok(())
    }
}

/// A [`DatabaseError`] becomes an `Io` failure, keeping the path the database's own message
/// names (the operator needs the file, the model needs the sentence).
impl From<DatabaseError> for SkillError {
    fn from(err: DatabaseError) -> Self {
        SkillError::Io { reason: err.to_string() }
    }
}
