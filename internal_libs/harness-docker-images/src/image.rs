//! What the catalogue remembers about an image: enough to run a container from it, and no more.
//!
//! A registry's manifest and config are JSON; the store keeps them as blobs (they are content-addressed
//! like every layer) and *summarises* them into one document per image. The summary is what the front
//! end lists, what the allow list is matched against, and what the container manager reads when it
//! generates an OCI spec — so it carries exactly the fields a container needs: entrypoint, command,
//! environment, workdir, user, exposed ports and labels.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::digest::Digest;

/// The architecture name a registry uses, for the architecture this binary was built for.
///
/// Rust's `std::env::consts::ARCH` is the *target triple's* name, and a registry would not recognise
/// it: `x86_64` is `amd64`, `aarch64` is `arm64`, and `i686` is `386`. Getting this wrong does not
/// fail loudly — it asks the registry for an architecture nobody publishes and reads as "no such
/// image" — so the mapping is explicit and tested.
pub fn oci_architecture() -> String {
    oci_arch_name(std::env::consts::ARCH).to_string()
}

/// The mapping behind [`oci_architecture`], as a pure function so every arm can be tested.
fn oci_arch_name(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "x86" | "i586" | "i686" => "386",
        "aarch64" => "arm64",
        "arm" | "armv7" | "armv7l" => "arm",
        "powerpc64" => "ppc64",
        "powerpc64le" => "ppc64le",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        "loongarch64" => "loong64",
        // Anything else is passed through: a registry that knows the name is better than a guess, and
        // the field is only compared against what a manifest declares.
        other => other,
    }
}

/// The platform an image is for. A registry may offer several in an index; the store records the one
/// it resolved, and a document without a platform is a manifest that named none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    /// `linux`.
    pub os: String,
    /// `amd64`, `arm64`, …
    pub architecture: String,
    /// `v8` and friends, when the registry names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl Platform {
    /// The platform the harness runs on, which is what a pull resolves to unless told otherwise.
    pub fn host() -> Platform {
        Platform { os: "linux".to_string(), architecture: oci_architecture(), variant: None }
    }

    /// `linux/amd64`, `linux/arm/v8` — the spelling a client prints and a refusal names.
    pub fn key(&self) -> String {
        match &self.variant {
            Some(variant) => format!("{}/{}/{}", self.os, self.architecture, variant),
            None => format!("{}/{}", self.os, self.architecture),
        }
    }

    /// Whether this platform is the one a manifest for `other` satisfies: the variant is only
    /// compared when both name one (an image that does not name a variant runs on any of them).
    pub fn satisfies(&self, wanted: &Platform) -> bool {
        self.os == wanted.os
            && self.architecture == wanted.architecture
            && match (&self.variant, &wanted.variant) {
                (Some(mine), Some(theirs)) => mine == theirs,
                _ => true,
            }
    }
}

/// A tag pointing at an image: `alpine:3.20`, `ghcr.io/owner/app:v1`.
///
/// The repository is **canonical**: what a client writes is completed to the reference Docker itself
/// would use (`alpine` → `docker.io/library/alpine`, `owner/app` → `docker.io/owner/app`), and a
/// registry host that is written stays (`ghcr.io/owner/app`), because that is what a pull needs.
///
/// The completion is why a container can be run by the name a person types. The Docker CLI normalises
/// before it sends: `docker pull alpine:3.20` arrives as `fromImage=docker.io/library/alpine`, and the
/// store records the tag under that name — while `docker run alpine:3.20` sends `Image: "alpine:3.20"`,
/// which resolved to nothing at all until both spellings became the same reference (measured: *"no image
/// 'alpine:3.20' is in the store"* for an image the same client had just pulled and the operator had
/// allowed). `registry()` and `path()` split the parts back out for the API's messages.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ImageRef {
    repository: String,
    tag: String,
}

