//! The **Skills API**: the Notebook Skills tab's REST surface.
//!
//! Skills are a **global** feature — one library, one enablement, available to every session
//! whatever workspace it works in — so no endpoint names a workspace and every one answers
//! the same body: the inventory plus the pending queue. One shape means the tab never has to
//! merge a mutation's result into its state; it just renders what the backend says is true.
//!
//! Nothing here touches a session or the agent loop: enabling a skill changes the *catalog*
//! the next turn carries, and editing one changes what a later `skill` call serves.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;

use harness_skills::{Skill, SkillStore};

use crate::SessionHub;

/// `GET /api/skills` — the inventory and the pending queue.
pub(crate) async fn api_skills(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    Json(skills_body(hub.skills()))
}

/// `POST /api/skills` — create a skill, or save an edit to one.
pub(crate) async fn api_save_skill(
    State(hub): State<SessionHub>,
    Json(req): Json<SaveSkillRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let skill = Skill {
        name: req.name.trim().to_string(),
        description: req.description.trim().to_string(),
        when_to_use: req.when_to_use.map(|text| text.trim().to_string()).filter(|text| !text.is_empty()),
        metadata: req.metadata.unwrap_or_default(),
        body: req.instructions,
    };
    let previous = req.previous_name.as_deref().map(str::trim).filter(|name| !name.is_empty());
    hub.skills().save(&skill, previous).map_err(bad_request)?;
    Ok(Json(skills_body(hub.skills())))
}

/// `DELETE /api/skills/{name}` — delete a skill.
pub(crate) async fn api_delete_skill(
    State(hub): State<SessionHub>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.skills().delete(&name).map_err(bad_request)?;
    Ok(Json(skills_body(hub.skills())))
}

/// `POST /api/skills/{name}/enabled` — the tab's toggle.
pub(crate) async fn api_set_skill_enabled(
    State(hub): State<SessionHub>,
    Path(name): Path<String>,
    Json(req): Json<SkillToggleRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.skills().set_enabled(&name, req.enabled).map_err(bad_request)?;
    Ok(Json(skills_body(hub.skills())))
}

/// `POST /api/skills/pending/{name}/approve` — promote a proposal into the library.
///
/// The review card lets the operator adjust the wording first, so the body carries the
/// (optionally edited) skill; a missing field falls back to the proposal's own text.
pub(crate) async fn api_approve_skill(
    State(hub): State<SessionHub>,
    Path(name): Path<String>,
    Json(req): Json<ApproveSkillRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let store = hub.skills();
    let proposal = store
        .pending()
        .into_iter()
        .find(|pending| pending.name == name)
        .ok_or_else(|| bad_request(harness_skills::SkillError::Unavailable(name.clone())))?;
    let edited = req.has_edits().then(|| Skill {
        name: req.name.as_deref().map(str::trim).filter(|text| !text.is_empty()).unwrap_or(proposal.name.as_str()).to_string(),
        description: req
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(proposal.description.as_str())
            .to_string(),
        when_to_use: req.when_to_use.or(proposal.when_to_use.clone()),
        metadata: Default::default(),
        body: req.instructions.unwrap_or(proposal.instructions.clone()),
    });
    store.approve(&name, edited).map_err(bad_request)?;
    Ok(Json(skills_body(hub.skills())))
}

/// `POST /api/skills/pending/{name}/reject` — discard a proposal.
pub(crate) async fn api_reject_skill(
    State(hub): State<SessionHub>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.skills().reject(&name).map_err(bad_request)?;
    Ok(Json(skills_body(hub.skills())))
}

/// The JSON body every skills endpoint answers with.
///
/// It is the whole library — the enablement is global, so there is no "this workspace's
/// slice" to narrow it to.
fn skills_body(store: SkillStore) -> serde_json::Value {
    let inventory = store.inventory();
    let pending = store.pending();
    let enabled = inventory.iter().filter(|entry| entry.enabled).count();
    serde_json::json!({
        "status": "ok",
        "skills": inventory,
        "pending": pending,
        "enabled": enabled,
    })
}

/// A skill failure becomes a `400` with the sentence the tab shows.
fn bad_request(err: harness_skills::SkillError) -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "status": "error", "error": err.to_string() })))
}

/// `POST /api/skills`'s body.
#[derive(Debug, Deserialize)]
pub(crate) struct SaveSkillRequest {
    /// The skill's name as edited (a rename when it differs from `previousName`).
    pub name: String,
    /// The name the skill had before the edit, when it changed.
    #[serde(default, rename = "previousName")]
    pub previous_name: Option<String>,
    /// The catalog summary.
    pub description: String,
    /// The optional selection heuristics.
    #[serde(default, rename = "whenToUse")]
    pub when_to_use: Option<String>,
    /// The instruction body (markdown).
    pub instructions: String,
    /// Author metadata, when the tab carries any.
    #[serde(default)]
    pub metadata: Option<std::collections::BTreeMap<String, String>>,
}

/// `POST /api/skills/{name}/enabled`'s body.
#[derive(Debug, Deserialize)]
pub(crate) struct SkillToggleRequest {
    /// On or off.
    #[serde(default)]
    pub enabled: bool,
}

/// `POST /api/skills/pending/{name}/approve`'s body: whatever the operator edited in the
/// review card (absent fields keep the proposal's text).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ApproveSkillRequest {
    /// An edited name.
    #[serde(default)]
    pub name: Option<String>,
    /// An edited summary.
    #[serde(default)]
    pub description: Option<String>,
    /// Edited selection heuristics.
    #[serde(default, rename = "whenToUse")]
    pub when_to_use: Option<String>,
    /// Edited instructions.
    #[serde(default)]
    pub instructions: Option<String>,
}

impl ApproveSkillRequest {
    /// Whether the operator changed anything (an untouched card approves the proposal as-is).
    fn has_edits(&self) -> bool {
        self.name.is_some() || self.description.is_some() || self.when_to_use.is_some() || self.instructions.is_some()
    }
}
