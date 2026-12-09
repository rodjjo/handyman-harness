//! The two model-facing tools: `skill` (load one) and `skill_suggest` (propose one).
//!
//! Both hold a [`SkillCatalog`] handle directly — the library is **global**, so there is no
//! per-session (or per-workspace) lookup to resolve: every session sees the same skills. What
//! the caller *is* still matters to the surrounding system (the tools run as ordinary,
//! session-attributed calls), but no fence is built out of the session id here.
//!
//! `skill` never trusts the catalog block the model saw: it re-checks that the skill exists
//! *and* is enabled *now* (the operator may have toggled it mid-turn) and returns the full
//! document from disk. `skill_suggest` writes only to the pending area, so the model can
//! propose but never grant itself instructions.

use std::sync::Arc;

use harness_client::tools::{Tool, ToolError, ToolOptions};
use serde_json::Value;

use crate::catalog::{render_loaded, SkillCatalog};
use crate::error::SkillError;
use crate::model::Skill;
use crate::store::PendingSkill;

/// The registered name of the loader tool.
pub const SKILL_TOOL_NAME: &str = "skill";
/// The registered name of the suggestion tool.
pub const SKILL_SUGGEST_TOOL_NAME: &str = "skill_suggest";

/// Turn a [`SkillError`] into the tool error the model reads.
///
/// Every failure is *content*, not an infrastructure error: the model is meant to read the
/// sentence and try something else (name another skill, wait for review, or drop it).
fn tool_error(tool: &str, err: SkillError) -> ToolError {
    ToolError::new(tool, err.to_string())
}

/// The `skill` loader tool (spec §4.2).
///
/// Every call awaits the shared catalog's own read of the disk, so the answer is the library
/// as it is *now* — an edit or a toggle the operator made after the prompt was composed is
/// honoured by the next call within the same turn.
pub fn skill_tool(catalog: SkillCatalog) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": {
                "type": "string",
                "description": "The exact name of an enabled skill from the <available_skills> catalog (e.g. 'database-migration')."
            }
        }
    });
    let description = "Load a skill's full instructions into the conversation. The available skills are listed with \
        their summaries in the session catalog; call this with one of those exact names when the task matches its \
        description. The result carries the skill's complete procedure and the base directory its relative resource \
        paths resolve against. Load every applicable skill before starting the task."
        .to_string();
    Tool::builder(SKILL_TOOL_NAME, Some(description), parameters)
        .short_system_prompt("load a matching skill with this tool before starting work when the task matches one of the catalog descriptions.")
        .options(ToolOptions { parallel: true, ..Default::default() })
        .handler(Arc::new(move |_ctx, args| {
            let catalog = catalog.clone();
            Box::pin(async move {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| ToolError::new(SKILL_TOOL_NAME, "missing required string argument \"name\""))?
                    .to_string();
                let loaded = catalog.load(&name).map_err(|err| tool_error(SKILL_TOOL_NAME, err))?;
                Ok(render_loaded(&loaded))
            })
        }))
}

/// The `skill_suggest` proposal tool (spec §4.3).
pub fn skill_suggest_tool(catalog: SkillCatalog) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["name", "description", "instructions"],
        "properties": {
            "name": {
                "type": "string",
                "description": "Unique, kebab-case identifier for the skill (e.g. 'docker-multi-stage-build'). Must consist only of lowercase alphanumeric characters and single hyphens."
            },
            "description": {
                "type": "string",
                "description": "Concise summary (1-2 sentences) explaining what this skill accomplishes and when the agent should include it. This text will be exposed to the agent catalog once approved and enabled."
            },
            "whenToUse": {
                "type": "string",
                "description": "Optional heuristic or conditional criteria clarifying edge cases where this skill applies over alternatives."
            },
            "instructions": {
                "type": "string",
                "description": "Complete procedural instructions in markdown format, including ordered checklists, tool execution guidelines, and safety constraints."
            },
            "rationale": {
                "type": "string",
                "description": "Brief explanation of why this skill is being suggested and the specific recurring workflow or problem it solves."
            }
        }
    });
    let description = "Propose a new reusable operational skill based on repeatable procedures \
        discovered during execution. The proposed skill is created in an unapproved pending state and displayed in the \
        Notebook Skills Tab for human review and approval. It is NOT added to the agent catalog until approved by the user."
        .to_string();
    Tool::builder(SKILL_SUGGEST_TOOL_NAME, Some(description), parameters)
        .short_system_prompt("propose a reusable procedure you discovered with this tool instead of assuming it will exist next session.")
        .options(ToolOptions { parallel: true, ..Default::default() })
        .handler(Arc::new(move |_ctx, args| {
            let catalog = catalog.clone();
            Box::pin(async move {
                // A blank (or absent) field is not reported as "missing": the spec pins one
                // message per invariant, and the validation below is what owns them — so a
                // blank name is an invalid name, a blank description is an out-of-range
                // description, and a blank body is an empty body.
                let text_arg = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
                let name = text_arg("name");
                let description = text_arg("description");
                // The body is markdown: keep it as given (the validation trims to test it).
                let instructions = args.get("instructions").and_then(Value::as_str).unwrap_or_default().to_string();
                // An explicitly blank `whenToUse` is a mistake worth reporting (spec §4.3);
                // an absent one is simply omitted.
                let when_to_use = match args.get("whenToUse").and_then(Value::as_str) {
                    Some(text) if text.trim().is_empty() => {
                        return Err(tool_error(SKILL_SUGGEST_TOOL_NAME, SkillError::EmptyWhenToUse))
                    }
                    Some(text) => Some(text.trim().to_string()),
                    None => None,
                };
                let rationale = args
                    .get("rationale")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);

                // The proposal is validated against the same rules an accepted skill would
                // have to satisfy, so approval cannot fail on a shape the tool accepted.
                let proposal = PendingSkill {
                    name,
                    description,
                    when_to_use,
                    instructions,
                    rationale,
                    generated: now_stamp(),
                };
                let staged = catalog.suggest(&proposal).map_err(|err| tool_error(SKILL_SUGGEST_TOOL_NAME, err))?;
                Ok(serde_json::json!({
                    "status": "pending_approval",
                    "name": staged.name,
                    "message": format!(
                        "Skill proposal '{}' created successfully in an unapproved state. It has been submitted to the Notebook Skills Tab for human review and approval.",
                        staged.name
                    ),
                })
                .to_string())
            })
        }))
}

/// Both model-facing skill tools, over one catalog handle.
pub fn skill_tools(catalog: SkillCatalog) -> Vec<Tool> {
    vec![skill_tool(catalog.clone()), skill_suggest_tool(catalog)]
}

/// A skill built from raw proposal arguments (used by the httpd approval path and tests).
pub fn skill_from_parts(name: &str, description: &str, when_to_use: Option<&str>, instructions: &str) -> Skill {
    let mut skill = Skill::new(name, description, instructions);
    skill.when_to_use = when_to_use.map(str::to_string).filter(|text| !text.trim().is_empty());
    skill
}

/// `YYYY-MM-DD HH:MM:SS UTC`, the stamp the review card shows.
///
/// Deliberately dependency-free (the harness formats its own dates elsewhere too): the
/// stamp is display metadata, and a clock that is off by a leap second is not worth a
/// chrono dependency in this crate.
fn now_stamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = secs / 86_400;
    let time_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60,
    )
}

/// Days since the Unix epoch → (year, month, day), Howard Hinnant's civil-from-days.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