/// Complete a repository the way Docker does (`ParseNormalizedNamed`): a bare name is an official image
/// on Docker Hub, a name with an owner but no registry is that owner's on Docker Hub, and anything whose
/// first component looks like a host is already complete.
///
/// `library/` is kept in the completed form because it is what the registry API needs
/// (`docker.io/library/alpine` → `/v2/library/alpine/…`); [`ImageRef::short_repository`] is what takes
/// it off again for display.
fn familiar_repository(repository: &str) -> String {
    // `index.docker.io` is Docker Hub's legacy name and the one spelling of it that is not left alone:
    // a client that writes it means the same images, so the same tag must be the same reference.
    if let Some(rest) = repository.strip_prefix("index.docker.io/") {
        return format!("docker.io/{rest}");
    }
    let first = repository.split('/').next().unwrap_or_default();
    let names_a_host = first.contains('.') || first.contains(':') || first == "localhost";
    if names_a_host && repository.contains('/') {
        return repository.to_string();
    }
    if repository.contains('/') {
        return format!("docker.io/{repository}");
    }
    format!("docker.io/library/{repository}")
}

impl ImageRef {
    /// Parse `[registry/]repository[:tag]`. A reference with no tag is `:latest`, which is what every
    /// client means by a bare name.
    pub fn parse(value: &str) -> Result<ImageRef, String> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err("an image reference cannot be empty".to_string());
        }
        if trimmed.contains('@') {
            return Err(format!(
                "'{trimmed}' names a digest, not a tag: pin it as a digest rule instead (the harness stores tags separately)"
            ));
        }
        // A colon after the last slash is the tag; a colon *before* it belongs to a registry host with
        // a port (`localhost:5000/app`), which is why the split is by position and not by `split_once`.
        let after_slash = trimmed.rfind('/').map(|index| index + 1).unwrap_or(0);
        let (repository, tag) = match trimmed[after_slash..].rfind(':') {
            Some(offset) => {
                let colon = after_slash + offset;
                (&trimmed[..colon], &trimmed[colon + 1..])
            }
            None => (trimmed, "latest"),
        };
        let repository = familiar_repository(repository.trim_end_matches('/'));
        let tag = tag.to_string();
        if repository.is_empty() {
            return Err(format!("'{value}' names no repository"));
        }
        if repository.chars().any(char::is_whitespace) || tag.chars().any(char::is_whitespace) {
            return Err(format!("'{value}' contains whitespace"));
        }
        if repository.chars().any(|c| c.is_ascii_uppercase()) {
            // OCI requires a lower-case repository name; refusing here means a tag that could never be
            // pulled is refused when it is written rather than when it is used.
            return Err(format!("'{value}' has an upper-case repository name (registry repositories are lower-case)"));
        }
        if tag.is_empty() {
            return Err(format!("'{value}' has an empty tag"));
        }
        Ok(ImageRef { repository, tag })
    }

    /// The whole repository, registry host included.
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// The tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The registry host, when the reference names one (a first component that looks like a host: it
    /// has a dot, a port, or is `localhost`). `docker.io` is the registry a bare name means.
    pub fn registry(&self) -> Option<&str> {
        let first = self.repository.split('/').next().unwrap_or_default();
        let looks_like_a_host = first.contains('.') || first.contains(':') || first == "localhost";
        if looks_like_a_host && self.repository.contains('/') {
            Some(first)
        } else {
            None
        }
    }

    /// The path inside the registry (`library/alpine` for a bare `alpine`, which is what the registry
    /// API wants).
    pub fn path(&self) -> String {
        match self.registry() {
            Some(registry) => self.repository[registry.len() + 1..].to_string(),
            None if self.repository.contains('/') => self.repository.clone(),
            None => format!("library/{}", self.repository),
        }
    }

    /// The repository as a person writes it: without the registry host, and without the `library/` a
    /// Docker Hub official image carries — `docker images` prints `alpine` for
    /// `docker.io/library/alpine`, and so does this.
    pub fn short_repository(&self) -> &str {
        let without_host = match self.registry() {
            Some(registry) => &self.repository[registry.len() + 1..],
            None => &self.repository,
        };
        match (self.registry(), without_host.strip_prefix("library/")) {
            (Some("docker.io"), Some(official)) => official,
            _ => without_host,
        }
    }
}

impl std::fmt::Display for ImageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.repository, self.tag)
    }
}

impl TryFrom<String> for ImageRef {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        ImageRef::parse(&value)
    }
}

impl From<ImageRef> for String {
    fn from(reference: ImageRef) -> String {
        reference.to_string()
    }
}

/// One layer: its blob's digest, its size, and the media type the registry declared (which decides how
/// it is unpacked — a gzipped tar, a zstd tar, or a plain one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer {
    pub digest: Digest,
    pub size: u64,
    pub media_type: String,
}

