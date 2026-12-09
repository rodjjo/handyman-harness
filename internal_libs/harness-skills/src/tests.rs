//! Tests for the skills capability: the document format, the store's layout and its global
//! enablement, the catalog block the model reads, and the two tools.

use std::path::PathBuf;

use harness_client::tools::CallerContext;

use crate::catalog::{render_loaded, SkillCatalog};
use crate::model::{is_valid_name, parse_skill, Skill, SkillOrigin};
use crate::store::{skill_from_proposal, PendingSkill, SkillStore};
use crate::tool::{skill_suggest_tool, skill_tool, SKILL_TOOL_NAME};

/// A fresh scratch database directory (AGENTS.md: scratch lives under `temp/`, and a test
/// that cleans up after itself may use the OS temp dir).
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-skills-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A store whose `skills/` directory exists, so a test can drop a markdown document in place
/// (the store itself creates the directory on its first write).
fn store_with_library(root: &std::path::Path) -> SkillStore {
    let store = SkillStore::new(harness_database::Database::new(root).expect("db"));
    std::fs::create_dir_all(store.skills_dir()).expect("skills dir");
    store
}

fn document(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n")
}

// --- the document format -----------------------------------------------------

#[test]
fn a_document_round_trips_through_frontmatter() {
    let mut skill = Skill::new("database-migration", "PostgreSQL schema updates and rollback checks.", "1. Verify the connection.\n2. Apply migrations.");
    skill.when_to_use = Some("Use when touching /migrations.".to_string());
    let skill = skill.with_origin(SkillOrigin::Agent);
    let text = skill.to_markdown();
    assert!(text.starts_with("---\n"), "{text}");
    assert!(text.contains("name: database-migration"));
    assert!(text.contains("whenToUse: Use when touching /migrations."));
    assert!(text.contains("  origin: agent"));

    let parsed = parse_skill("ignored", &text).expect("parses");
    assert_eq!(parsed, skill, "the document round-trips");
    assert_eq!(parsed.origin(), SkillOrigin::Agent);
}

#[test]
fn frontmatter_may_omit_the_name_but_never_the_description() {
    // The filesystem is the fallback for the name (a hand-written `skills/<name>/SKILL.md`
    // needs no ceremony)…
    let parsed = parse_skill("from-the-path", "---\ndescription: A perfectly good summary here.\n---\n\nDo the thing.\n").expect("parses");
    assert_eq!(parsed.name, "from-the-path");
    // …but a description is what routes to the skill, so it cannot be inferred.
    let err = parse_skill("x", "---\nname: x\n---\n\nBody.\n").unwrap_err();
    assert!(err.to_string().contains("no description"), "{err}");
    // A document without frontmatter, or with an unclosed one, is malformed.
    assert!(parse_skill("x", "no frontmatter here\n").is_err());
    assert!(parse_skill("x", "---\nname: x\ndescription: A long enough summary.\n\nBody.\n").is_err());
}

#[test]
fn scalar_quoting_keeps_tricky_values_intact() {
    // A description that looks like a number, or contains a colon, must survive the round
    // trip unchanged (it is re-parsed as YAML on the next scan).
    for description in ["1234567890", "Use when touching: migrations", "  padded  ", "true or false?"] {
        let skill = Skill::new("tricky", description, "Body.");
        let parsed = parse_skill("tricky", &skill.to_markdown()).expect("parses");
        assert_eq!(parsed.description, description.trim(), "round-trips: {description:?}");
    }
}

#[test]
fn names_are_kebab_case() {
    for valid in ["a", "read", "code-review", "deploy-2-staging", "x1-y2"] {
        assert!(is_valid_name(valid), "{valid} should be valid");
    }
    for invalid in ["", "-lead", "trail-", "double--hyphen", "UPPER", "under_score", "dot.name", "space name", "ünicode"] {
        assert!(!is_valid_name(invalid), "{invalid} should be invalid");
    }
    // The length cap keeps a name usable as a directory and in the catalog line.
    assert!(!is_valid_name(&"a".repeat(65)));
}

// --- the store ---------------------------------------------------------------

