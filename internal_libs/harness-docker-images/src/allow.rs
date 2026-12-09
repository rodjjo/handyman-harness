//! The per-workspace **allow list** (requirement 12, `specs/feature-sandboxed-containers.md` §7.4).
//!
//! The switch enables the feature; this decides which images the workspace may use. Three ways to
//! write a rule, and the difference between them is deliberate:
//!
//! * a **digest** (`sha256:…`) — immutable, the strongest form: the bytes can never change under it;
//! * a **reference** (`alpine:3.20`) — recorded together with the digest it resolved to *at the moment
//!   the rule was written*. If the tag later moves, that is **reported** and the new digest is *not*
//!   allowed on its own: a moved tag silently changing what a workspace may run is exactly the
//!   surprise an allow list exists to prevent;
//! * a **repository wildcard** (`ghcr.io/owner/app/*`, or `*`) — the operator's intent is "everything
//!   in this repository", so it is resolved live against the catalogue and grows as images are pulled.
//!
//! Resolution happens on demand and answers both questions a caller has: which digests are allowed, and
//! what the operator should be told about the rules.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::digest::Digest;
use crate::image::{ImageDocument, ImageRef};
use crate::store::ImageStore;

/// One rule, in the shape the workspace document stores it: what the operator wrote, and — for a
/// reference — the digest it stood for when it was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowRule {
    /// The operator's text: `sha256:<hex>`, `name:tag`, `registry/repository/*` or `*`.
    pub rule: String,
    /// The digest a reference resolved to when the rule was written. Absent for a digest (whose text is
    /// the digest) and for a wildcard (which is resolved live).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Digest>,
}

/// What a rule's text means, once parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RuleKind {
    Digest(Digest),
    Reference(ImageRef),
    Repository(String),
}

impl AllowRule {
    /// Parse and (for a reference or a wildcard) resolve a rule against the store, recording what it
    /// stood for. This is what the settings dialog calls when the operator adds an image.
    pub fn add(store: &ImageStore, value: &str) -> Result<AllowRule, String> {
        let text = value.trim().to_string();
        match parse_kind(&text)? {
            RuleKind::Digest(digest) => Ok(AllowRule { rule: text, digest: Some(digest) }),
            RuleKind::Reference(reference) => {
                let digest = store.resolve_reference(&reference)?.ok_or_else(|| {
                    format!("no image '{reference}' is in the store, so it cannot be allowed yet — pull it first")
                })?;
                // The rule's text stays **what the operator wrote** (`alpine:3.20`, not the completed
                // `docker.io/library/alpine:3.20`): the dialog shows the rules back to them, and the
                // recorded digest — not the spelling — is what the workspace is allowed. The reference
                // is the completed one, so a bare name resolves to the image the store holds.
                Ok(AllowRule { rule: text, digest: Some(digest) })
            }
            RuleKind::Repository(_) => Ok(AllowRule { rule: text, digest: None }),
        }
    }

    /// What this rule means, or why it cannot mean anything.
    fn kind(&self) -> Result<RuleKind, String> {
        parse_kind(&self.rule)
    }

    /// The digest this rule pins, when it pins one (a digest rule, or a reference that was resolved).
    pub fn pinned(&self) -> Option<&Digest> {
        self.digest.as_ref()
    }
}

/// Parse `sha256:<hex>`, `name:tag`, `repo/*` or `*`.
fn parse_kind(text: &str) -> Result<RuleKind, String> {
    if text.is_empty() {
        return Err("an allow rule cannot be empty".to_string());
    }
    if text == "*" {
        return Ok(RuleKind::Repository("*".to_string()));
    }
    if let Some(repository) = text.strip_suffix("/*") {
        if repository.is_empty() {
            return Err("'/*' names no repository".to_string());
        }
        if repository.chars().any(|c| c.is_ascii_uppercase()) {
            return Err(format!("'{text}' has an upper-case repository name (registry repositories are lower-case)"));
        }
        return Ok(RuleKind::Repository(repository.to_string()));
    }
    // A digest rule is recognisable by its shape: `sha256:<64 hex>` or 64 bare hex characters. The
    // check comes first because a digest is also a syntactically valid (if bizarre) tag.
    let looks_like_a_digest = text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit())
        || text.starts_with(&format!("{}:", crate::digest::ALGORITHM));
    if looks_like_a_digest {
        return Ok(RuleKind::Digest(Digest::parse(text)?));
    }
    Ok(RuleKind::Reference(ImageRef::parse(text)?))
}