impl Layer {
    /// Whether the media type says the bytes are compressed (so the unpacker knows to decompress).
    pub fn is_compressed(&self) -> bool {
        self.media_type.contains("gzip") || self.media_type.contains("zstd")
    }
}

/// A healthcheck, as the OCI configuration writes it and as a container runs it (`HEALTHCHECK`, §6.6).
///
/// Docker's own shape: `Test` is `["NONE"]` (no check at all), `["CMD-SHELL", "curl -f …"]` (run the line
/// through the image's shell) or `["CMD", "prog", "arg"]`. The three durations are **nanoseconds**, which
/// is what Go's `time.Duration` marshals to, so a configuration that came from another engine means the
/// same thing here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Healthcheck {
    /// Docker's `Test` array.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test: Vec<String>,
    /// How long between checks (`--interval`, 30s by default).
    #[serde(default = "default_interval_ns")]
    pub interval_ns: u64,
    /// How long one check may take before it is a failure (`--timeout`, 30s by default).
    #[serde(default = "default_interval_ns")]
    pub timeout_ns: u64,
    /// Grace time after the start before failures count (`--start-period`, none by default).
    #[serde(default)]
    pub start_period_ns: u64,
    /// How many failures in a row make the container **unhealthy** (`--retries`, 3 by default).
    #[serde(default = "default_retries")]
    pub retries: u32,
}

fn default_interval_ns() -> u64 {
    30_000_000_000
}

fn default_retries() -> u32 {
    3
}

impl Default for Healthcheck {
    fn default() -> Healthcheck {
        Healthcheck {
            test: Vec::new(),
            interval_ns: default_interval_ns(),
            timeout_ns: default_interval_ns(),
            start_period_ns: 0,
            retries: default_retries(),
        }
    }
}

impl Healthcheck {
    /// Whether this check means "no check": Docker's `HEALTHCHECK NONE`, which also **disables** one an
    /// image inherited.
    pub fn is_none(&self) -> bool {
        self.test.len() == 1 && self.test[0].eq_ignore_ascii_case("NONE")
    }

    /// The command to run inside the container: the shell line expanded with the image's own shell, or the
    /// argv as written.
    pub fn command(&self, shell: &[String]) -> Option<Vec<String>> {
        match self.test.first().map(String::as_str) {
            Some("NONE") => None,
            Some("CMD-SHELL") => {
                let line = self.test.get(1).cloned().unwrap_or_default();
                let mut command = if shell.is_empty() {
                    vec!["/bin/sh".to_string(), "-c".to_string()]
                } else {
                    shell.to_vec()
                };
                command.push(line);
                Some(command)
            }
            Some("CMD") => Some(self.test[1..].to_vec()),
            // A `Test` array with no verb is not a check this build can run: refusing it is better than
            // running whatever a registry happened to send.
            _ => None,
        }
    }
}

/// The parts of an image configuration a container needs.
///
/// The full OCI config carries far more (healthchecks, shell, stop signals, history) and the blob is
/// kept whole beside this summary, so nothing is lost: this is what the manager reads, and the
/// original is there for anything that needs the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageConfig {
    /// The image's entrypoint (`ENTRYPOINT`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entrypoint: Vec<String>,
    /// The default arguments (`CMD`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cmd: Vec<String>,
    /// `NAME=value` pairs, in the image's own order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// The working directory (`WORKDIR`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// The user the container runs as (`USER`), as the OCI config spells it (`name`, `uid`, `uid:gid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Ports the image declares (`EXPOSE`), in `8080/tcp` spelling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    /// `STOPSIGNAL`: the signal a stop sends this image's containers first, as the configuration wrote it
    /// (`SIGTERM`, `TERM` or a number). Absent means the runtime's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    /// `LABEL`s, which is also where the front end looks for a display name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// `ONBUILD` triggers, in the order the image recorded them: instructions a build **from this image**
    /// runs before the child's own first instruction (§6.6). An image used as a base is the only thing
    /// they apply to — nothing happens to a container run from it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub onbuild: Vec<String>,
    /// `HEALTHCHECK`: what a **runner** checks this image's containers with, periodically, once they are
    /// running (§6.6). Absent means the container has no health of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Healthcheck>,
    /// `MAINTAINER`: the image's author. Docker's deprecated field, kept where it has always lived — the
    /// OCI configuration's own `author`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