#[test]
fn the_store_discovers_bundles_and_flat_files() {
    let root = scratch("discover");
    let store = store_with_library(&root);

    // A directory bundle with resources beside its document.
    let bundle = store.skills_dir().join("database-migration");
    std::fs::create_dir_all(bundle.join("scripts")).unwrap();
    std::fs::write(bundle.join("SKILL.md"), document("database-migration", "Schema updates and rollback checks.", "Step one.")).unwrap();
    std::fs::write(bundle.join("scripts/validate.sh"), "#!/bin/sh\n").unwrap();
    // A flat single-file skill.
    std::fs::write(store.skills_dir().join("api-contract-test.md"), document("api-contract-test", "OpenAPI endpoint verification suite.", "Run the suite.")).unwrap();
    // A stray note is not a skill.
    std::fs::write(store.skills_dir().join("notes.txt"), "scratch").unwrap();

    let inventory = store.inventory();
    let names: Vec<&str> = inventory.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["api-contract-test", "database-migration"], "both layouts, by name");
    assert!(inventory.iter().any(|entry| entry.name == "api-contract-test" && !entry.bundle));
    assert!(inventory.iter().any(|entry| entry.name == "database-migration" && entry.bundle));
    assert!(inventory.iter().all(|entry| !entry.enabled), "nothing is enabled by default");
    // The inventory carries each document's body: the tab's editor opens a skill from the
    // entry it just listed, so it can neither need a second read nor edit stale text.
    let flat = inventory.iter().find(|entry| entry.name == "api-contract-test").expect("listed");
    assert!(flat.body.contains("Run the suite."), "the body travels with the entry: {:?}", flat.body);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_malformed_skill_is_listed_with_a_warning_and_cannot_be_enabled() {
    // One broken file must not take the library down (spec §2.1): the tab shows it, the
    // catalog never sees it.
    let root = scratch("malformed");
    let store = store_with_library(&root);
    std::fs::write(store.skills_dir().join("broken.md"), "---\nname: broken\n---\n\nNo description.\n").unwrap();
    std::fs::write(store.skills_dir().join("fine.md"), document("fine", "A perfectly good summary here.", "Do it.")).unwrap();

    let inventory = store.inventory();
    let broken = inventory.iter().find(|entry| entry.name == "broken").expect("listed");
    assert!(broken.warning.as_deref().unwrap_or_default().contains("no description"), "{broken:?}");
    assert!(!broken.enabled);
    assert!(broken.body.is_empty(), "there is nothing an editor could open");

    // …and enabling it fails with the reason, rather than publishing a skill that cannot load.
    let err = store.set_enabled("broken", true).unwrap_err();
    assert!(err.to_string().contains("no description"), "{err}");

    let catalog = SkillCatalog::new(store.clone());
    assert_eq!(catalog.summaries().len(), 0, "nothing enabled yet");
    store.set_enabled("fine", true).unwrap();
    let summaries = catalog.summaries();
    assert_eq!(summaries.len(), 1, "the valid skill is unaffected");
    assert_eq!(summaries[0].name, "fine");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn enablement_is_global_and_survives_a_reopen() {
    let root = scratch("enablement");
    let store = store_with_library(&root);
    std::fs::write(store.skills_dir().join("one.md"), document("one", "The first skill's summary.", "One.")).unwrap();
    std::fs::write(store.skills_dir().join("two.md"), document("two", "The second skill's summary.", "Two.")).unwrap();

    // There is one enabled set for the whole deployment: enabling a skill is not scoped to a
    // workspace, so every session sees the same library.
    store.set_enabled("one", true).unwrap();
    store.set_enabled("two", true).unwrap();
    let reopened = store_with_library(&root);
    assert_eq!(reopened.enabled_names().into_iter().collect::<Vec<_>>(), ["one", "two"]);

    reopened.set_enabled("one", false).unwrap();
    assert_eq!(reopened.enabled_names().into_iter().collect::<Vec<_>>(), ["two"]);
    // The enablement is YAML beside the library (not inside it), written by harness-database.
    assert!(root.join("skills-settings.yml").is_file());
    let text = std::fs::read_to_string(root.join("skills-settings.yml")).unwrap();
    assert!(text.contains("two"), "a readable YAML document: {text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn saving_editing_renaming_and_deleting() {
    let root = scratch("save");
    let store = store_with_library(&root);
    let skill = Skill::new("first", "The first skill's summary.", "Body one.");

    store.save(&skill, None).unwrap();
    assert!(store.skills_dir().join("first/SKILL.md").is_file(), "saved as a bundle");
    // Creating over an existing name is refused (the operator would lose a skill silently).
    assert!(store.save(&skill, None).is_err());

    // Editing in place is allowed and preserves the enablement.
    store.set_enabled("first", true).unwrap();
    let edited = Skill::new("first", "An edited summary for the skill.", "Body two.");
    store.save(&edited, Some("first")).unwrap();
    assert_eq!(store.load("first").unwrap().body.trim(), "Body two.");
    assert!(store.enabled_names().contains("first"));

    // Renaming moves the bundle, keeps the skill readable, and carries the enablement with
    // the new identity (a rename is global; every workspace follows).
    let renamed = Skill::new("second", "An edited summary for the skill.", "Body two.");
    store.save(&renamed, Some("first")).unwrap();
    assert!(!store.skills_dir().join("first").exists(), "the old bundle is gone");
    assert_eq!(store.load("second").unwrap().name, "second");
    assert!(store.enabled_names().contains("second"), "the toggle follows the rename");
    assert!(!store.enabled_names().contains("first"));

    // Deleting removes it and forgets the toggle everywhere.
    store.delete("second").unwrap();
    assert!(store.load("second").is_err());
    assert!(store.enabled_names().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn proposals_are_staged_and_promoted_or_discarded() {
    let root = scratch("pending");
    let store = store_with_library(&root);
    let proposal = PendingSkill {
        name: "docker-multi-stage-build".into(),
        description: "Optimized multi-stage Dockerfile workflow.".into(),
        when_to_use: Some("Use when containerizing a service.".into()),
        instructions: "1. Build the builder stage.\n2. Copy the artefact.".into(),
        rationale: Some("Discovered while shrinking an image.".into()),
        generated: "2026-09-13 00:00:00 UTC".into(),
    };
    store.suggest(&proposal).unwrap();
    assert!(store.pending_dir().join("docker-multi-stage-build.yml").is_file(), "staged as YAML");
    assert_eq!(store.pending().len(), 1);
    assert_eq!(store.pending()[0].rationale.as_deref(), Some("Discovered while shrinking an image."));
    // A second proposal with the same name is refused while the first awaits review.
    assert!(store.suggest(&proposal).is_err());

    // Proposals are not skills: the library is untouched until approval.
    assert!(store.load("docker-multi-stage-build").is_err());

    assert_eq!(skill_from_proposal(&proposal).origin(), SkillOrigin::Agent);
    // Approval writes the bundle, clears the staging file and enables it for the workspace.
    let approved = store.approve("docker-multi-stage-build", None).unwrap();
    assert_eq!(approved.origin(), SkillOrigin::Agent, "an approved suggestion is marked as one");
    assert!(store.skills_dir().join("docker-multi-stage-build/SKILL.md").is_file());
    assert!(store.pending().is_empty(), "the staging file is gone");
    assert!(store.enabled_names().contains("docker-multi-stage-build"), "enabled by default");

    // Rejection only clears the staging area.
    let second = PendingSkill { name: "reject-me".into(), ..proposal.clone() };
    store.suggest(&second).unwrap();
    store.reject("reject-me").unwrap();
    assert!(store.pending().is_empty());
    assert!(store.load("reject-me").is_err(), "no skill was created");
    let _ = std::fs::remove_dir_all(&root);
}

// --- the catalog and the injected block --------------------------------------

#[test]
fn the_catalog_block_lists_only_enabled_skills() {
    let root = scratch("catalog");
    let store = store_with_library(&root);
    std::fs::write(store.skills_dir().join("on.md"), document("on", "An enabled skill's summary.", "Do it.")).unwrap();
    std::fs::write(store.skills_dir().join("off.md"), document("off", "A disabled skill's summary.", "Don't.")).unwrap();
    store.set_enabled("on", true).unwrap();

    let catalog = SkillCatalog::new(store);
    let block = catalog.catalog_block().expect("a block");
    assert!(block.starts_with("<system-reminder>\n"), "{block}");
    assert!(block.contains("<available_skills>"));
    assert!(block.contains("- `on`: An enabled skill's summary."));
    assert!(!block.contains("off"), "a disabled skill is invisible: {block}");
    assert!(block.contains("call the `skill` tool"), "it names the loader: {block}");
    assert!(block.contains("do not infer or follow a skill's instructions until it has been loaded"));
    // The block is about the library, not about a workspace: there is only one of it.
    assert!(!block.contains("workspace"), "the model is not told about a workspace scope: {block}");

    // With nothing enabled the block is omitted entirely (no empty catalog). Since the
    // enablement is global, "nothing enabled" means a *different deployment*, not a different
    // workspace of this one.
    let other = scratch("catalog-empty");
    let empty = SkillCatalog::new(store_with_library(&other));
    assert!(empty.catalog_block().is_none());
    let _ = std::fs::remove_dir_all(&other);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn loading_returns_the_document_and_its_resource_base() {
    let root = scratch("load");
    let store = store_with_library(&root);
    let bundle = store.skills_dir().join("migrations");
    std::fs::create_dir_all(bundle.join("scripts")).unwrap();
    std::fs::write(bundle.join("SKILL.md"), document("migrations", "Schema updates and rollback checks.", "1. Run scripts/validate.sh")).unwrap();
    store.set_enabled("migrations", true).unwrap();

    let catalog = SkillCatalog::new(store);
    let loaded = catalog.load("migrations").expect("enabled");
    assert_eq!(loaded.skill.name, "migrations");
    assert_eq!(loaded.base_dir, bundle.display().to_string(), "relative resources resolve against the bundle");
    let rendered = render_loaded(&loaded);
    assert!(rendered.starts_with("<skill_content name=\"migrations\">"), "{rendered}");
    assert!(rendered.contains("<skill_resources>\nBase directory for this skill: "));
    assert!(rendered.contains("<skill_instructions>\n1. Run scripts/validate.sh"));
    assert!(rendered.ends_with("</skill_content>"), "{rendered}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn loading_a_disabled_unknown_or_pending_skill_explains_itself() {
    let root = scratch("refuse");
    let store = store_with_library(&root);
    std::fs::write(store.skills_dir().join("off.md"), document("off", "A disabled skill's summary.", "Body.")).unwrap();
    store
        .suggest(&PendingSkill {
            name: "waiting".into(),
            description: "A proposal awaiting review.".into(),
            when_to_use: None,
            instructions: "Body.".into(),
            rationale: None,
            generated: String::new(),
        })
        .unwrap();

    // The library can read any skill (the Skills tab edits a disabled one)…
    assert!(store.load("off").is_ok());
    // …but the catalog refuses everything that is not enabled.
    let catalog = SkillCatalog::new(store);
    assert_eq!(catalog.load("off").unwrap_err().kind(), "SKILL_DISABLED");
    assert_eq!(catalog.load("nope").unwrap_err().kind(), "SKILL_UNAVAILABLE");
    // Both wear the sentence the spec pins (grounding table): the machine code distinguishes
    // them, the model-facing wording does not.
    let disabled = catalog.load("off").unwrap_err().to_string();
    assert_eq!(disabled, "skill \"off\" is unknown, disabled, or not available in this workspace");
    let unknown = catalog.load("nope").unwrap_err().to_string();
    assert_eq!(unknown, "skill \"nope\" is unknown, disabled, or not available in this workspace");
    // A staged proposal is never executable, whatever the enablement says.
    let pending = catalog.load("waiting").unwrap_err();
    assert_eq!(pending.kind(), "SKILL_PENDING_APPROVAL");
    assert!(pending.to_string().contains("pending user review"), "{pending}");
    let _ = std::fs::remove_dir_all(&root);
}

// --- the tools ---------------------------------------------------------------

/// The catalog a tool holds: one handle over the store, shared by every caller.
fn catalog(root: &std::path::Path) -> SkillCatalog {
    SkillCatalog::new(store_with_library(root))
}

async fn call(tool: &harness_client::tools::Tool, args: serde_json::Value) -> Result<String, harness_client::tools::ToolError> {
    tool.spawn("call-1".to_string(), args, CallerContext::human_session("s1")).await
}

#[tokio::test]
async fn the_skill_tool_loads_an_enabled_skill_and_refuses_the_rest() {
    let root = scratch("tool-load");
    let store = store_with_library(&root);
    std::fs::write(store.skills_dir().join("on.md"), document("on", "An enabled skill's summary.", "Do the thing.")).unwrap();
    std::fs::write(store.skills_dir().join("off.md"), document("off", "A disabled skill's summary.", "Do not.")).unwrap();
    store.set_enabled("on", true).unwrap();
    let tool = skill_tool(catalog(&root));

    let loaded = call(&tool, serde_json::json!({ "name": "on" })).await.expect("loads");
    assert!(loaded.contains("<skill_content name=\"on\">"), "{loaded}");
    assert!(loaded.contains("Do the thing."));

    // Everything else is content the model can read and act on — never an infra error.
    let disabled = call(&tool, serde_json::json!({ "name": "off" })).await.unwrap_err();
    assert!(disabled.to_string().contains("is unknown, disabled, or not available"), "{disabled}");
    let unknown = call(&tool, serde_json::json!({ "name": "nope" })).await.unwrap_err();
    assert!(unknown.to_string().contains("is unknown, disabled, or not available"), "{unknown}");
    let missing = call(&tool, serde_json::json!({})).await.unwrap_err();
    assert!(missing.to_string().contains("missing required string argument"), "{missing}");

    // Skills are global: a caller in *any* session (even an unknown one) gets the same
    // library, because there is no per-session or per-workspace slice that could be missing.
    let other = tool.spawn("call-2".to_string(), serde_json::json!({ "name": "on" }), CallerContext::human_session("other")).await;
    assert!(other.expect("global").contains("Do the thing."));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_suggest_tool_validates_stages_and_never_grants_instructions() {
    let root = scratch("tool-suggest");
    let store = store_with_library(&root);
    let tool = skill_suggest_tool(catalog(&root));
    let good = serde_json::json!({
        "name": "docker-multi-stage-build",
        "description": "Optimized multi-stage Dockerfile workflow.",
        "whenToUse": "Use when containerizing a service.",
        "instructions": "1. Build the builder stage.\n2. Copy the artefact.",
        "rationale": "Shrinks the final image.",
    });
    let response = call(&tool, good.clone()).await.expect("stages");
    let parsed: serde_json::Value = serde_json::from_str(&response).expect("JSON payload");
    assert_eq!(parsed["status"], "pending_approval");
    assert_eq!(parsed["name"], "docker-multi-stage-build");
    assert!(parsed["message"].as_str().unwrap().contains("unapproved state"));
    assert!(store.pending_dir().join("docker-multi-stage-build.yml").is_file(), "staged on disk as YAML");

    // The proposal is not loadable while it waits for a human.
    let loader = skill_tool(catalog(&root));
    let pending = call(&loader, serde_json::json!({ "name": "docker-multi-stage-build" })).await.unwrap_err();
    assert!(pending.to_string().contains("pending user review"), "{pending}");

    // The spec's validation messages, one per invariant.
    let bad_name = call(&tool, serde_json::json!({ "name": "Not-Kebab", "description": "A long enough summary.", "instructions": "Body." })).await.unwrap_err();
    assert!(bad_name.to_string().contains("must be lowercase alphanumeric with single hyphens"), "{bad_name}");
    let short = call(&tool, serde_json::json!({ "name": "too-short", "description": "tiny", "instructions": "Body." })).await.unwrap_err();
    assert!(short.to_string().contains("Description must be between 10 and 300 characters"), "{short}");
    let empty_body = call(&tool, serde_json::json!({ "name": "no-body", "description": "A long enough summary.", "instructions": "   " })).await.unwrap_err();
    assert!(empty_body.to_string().contains("instructions cannot be empty"), "{empty_body}");
    let blank_when = call(
        &tool,
        serde_json::json!({ "name": "blank-when", "description": "A long enough summary.", "instructions": "Body.", "whenToUse": "  " }),
    )
    .await
    .unwrap_err();
    assert!(blank_when.to_string().contains("When to use cannot be empty"), "{blank_when}");
    // …and a duplicate conflicts with the staged one.
    let duplicate = call(&tool, good).await.unwrap_err();
    assert!(duplicate.to_string().contains("already pending review"), "{duplicate}");
    let named = skill_tool(catalog(&root));
    assert_eq!(named.name(), SKILL_TOOL_NAME);
    let _ = std::fs::remove_dir_all(&root);
}