/// Something the operator should be told about a rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowIssue {
    /// A reference now points somewhere else than it did when the rule was written. The recorded image
    /// stays allowed; the new one does not become allowed behind the operator's back.
    Moved { reference: ImageRef, recorded: Digest, current: Digest },
    /// A reference no longer points anywhere in the store. The recorded digest is still allowed — that
    /// is what pinning means — but the rule cannot be re-resolved.
    Gone { reference: ImageRef, recorded: Digest },
}

impl AllowIssue {
    /// The sentence the front end shows, in the house style.
    pub fn sentence(&self) -> String {
        match self {
            AllowIssue::Moved { reference, recorded, current } => format!(
                "'{reference}' now points at {current} (it pointed at {recorded} when the workspace was allowed it); the allowed image is unchanged until you allow the new one"
            ),
            AllowIssue::Gone { reference, recorded } => format!(
                "'{reference}' is not in the store any more; the image the workspace was allowed ({recorded}) stays allowed while it is there"
            ),
        }
    }
}

/// The resolution of a list: the digests a workspace may use, and what to tell the operator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolution {
    /// The digests that are allowed, by every rule together.
    pub allowed: BTreeSet<Digest>,
    /// Rules that could not be re-resolved as written.
    pub issues: Vec<AllowIssue>,
}

impl Resolution {
    /// Whether an image is allowed.
    pub fn allows(&self, digest: &Digest) -> bool {
        self.allowed.contains(digest)
    }
}

/// A workspace's allow list. Empty means nothing is allowed, which is the default when the switch is
/// turned on: an explicit list is a decision, and a surprise `alpine:latest` grant is not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowList {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AllowRule>,
}

impl AllowList {
    /// An empty list.
    pub fn new() -> AllowList {
        AllowList::default()
    }

    /// Whether nothing is allowed.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The rules as the operator wrote them, for the settings dialog.
    pub fn values(&self) -> Vec<&str> {
        self.rules.iter().map(|rule| rule.rule.as_str()).collect()
    }

    /// Add a rule (idempotently, by its text).
    pub fn add(&mut self, store: &ImageStore, value: &str) -> Result<&AllowRule, String> {
        let rule = AllowRule::add(store, value)?;
        if let Some(index) = self.rules.iter().position(|existing| existing.rule == rule.rule) {
            // Re-adding a reference re-resolves it: that is how the operator *accepts* a moved tag.
            self.rules[index] = rule;
        } else {
            self.rules.push(rule);
            self.rules.sort_by(|a, b| a.rule.cmp(&b.rule));
        }
        Ok(self.rules.iter().find(|existing| existing.rule == value.trim()).expect("the rule just added"))
    }

    /// Remove a rule by its text, answering whether it was there.
    pub fn remove(&mut self, value: &str) -> bool {
        let text = value.trim();
        let before = self.rules.len();
        self.rules.retain(|rule| rule.rule != text);
        before != self.rules.len()
    }

    /// Resolve every rule against the store.
    pub fn resolve(&self, store: &ImageStore) -> Result<Resolution, String> {
        let mut resolution = Resolution::default();
        for rule in &self.rules {
            match rule.kind()? {
                RuleKind::Digest(digest) => {
                    resolution.allowed.insert(digest);
                }
                RuleKind::Reference(reference) => {
                    // The recorded digest is what is allowed. A reference the operator has not resolved
                    // yet (a hand-written document) falls back to resolving it now, which is the only
                    // sensible reading of "the workspace is allowed `alpine:3.20`".
                    let recorded = match &rule.digest {
                        Some(digest) => digest.clone(),
                        None => match store.resolve_reference(&reference)? {
                            Some(digest) => digest,
                            None => {
                                continue;
                            }
                        },
                    };
                    resolution.allowed.insert(recorded.clone());
                    match store.resolve_reference(&reference)? {
                        Some(current) if current != recorded => {
                            resolution.issues.push(AllowIssue::Moved { reference, recorded, current });
                        }
                        Some(_) => {}
                        None => resolution.issues.push(AllowIssue::Gone { reference, recorded }),
                    }
                }
                RuleKind::Repository(repository) => {
                    for image in store.images_in_repository(&repository)? {
                        resolution.allowed.insert(image.id);
                    }
                }
            }
        }
        Ok(resolution)
    }