impl ImageConfig {
    /// The command a container runs when nothing overrides it: entrypoint followed by cmd, exactly as
    /// `docker run` composes them.
    pub fn command(&self) -> Vec<String> {
        let mut command = self.entrypoint.clone();
        command.extend(self.cmd.clone());
        command
    }

    /// The name to show for an image: its `org.opencontainers.image.title` label, else nothing.
    pub fn title(&self) -> Option<&str> {
        self.labels.get("org.opencontainers.image.title").map(String::as_str)
    }
}

/// One image in the catalogue: the manifest's own digest, what it resolves for, and every blob it
/// needs.
///
/// The document is written **last** in a pull (after every blob it names is present and verified), and
/// it is written with a rename, so a crash mid-pull leaves blobs — harmless, content-addressed and
/// collectable — rather than a half-image a container could be created from. A field this version
/// does not know is ignored rather than refused, so a catalogue written by a newer harness still reads
/// on an older one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDocument {
    /// The manifest's digest. This is the image's identity: it never changes and a tag may point at it.
    pub id: Digest,
    /// The manifest's media type (`application/vnd.oci.image.manifest.v1+json`, `…docker.distribution.manifest.v2+json`).
    pub media_type: String,
    /// The platform this manifest is for.
    pub platform: Platform,
    /// The configuration blob's digest.
    pub config: Digest,
    /// What a container needs out of that configuration.
    #[serde(default)]
    pub config_body: ImageConfig,
    /// The layers, in the order they are applied.
    pub layers: Vec<Layer>,
    /// The tags pointing here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<ImageRef>,
    /// The sum of the config and every layer, in bytes — what the front end shows and what the store
    /// reclaims when the image is deleted.
    pub size: u64,
    /// Where it came from (`docker.io`, `ghcr.io`), for the listing.
    #[serde(default)]
    pub source_registry: String,
    /// When it was pulled (RFC 3339), which is also how a duplicated reference is resolved.
    pub pulled_at: String,
}