    /// Whether one image is allowed — the question a container create asks.
    pub fn allows(&self, store: &ImageStore, image: &ImageDocument) -> Result<bool, String> {
        Ok(self.resolve(store)?.allows(&image.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageConfig, Layer, Platform};
    use crate::scratch;

    /// An image in the store, with one small layer, tagged `tag`.
    fn an_image(store: &ImageStore, tag: &str, body: &[u8]) -> ImageDocument {
        let config = store.put_blob_bytes(body).expect("a config");
        let layer_bytes = vec![1u8; 16];
        let layer = store.put_blob_bytes(&layer_bytes).expect("a layer");
        let mut document = ImageDocument::new(
            Digest::of_bytes(format!("manifest:{tag}:{body:?}").as_bytes()),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            config,
            ImageConfig::default(),
            vec![Layer { digest: layer, size: 16, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() }],
            "docker.io",
        );
        document.add_ref(ImageRef::parse(tag).expect("a reference"));
        store.put_image(&document).expect("the image");
        document
    }

    #[test]
    fn a_digest_rule_allows_that_image_and_nothing_else() {
        let root = scratch("allow-digest");
        let store = ImageStore::new(&root);
        let wanted = an_image(&store, "app:v1", b"config one");
        let other = an_image(&store, "app:v2", b"config two");
        let mut list = AllowList::new();
        list.add(&store, &wanted.id.to_string()).expect("the rule");
        assert!(list.allows(&store, &wanted).expect("the question"));
        assert!(!list.allows(&store, &other).expect("the question"));
        assert_eq!(list.values(), vec![wanted.id.to_string()]);
        let resolution = list.resolve(&store).expect("the resolution");
        assert_eq!(resolution.allowed, BTreeSet::from([wanted.id.clone()]));
        assert!(resolution.issues.is_empty());
    }

    #[test]
    fn a_reference_rule_records_the_digest_it_resolved_to() {
        let root = scratch("allow-reference");
        let store = ImageStore::new(&root);
        let image = an_image(&store, "alpine:3.20", b"config");
        let mut list = AllowList::new();
        let rule = list.add(&store, "alpine:3.20").expect("the rule").clone();
        assert_eq!(rule.rule, "alpine:3.20");
        assert_eq!(rule.pinned(), Some(&image.id), "the digest is recorded, which is what makes the rule stable");
        assert!(list.allows(&store, &image).expect("the question"));
        // The document the workspace stores is a mapping a person can read and edit.
        let text = serde_yaml::to_string(&list).expect("yaml");
        assert!(text.contains("rule: alpine:3.20"), "{text}");
        assert!(text.contains("digest: sha256:"), "{text}");
        let back: AllowList = serde_yaml::from_str(&text).expect("a list");
        assert_eq!(back, list);
    }

    #[test]
    fn a_moved_tag_is_reported_and_does_not_widen_the_list() {
        let root = scratch("allow-moved");
        let store = ImageStore::new(&root);
        let first = an_image(&store, "alpine:3.20", b"config one");
        let mut list = AllowList::new();
        list.add(&store, "alpine:3.20").expect("the rule");

        // The operator pulls a newer image and moves the tag — a pull does this by itself.
        let second = an_image(&store, "alpine:3.21", b"config two");
        store.add_ref(&second.id, ImageRef::parse("alpine:3.20").expect("a reference")).expect("the move");
        assert_eq!(store.resolve_reference(&ImageRef::parse("alpine:3.20").expect("a reference")).expect("resolve"), Some(second.id.clone()));

        let resolution = list.resolve(&store).expect("the resolution");
        assert!(resolution.allows(&first.id), "the image the workspace was allowed is still allowed");
        assert!(!resolution.allows(&second.id), "the new image is not allowed behind the operator's back");
        assert_eq!(
            resolution.issues,
            vec![AllowIssue::Moved {
                reference: ImageRef::parse("alpine:3.20").expect("a reference"),
                recorded: first.id.clone(),
                current: second.id.clone(),
            }]
        );
        assert!(resolution.issues[0].sentence().contains("now points at"));

        // What the operator does about it: allow the new tag, which re-resolves the rule and drops the
        // issue while the old image stops being granted.
        list.add(&store, "alpine:3.20").expect("the re-resolution");
        let resolution = list.resolve(&store).expect("the resolution");
        assert!(resolution.allows(&second.id));
        assert!(!resolution.allows(&first.id));
        assert!(resolution.issues.is_empty());
    }

    #[test]
    fn a_reference_that_vanished_leaves_the_recorded_image_allowed() {
        let root = scratch("allow-gone");
        let store = ImageStore::new(&root);
        let image = an_image(&store, "app:v1", b"config");
        let mut list = AllowList::new();
        list.add(&store, "app:v1").expect("the rule");
        store.remove_ref(&ImageRef::parse("app:v1").expect("a reference")).expect("the removal");

        let resolution = list.resolve(&store).expect("the resolution");
        assert!(resolution.allows(&image.id), "the pinned image is still the one the operator allowed");
        assert!(matches!(resolution.issues.as_slice(), [AllowIssue::Gone { .. }]));
        assert!(resolution.issues[0].sentence().contains("not in the store any more"));
    }

    #[test]
    fn a_repository_wildcard_follows_the_store_as_images_are_pulled() {
        let root = scratch("allow-wildcard");
        let store = ImageStore::new(&root);
        let first = an_image(&store, "ghcr.io/owner/app:v1", b"config one");
        let mut list = AllowList::new();
        let rule = list.add(&store, "ghcr.io/owner/app/*").expect("the rule").clone();
        assert_eq!(rule.pinned(), None, "a wildcard is not pinned: it is the operator's intent, resolved live");
        assert!(list.allows(&store, &first).expect("the question"));

        // A newer image in the same repository is allowed the moment it is pulled — no second rule.
        let second = an_image(&store, "ghcr.io/owner/app:v2", b"config two");
        assert!(list.allows(&store, &second).expect("the question"));
        // Something else is not.
        let other = an_image(&store, "alpine:3.20", b"config three");
        assert!(!list.allows(&store, &other).expect("the question"));
        // `*` is every repository, which is what an operator with a mirror means.
        let mut everything = AllowList::new();
        everything.add(&store, "*").expect("the rule");
        assert!(everything.allows(&store, &other).expect("the question"));
    }

    #[test]
    fn allowing_an_image_that_is_not_in_the_store_is_refused_with_a_sentence() {
        let root = scratch("allow-unknown");
        let store = ImageStore::new(&root);
        let mut list = AllowList::new();
        let refused = list.add(&store, "alpine:3.20").expect_err("it is not there");
        // The sentence names the **completed** reference: `alpine:3.20` and
        // `docker.io/library/alpine:3.20` are the same image, and this says which one was looked for.
        assert_eq!(
            refused,
            "no image 'docker.io/library/alpine:3.20' is in the store, so it cannot be allowed yet — pull it first"
        );
        assert!(list.is_empty());
        // A digest rule does not need the image: it names bytes, and the image may arrive later.
        let digest = Digest::of_bytes(b"a manifest that has not been pulled");
        list.add(&store, &digest.to_string()).expect("the rule");
        assert!(list.resolve(&store).expect("the resolution").allows(&digest));
    }

    #[test]
    fn a_rule_that_means_nothing_is_refused() {
        let root = scratch("allow-garbage");
        let store = ImageStore::new(&root);
        for value in ["", "   ", "/*", "Alpine:3.20", "ghcr.io/Owner/*", "alpine@sha256:abc"] {
            let refused = AllowRule::add(&store, value).expect_err(&format!("'{value}' should be refused"));
            assert!(!refused.is_empty(), "'{value}' has a reason");
        }
        assert!(AllowRule::add(&store, "/*").expect_err("no repository").contains("names no repository"));
    }

    #[test]
    fn removing_a_rule_by_its_text_is_idempotent_and_an_older_document_reads_as_an_empty_list() {
        let root = scratch("allow-remove");
        let store = ImageStore::new(&root);
        let image = an_image(&store, "app:v1", b"config");
        let mut list = AllowList::new();
        list.add(&store, &image.id.to_string()).expect("the rule");
        assert!(list.remove(&image.id.to_string()));
        assert!(!list.remove(&image.id.to_string()));
        assert!(list.is_empty());
        assert!(list.resolve(&store).expect("the resolution").allowed.is_empty());

        // A workspace written before the field existed has no allow list, which is "nothing allowed".
        let older: AllowList = serde_yaml::from_str("{}").expect("an older document");
        assert!(older.is_empty());
    }
}