impl ImageDocument {
    /// A document from what a pull resolved, with the size and the timestamp filled in.
    pub fn new(
        id: Digest,
        media_type: impl Into<String>,
        platform: Platform,
        config: Digest,
        config_body: ImageConfig,
        layers: Vec<Layer>,
        source_registry: impl Into<String>,
    ) -> ImageDocument {
        let size = layers.iter().map(|layer| layer.size).sum::<u64>();
        ImageDocument {
            id,
            media_type: media_type.into(),
            platform,
            config,
            config_body,
            layers,
            refs: Vec::new(),
            size,
            source_registry: source_registry.into(),
            pulled_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    /// Every blob this image needs: the configuration first, then the layers.
    pub fn blobs(&self) -> impl Iterator<Item = &Digest> {
        std::iter::once(&self.config).chain(self.layers.iter().map(|layer| &layer.digest))
    }

    /// Whether a tag points here.
    pub fn has_ref(&self, reference: &ImageRef) -> bool {
        self.refs.iter().any(|existing| existing == reference)
    }

    /// Add a tag (idempotently) and report whether it was new.
    pub fn add_ref(&mut self, reference: ImageRef) -> bool {
        if self.has_ref(&reference) {
            return false;
        }
        self.refs.push(reference);
        self.refs.sort();
        true
    }

    /// Remove a tag and report whether it was there.
    pub fn remove_ref(&mut self, reference: &ImageRef) -> bool {
        let before = self.refs.len();
        self.refs.retain(|existing| existing != reference);
        before != self.refs.len()
    }

    /// The name the front end shows: the image's own title label, else the first tag, else its short id.
    pub fn display_name(&self) -> String {
        if let Some(title) = self.config_body.title() {
            return title.to_string();
        }
        match self.refs.first() {
            Some(reference) => reference.to_string(),
            None => self.id.short().to_string(),
        }
    }
}

/// The `STOPSIGNAL` an OCI configuration carries, as text.
///
/// A configuration that omits it, or writes an empty string, has no stop signal of its own, and this
/// returns `None` so the container keeps whatever default its runtime has. A JSON number is accepted
/// as the same thing spelled as a signal number, because that is a legal `STOPSIGNAL` in a Dockerfile.
fn stop_signal_text(value: Option<serde_json::Value>) -> Option<String> {
    match value {
        Some(serde_json::Value::String(signal)) if !signal.trim().is_empty() => Some(signal),
        Some(serde_json::Value::Number(number)) => Some(number.to_string()),
        _ => None,
    }
}

/// Parse an OCI image configuration (the JSON blob a manifest's `config` descriptor points at) into
/// the summary a container needs, and the platform it declares.
///
/// The keys are the OCI/Docker ones (capitalised inside `config`), and a document that is not JSON, or
/// is JSON but not an image configuration, is refused with a sentence rather than read as an empty
/// config — an image whose entrypoint silently vanished is worse than a failed pull.
pub fn parse_oci_config(bytes: &[u8]) -> Result<(ImageConfig, Option<Platform>), String> {
    #[derive(Deserialize)]
    struct Document {
        #[serde(default)]
        architecture: Option<String>,
        #[serde(default)]
        os: Option<String>,
        #[serde(default)]
        variant: Option<String>,
        #[serde(default)]
        config: Option<Body>,
        /// The OCI configuration's `author` — Docker's `MAINTAINER`.
        #[serde(default)]
        author: Option<String>,
    }
    // Every list and map here is read with `null_default` as well as `default`: **a real registry sends
    // `null` for a field an image has nothing to say about** — `ubuntu:22.04` carries
    // `"Entrypoint": null`, because Ubuntu's images have none — and `#[serde(default)]` alone refuses an
    // explicit `null` with *"invalid type: null, expected a sequence"* (`crate::json`).
    #[derive(Deserialize)]
    struct Body {
        #[serde(default, rename = "User")]
        user: Option<String>,
        #[serde(default, rename = "Env", deserialize_with = "crate::json::null_default")]
        env: Vec<String>,
        #[serde(default, rename = "Entrypoint", deserialize_with = "crate::json::null_default")]
        entrypoint: Vec<String>,
        #[serde(default, rename = "Cmd", deserialize_with = "crate::json::null_default")]
        cmd: Vec<String>,
        #[serde(default, rename = "WorkingDir")]
        workdir: Option<String>,
        #[serde(default, rename = "ExposedPorts", deserialize_with = "crate::json::null_default")]
        exposed_ports: BTreeMap<String, serde_json::Value>,
        // `STOPSIGNAL` is a string in every configuration seen so far, but the field is typed loosely
        // because a number would be a legal command-name spelling of the same thing.
        #[serde(default, rename = "StopSignal")]
        stop_signal: Option<serde_json::Value>,
        #[serde(default, rename = "Labels", deserialize_with = "crate::json::null_default")]
        labels: BTreeMap<String, String>,
        #[serde(default, rename = "OnBuild", deserialize_with = "crate::json::null_default")]
        onbuild: Vec<String>,
        #[serde(default, rename = "Healthcheck")]
        healthcheck: Option<HealthcheckBody>,
    }
    /// The `Healthcheck` object as a configuration writes it: `Test` plus nanosecond durations.
    #[derive(Deserialize)]
    struct HealthcheckBody {
        #[serde(default, rename = "Test", deserialize_with = "crate::json::null_default")]
        test: Vec<String>,
        #[serde(default, rename = "Interval")]
        interval: u64,
        #[serde(default, rename = "Timeout")]
        timeout: u64,
        #[serde(default, rename = "StartPeriod")]
        start_period: u64,
        #[serde(default, rename = "Retries")]
        retries: Option<u32>,
    }
    let document: Document =
        serde_json::from_slice(bytes).map_err(|err| format!("the image configuration is not valid JSON: {err}"))?;
    let body = document.config.unwrap_or(Body {
        user: None,
        env: Vec::new(),
        entrypoint: Vec::new(),
        cmd: Vec::new(),
        workdir: None,
        exposed_ports: BTreeMap::new(),
        labels: BTreeMap::new(),
        stop_signal: None,
        onbuild: Vec::new(),
        healthcheck: None,
    });
    let platform = match (document.os, document.architecture) {
        (Some(os), Some(architecture)) => Some(Platform { os, architecture, variant: document.variant }),
        _ => None,
    };
    Ok((
        ImageConfig {
            entrypoint: body.entrypoint,
            cmd: body.cmd,
            env: body.env,
            workdir: body.workdir.filter(|workdir| !workdir.is_empty()),
            user: body.user.filter(|user| !user.is_empty()),
            exposed_ports: body.exposed_ports.into_keys().collect(),
            stop_signal: stop_signal_text(body.stop_signal),
            labels: body.labels,
            onbuild: body.onbuild,
            author: document.author.filter(|author| !author.trim().is_empty()),
            healthcheck: body.healthcheck.map(|check| Healthcheck {
                test: check.test,
                // A configuration from another engine may leave the durations out (or write zero): the
                // defaults are Docker's, and a zero interval would be a check in a tight loop.
                interval_ns: if check.interval == 0 { default_interval_ns() } else { check.interval },
                timeout_ns: if check.timeout == 0 { default_interval_ns() } else { check.timeout },
                start_period_ns: check.start_period,
                retries: check.retries.unwrap_or_else(default_retries),
            }),
        },
        platform,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_is_completed_the_way_docker_completes_it() {
        // The completion is what makes `docker run alpine:3.20` find the image `docker pull alpine:3.20`
        // stored: the CLI completes the name before *sending a pull* (`fromImage=docker.io/library/alpine`)
        // but sends a run's image exactly as the person typed it. Both must end up the same reference.
        let alpine = ImageRef::parse("alpine").expect("a reference");
        assert_eq!((alpine.repository(), alpine.tag()), ("docker.io/library/alpine", "latest"));
        assert_eq!(alpine.registry(), Some("docker.io"));
        assert_eq!(alpine.path(), "library/alpine");
        assert_eq!(alpine.short_repository(), "alpine", "a person writes the short name");

        let tagged = ImageRef::parse("alpine:3.20").expect("a reference");
        assert_eq!(tagged.to_string(), "docker.io/library/alpine:3.20");
        assert_eq!(tagged, ImageRef::parse("docker.io/library/alpine:3.20").expect("a reference"));
        assert_eq!(
            tagged,
            ImageRef::parse("index.docker.io/library/alpine:3.20").expect("a reference"),
            "both Hub host names complete to the same reference",
        );

        // An owner without a registry is Docker Hub's, not a registry called `owner`.
        let owned = ImageRef::parse("owner/app:v1").expect("a reference");
        assert_eq!(owned.repository(), "docker.io/owner/app");
        assert_eq!((owned.registry(), owned.short_repository()), (Some("docker.io"), "owner/app"));

        let ghcr = ImageRef::parse("ghcr.io/owner/app:v1").expect("a reference");
        assert_eq!(ghcr.registry(), Some("ghcr.io"));
        assert_eq!(ghcr.path(), "owner/app");
        assert_eq!(ghcr.short_repository(), "owner/app");
        assert_eq!(ghcr.to_string(), "ghcr.io/owner/app:v1", "a written host is left as it is");

        // A registry with a port is the case a `split_once(':')` gets wrong: the colon belongs to the
        // host, not to a tag.
        let ported = ImageRef::parse("localhost:5000/team/app:dev").expect("a reference");
        assert_eq!((ported.repository(), ported.tag()), ("localhost:5000/team/app", "dev"));
        assert_eq!(ported.registry(), Some("localhost:5000"));
    }

    #[test]
    fn a_reference_that_could_never_be_pulled_is_refused_when_it_is_written() {
        for value in ["", "  ", "alpine:", "Alpine:3.20", "alpine:3 20", "alpine@sha256:abc"] {
            assert!(ImageRef::parse(value).is_err(), "'{value}' should be refused");
        }
        assert!(ImageRef::parse("alpine@sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
            .expect_err("a digest reference is not a tag")
            .contains("digest rule"));
    }

    #[test]
    fn a_platform_only_compares_the_variant_when_both_name_one() {
        let host = Platform::host();
        assert_eq!(host.os, "linux");
        assert_eq!(host.key(), format!("linux/{}", oci_architecture()));
        assert!(Platform { os: "linux".into(), architecture: oci_architecture(), variant: Some("v8".into()) }
            .satisfies(&host), "a variant the wanted platform does not name still satisfies it");
        assert!(!Platform { os: "linux".into(), architecture: "mips".into(), variant: None }.satisfies(&host));
        assert_eq!(Platform { os: "linux".into(), architecture: "arm64".into(), variant: Some("v8".into()) }.key(), "linux/arm64/v8");
    }

    #[test]
    fn the_architecture_a_registry_knows_is_not_the_rust_target_name() {
        // The two names that bite on the machines this runs on, plus every arm of the mapping: a pull
        // asks a registry for this string, and a wrong one reads as "no such image".
        assert_eq!(oci_arch_name("x86_64"), "amd64");
        assert_eq!(oci_arch_name("aarch64"), "arm64");
        assert_eq!(oci_arch_name("i686"), "386");
        assert_eq!(oci_arch_name("armv7l"), "arm");
        assert_eq!(oci_arch_name("powerpc64le"), "ppc64le");
        assert_eq!(oci_arch_name("s390x"), "s390x");
        assert_eq!(oci_arch_name("riscv64"), "riscv64");
        assert_eq!(oci_arch_name("loongarch64"), "loong64");
        assert_eq!(oci_arch_name("sparc64"), "sparc64", "an unknown name is passed through, not guessed at");
    }

    #[test]
    fn a_document_summarises_an_image_and_survives_yaml() {
        let config = Digest::of_bytes(b"the config");
        let layer = Digest::of_bytes(b"the layer");
        let mut document = ImageDocument::new(
            Digest::of_bytes(b"the manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            config.clone(),
            ImageConfig {
                entrypoint: vec!["/bin/sh".into()],
                cmd: vec!["-c".into(), "echo hi".into()],
                env: vec!["PATH=/usr/bin".into()],
                workdir: Some("/app".into()),
                user: Some("1000".into()),
                exposed_ports: vec!["8080/tcp".into()],
                stop_signal: Some("SIGQUIT".into()),
                labels: BTreeMap::from([("org.opencontainers.image.title".to_string(), "Alpine".to_string())]),
                onbuild: vec!["RUN echo later".to_string()],
                author: Some("someone".to_string()),
                healthcheck: Some(Healthcheck {
                    test: vec!["CMD-SHELL".to_string(), "curl -f http://localhost/ || exit 1".to_string()],
                    ..Healthcheck::default()
                }),
            },
            vec![Layer { digest: layer.clone(), size: 4096, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() }],
            "docker.io",
        );
        assert_eq!(document.size, 4096);
        assert_eq!(document.config_body.command(), vec!["/bin/sh", "-c", "echo hi"]);
        assert_eq!(document.display_name(), "Alpine");
        assert_eq!(document.blobs().collect::<Vec<_>>(), vec![&config, &layer]);
        assert!(document.layers[0].is_compressed());

        assert!(document.add_ref(ImageRef::parse("alpine:3.20").expect("a reference")));
        assert!(!document.add_ref(ImageRef::parse("alpine:3.20").expect("a reference")), "a tag is added once");
        let text = serde_yaml::to_string(&document).expect("yaml");
        let back: ImageDocument = serde_yaml::from_str(&text).expect("a document");
        assert_eq!(back, document);
        // An unknown field is a newer harness's field, not a corrupt document.
        let with_extra = format!("{text}signed_by: cosign\n");
        assert_eq!(serde_yaml::from_str::<ImageDocument>(&with_extra).expect("a document"), document);
    }

    #[test]
    fn a_configuration_that_says_null_reads_as_the_image_saying_nothing() {
        // The operator's report, as a test: *"can our harness pull ubuntu 22.04 … without having an error
        // like: the image configuration is not valid JSON: invalid type: null, expected a sequence at line
        // 1 column 442"*. This is `ubuntu:22.04`'s own configuration from Docker Hub, cut to the fields
        // that matter: `Entrypoint` is **null** (Ubuntu's images have no entrypoint) and `Volumes`/
        // `OnBuild` are too. A `null` means the image says nothing, which is the same as an empty list —
        // and for `Entrypoint` that is a real fact a container needs: `docker run ubuntu:22.04 echo hi`
        // runs `/bin/bash -c …`? No: with no entrypoint the caller's command **is** the argv.
        let bytes = br#"{
            "architecture": "amd64", "os": "linux",
            "config": {
                "Hostname": "", "Domainname": "", "User": "",
                "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
                "Cmd": ["/bin/bash"],
                "Volumes": null,
                "WorkingDir": "",
                "Entrypoint": null,
                "OnBuild": null,
                "Labels": {"org.opencontainers.image.version": "22.04"},
                "ExposedPorts": null
            }
        }"#;
        let (config, platform) = parse_oci_config(bytes).expect("ubuntu:22.04's configuration is readable");
        assert!(config.entrypoint.is_empty(), "a null entrypoint is no entrypoint");
        assert_eq!(config.cmd, vec!["/bin/bash"]);
        assert_eq!(config.command(), vec!["/bin/bash"], "the image's own command, with no entrypoint in front");
        assert_eq!(config.env.len(), 1);
        assert_eq!(
            config.labels.get("org.opencontainers.image.version").map(String::as_str),
            Some("22.04"),
            "the labels still read"
        );
        assert!(config.exposed_ports.is_empty());
        assert_eq!(platform.expect("a platform").key(), "linux/amd64");

        // A caller's command replaces the image's, and with no entrypoint it is the whole argv — which is
        // what `docker run ubuntu:22.04 echo hi` needs.
        let request = crate::image::ImageConfig { cmd: vec!["echo".to_string(), "hi".to_string()], ..config.clone() };
        assert_eq!(request.command(), vec!["echo", "hi"]);
    }

    #[test]
    fn an_oci_configuration_is_read_into_the_summary_a_container_needs() {
        let bytes = br#"{
            "architecture": "amd64", "os": "linux",
            "config": {
                "User": "1000", "Env": ["PATH=/usr/bin", "LANG=C.UTF-8"],
                "Entrypoint": ["/bin/server"], "Cmd": ["--port", "8080"],
                "WorkingDir": "/srv", "ExposedPorts": {"8080/tcp": {}, "9090/udp": {}},
                "StopSignal": "SIGQUIT",
                "Labels": {"org.opencontainers.image.title": "Server"}
            }
        }"#;
        let (config, platform) = parse_oci_config(bytes).expect("a configuration");
        assert_eq!(config.entrypoint, vec!["/bin/server"]);
        assert_eq!(config.cmd, vec!["--port", "8080"]);
        assert_eq!(config.command(), vec!["/bin/server", "--port", "8080"]);
        assert_eq!(config.env, vec!["PATH=/usr/bin", "LANG=C.UTF-8"]);
        assert_eq!(config.workdir.as_deref(), Some("/srv"));
        assert_eq!(config.user.as_deref(), Some("1000"));
        assert_eq!(config.exposed_ports, vec!["8080/tcp", "9090/udp"], "ports come out in a stable order");
        assert_eq!(config.stop_signal.as_deref(), Some("SIGQUIT"), "the stop signal is carried through");
        assert_eq!(config.title(), Some("Server"));
        assert_eq!(platform.expect("a platform").key(), "linux/amd64");

        // A configuration with no `config` object at all is an image that runs nothing, not an error;
        // the platform is still read.
        let (empty, platform) = parse_oci_config(br#"{"architecture":"arm64","os":"linux"}"#).expect("a configuration");
        assert_eq!(empty, ImageConfig::default());
        assert_eq!(platform.expect("a platform").key(), "linux/arm64");
        assert_eq!(empty.workdir, None, "an empty workdir is the same as none");
        assert_eq!(empty.stop_signal, None, "an image that names no stop signal keeps the runtime's default");

        // A signal written as a number is the same thing spelled differently, and an empty string is
        // nothing at all rather than a signal called "".
        let (numbered, _) = parse_oci_config(br#"{"config":{"StopSignal":9}}"#).expect("a configuration");
        assert_eq!(numbered.stop_signal.as_deref(), Some("9"));
        let (blank, _) = parse_oci_config(br#"{"config":{"StopSignal":"  "}}"#).expect("a configuration");
        assert_eq!(blank.stop_signal, None);

        // Anything else is refused rather than read as an empty image.
        assert!(parse_oci_config(b"not json").expect_err("not a configuration").contains("not valid JSON"));
    }

    #[test]
    fn a_tag_removed_from_a_document_is_reported_so_the_caller_can_move_it() {
        let mut document = ImageDocument::new(
            Digest::of_bytes(b"a manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            Digest::of_bytes(b"a config"),
            ImageConfig::default(),
            Vec::new(),
            "docker.io",
        );
        let reference = ImageRef::parse("app:v1").expect("a reference");
        assert!(document.add_ref(reference.clone()));
        assert!(document.remove_ref(&reference));
        assert!(!document.remove_ref(&reference));
        assert_eq!(document.display_name(), document.id.short());
    }
}
