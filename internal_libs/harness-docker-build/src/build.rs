//! The Dockerfile build engine: the stage machine that applies one instruction at a time, the cache
//! chain it advances and the commit that ends it.
//!
//! Child of the crate root. The domain helpers it drives live beside it: `stage` (a finished stage and
//! the `scratch` base), `copy` (the context walk), `fetch` (remote `ADD`), `config` (configuration and
//! history) and `layer` (the committed layer).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_docker_containers::{normalize_name, ContainerManager, ContainerRecord, CreateRequest, WorkspaceRef};
use harness_docker_images::archive::{synthesise_manifest, OCI_MANIFEST};
use harness_docker_images::{parse_oci_config, Digest, ImageDocument, ImageRef, ImageStore, Layer, Platform};

use crate::config::{environment_of, parse_go_duration, set, step_text, strings, trigger_to_store};
use crate::copy::{copy_tree, fingerprint_entry, glob_matches, normalise};
use crate::dockerfile::{self, Instruction, Step};
use crate::dockerignore;
use crate::fetch::{fetch_url_to, remote_url, url_file_name};
use crate::layer::commit_running_layer;
use crate::stage::{scratch_image, FinishedStage};
use crate::{cache, ADD_SIZE_CEILING, BuildReport, BuildRequest, STAGE_CACHE_LABEL};

/// Build the image a context describes.
pub fn build(
    manager: &ContainerManager,
    workspace: &WorkspaceRef,
    request: &BuildRequest,
) -> Result<BuildReport, String> {
    let dockerfile = request.context.join(&request.dockerfile);
    let text = fs::read_to_string(&dockerfile).map_err(|err| {
        format!("cannot read the build's Dockerfile '{}': {err}", request.dockerfile)
    })?;
    // A `.dockerignore` is **applied** (§6.6): including a file the operator meant to exclude is the one
    // build mistake that leaks something, and honouring the file is the other way of not leaking it.
    let ignore = dockerignore::DockerIgnore::load(&request.context)?;
    if !ignore.is_empty() {
        harness_log::info(
            "harness-docker-build",
            format!("the build context's .dockerignore is applied to '{}'", request.context.display()),
        );
    }
    let steps = dockerfile::parse(&text)?;
    let total = steps.len();
    let mut build = Build {
        manager,
        workspace,
        store: manager.store().clone(),
        context: request.context.clone(),
        ignore,
        args: request.build_args.clone(),
        steps: Vec::new(),
        base: None,
        layers: Vec::new(),
        diff_ids: Vec::new(),
        config: serde_json::json!({}),
        env: Vec::new(),
        shell: vec!["/bin/sh".to_string(), "-c".to_string()],
        workdir: None,
        user: None,
        cmd: None,
        entrypoint: None,
        extra_ports: Vec::new(),
        extra_labels: BTreeMap::new(),
        extra_volumes: Vec::new(),
        stop_signal: None,
        onbuild: Vec::new(),
        healthcheck: None,
        maintainer: None,
        owners: BTreeMap::new(),
        container: None,
        stages: Vec::new(),
        stage_count: 0,
        current_alias: None,
        steps_ahead: Vec::new(),
        cache: cache::BuildCache::new(manager.store().root()),
        // A mapped non-root uid's files are owned by the operator's subuids, not by the host-side
        // builder. Until cache deltas are streamed from the same namespace as layer archives, use the
        // deterministic cold path rather than silently re-enabling a snapshot that cannot walk the upper.
        no_cache: request.no_cache || manager.uid_range() > 0,
        uid_range: manager.uid_range(),
        cache_key: String::new(),
        stage_step_keys: Vec::new(),
        skip_layer_steps: false,
        cache_from: request.cache_from.clone(),
        name: format!("build-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
        from: false,
    };
    if build.uid_range > 0 && !request.no_cache {
        build.note(" ---> Build cache is bypassed with a uid range: mapped subuid files are read in the container's user namespace".to_string());
    }
    for (index, step) in steps.iter().enumerate() {
        // What comes after this step: a stage named **later** in the file is a forward reference, which
        // Docker refuses and so does this build — the message can say which it is.
        build.steps_ahead = steps[index + 1..].to_vec();
        build.note(format!("Step {}/{} : {}", index + 1, total, step_text(step)));
        // The steps that produce a **layer** (`RUN`, `COPY`, `ADD`) advance the cache chain themselves,
        // because their keys include what they read; every other instruction advances it with its own
        // text, so a change to an `ENV` invalidates everything after it, exactly as Docker's cache does.
        // A `FROM` **resets** the chain (to its base image) and the layer-producing steps advance it
        // themselves; everything else advances it here with its own text.
        let advances_itself = matches!(
            step.instruction,
            Instruction::From { .. } | Instruction::Run { .. } | Instruction::Copy { .. } | Instruction::Add { .. }
        );
        if let Err(err) = build.apply(step) {
            // A build that fails leaves **no** container behind: the container is where the build works,
            // not something the operator asked to keep (measured: the operator's own Dockerfile failing
            // at `apt-get update` left a running `build-…` container that nobody would ever remove).
            build.discard();
            return Err(err);
        }
        if !advances_itself && build.from {
            let key = build.step_key_for(&[step_text(step)]);
            build.advance(key);
        }
    }
    if !build.from {
        build.discard();
        return Err("the Dockerfile has no FROM: a build starts from an image".to_string());
    }
    let (image, refs) = build.commit(request)?;
    build.note(format!("Successfully built {}", image.id.short()));
    for reference in &refs {
        build.note(format!("Successfully tagged {reference}"));
    }
    let layers = build.layers.len();
    Ok(BuildReport { image, refs, steps: std::mem::take(&mut build.steps), layers })
}

/// The state one build carries between instructions.
pub(crate) struct Build<'a> {
    manager: &'a ContainerManager,
    workspace: &'a WorkspaceRef,
    store: ImageStore,
    context: PathBuf,
    /// The context's `.dockerignore`, applied to everything a `COPY`/`ADD` would carry in.
    ignore: dockerignore::DockerIgnore,
    args: BTreeMap<String, String>,
    steps: Vec<String>,
    /// The image the build starts from.
    base: Option<ImageDocument>,
    /// The layers the image will have: the base's, then what this build commits.
    layers: Vec<Layer>,
    /// The uncompressed digests of those layers (`rootfs.diff_ids`).
    diff_ids: Vec<String>,
    /// The OCI configuration being built, as it came from the base image.
    config: serde_json::Value,
    /// `ENV` values, in order, as `NAME=value`.
    env: Vec<String>,
    /// `SHELL`, which the shell form of `RUN` uses.
    shell: Vec<String>,
    workdir: Option<String>,
    user: Option<String>,
    cmd: Option<Vec<String>>,
    /// `STOPSIGNAL`: what a stop sends first, in the configuration (and therefore in the image).
    stop_signal: Option<String>,
    /// The `ONBUILD` triggers **this** image stores: what a build from it runs before its own first
    /// instruction. Recorded (not run) here, and written into `Config.OnBuild` at the commit.
    onbuild: Vec<String>,
    /// The `HEALTHCHECK` this image stores: what a **runner** checks its containers with (§6.6).
    healthcheck: Option<harness_docker_images::Healthcheck>,
    /// `MAINTAINER`: the image's `author`, Docker's deprecated field.
    maintainer: Option<String>,
    entrypoint: Option<Vec<String>>,
    extra_ports: Vec<String>,
    extra_labels: BTreeMap<String, String>,
    extra_volumes: Vec<String>,
    /// What `--chown` asked for, by the path **inside the image**: the layer writer reads it, because a
    /// copied file's ownership is not something an unprivileged process can put on the host's file — the
    /// the build process does not change host ownership (§7.2) — so it is recorded here and written into the tar's own header.
    owners: BTreeMap<PathBuf, (u32, u32)>,
    /// The container the build runs in, once an instruction needed a filesystem.
    container: Option<ContainerRecord>,
    /// The stages that have **finished**, in the order the file wrote them: what a later `FROM` or
    /// `COPY --from` reads. Each is an untagged image in the store (Docker keeps its intermediates
    /// untagged too) plus the tree its layers unpack to, which is what `COPY --from` walks.
    stages: Vec<FinishedStage>,
    /// How many stages have started, and the name of the one in progress: a stage cannot copy from
    /// itself, and `--from=0` is Docker's spelling of "the first stage".
    stage_count: usize,
    current_alias: Option<String>,
    /// The steps **after** the one being applied, which is how a forward reference (`COPY --from=` a stage
    /// the file defines later) is told apart from a name that is not a stage at all.
    steps_ahead: Vec<Step>,
    /// The build cache (`§11.1`): content-addressed keys, one delta per step.
    cache: cache::BuildCache,
    /// `--no-cache`: neither read the cache nor write to it. Ranged builds also take the cold path because
    /// a host-side cache snapshot cannot traverse files owned by mapped subuids.
    no_cache: bool,
    /// The deployment's mapping width, so layer streaming/cleanup use the in-container namespace.
    uid_range: u32,
    /// The chain key of the step being applied — the **parent** key for the next one. It starts at the
    /// stage's base image and advances with every instruction, so a change anywhere invalidates
    /// everything after it.
    cache_key: String,
    /// The step keys of the stage in progress, in order: what a whole-stage entry is recorded under.
    stage_step_keys: Vec<String>,
    /// Set when `--cache-from` matched the whole stage: the layer-producing steps are **skipped** (their
    /// work is in the replayed layer) while the metadata steps still apply, so the stage's configuration
    /// is the one this Dockerfile asked for.
    skip_layer_steps: bool,
    /// `--cache-from`: the images whose recorded stages seed the cache before this build runs.
    cache_from: Vec<ImageRef>,
    name: String,
    from: bool,
}

impl<'a> Build<'a> {
    fn note(&mut self, line: String) {
        harness_log::info("harness-docker-build", line.clone());
        self.steps.push(line);
    }

    fn apply(&mut self, step: &Step) -> Result<(), String> {
        let line = step.line;
        // `ARG` is the one instruction Docker allows before `FROM` (a build argument may choose the
        // base image); everything else needs an image to apply to.
        if !self.from && !matches!(step.instruction, Instruction::From { .. } | Instruction::Arg { .. }) {
            return Err(format!(
                "line {line}: {} comes before any FROM, so there is no image to apply it to",
                step.instruction.name()
            ));
        }
        match &step.instruction {
            Instruction::From { image, alias } => {
                // A second `FROM` **finishes** the stage before it: its container is committed, its tree
                // is materialised, and it becomes an untagged intermediate a later stage can read. This is
                // the whole of multi-stage: the last stage is the build's product (§11.1).
                if self.from {
                    self.finish_stage()?;
                }
                self.stage_count += 1;
                self.current_alias = alias.clone();
                self.stage_step_keys.clear();
                self.skip_layer_steps = false;
                // `scratch` is not an image: it is the absence of one, and nothing is looked up in the
                // store. The build starts from an empty filesystem and an empty configuration, which is
                // what makes a statically linked binary into an image of its own.
                if image == "scratch" {
                    let document = scratch_image();
                    self.layers = Vec::new();
                    self.diff_ids = Vec::new();
                    self.env = Vec::new();
                    self.config = serde_json::json!({ "architecture": harness_docker_images::oci_architecture(), "os": "linux" });
                    self.cache_key = cache::step_key("stage:scratch", &[]);
                    self.base = Some(document);
                    self.from = true;
                    return Ok(());
                }
                let document = self.base_for(image, line)?;
                let mut config = self.read_config(&document)?;
                // **The base's triggers are consumed here.** They run below, and the image this build
                // produces carries none of them on: Docker's rule is that an `ONBUILD` belongs to the
                // image that stored it and fires once, in the build that uses it as a base.
                set(&mut config, &["config", "OnBuild"], serde_json::Value::Array(Vec::new()));
                self.layers = document.layers.clone();
                self.diff_ids = self.declared_diff_ids(&config);
                self.env = environment_of(&config);
                self.config = config;
                self.base = Some(document);
                self.from = true;
                // The chain key starts at the **base image**: a different base is a different everything.
                self.cache_key = cache::step_key(&format!("stage:{}", self.base.as_ref().expect("just set").id), &[]);
                // `--cache-from` puts what a **pulled** image already built into the cache before this
                // build runs; a stage whose whole chain matches is replayed instead of rebuilt.
                if !self.no_cache {
                    self.seed_from_cache_images();
                    if let Some(key) = self.stage_chain_key() {
                        if let Some(layer) = self.cache.stage(&key) {
                            self.replay(&layer)?;
                            self.skip_layer_steps = true;
                            self.note(" ---> Using cache".to_string());
                            self.cache_key = key;
                        }
                    }
                }
                // Before any instruction of this file, in the order the base recorded them.
                self.fire_onbuild(line)?;
                Ok(())
            }
            Instruction::Arg { name, default } => {
                if let Some(default) = default {
                    // Expanded first: the closure would borrow the whole builder while its args are
                    // borrowed mutably.
                    let value = self.expand(default);
                    self.args.entry(name.clone()).or_insert(value);
                }
                Ok(())
            }
            Instruction::Env { pairs } => {
                for (key, value) in pairs {
                    let value = self.expand(value);
                    self.set_env(key, &value);
                }
                Ok(())
            }
            Instruction::Label { pairs } => {
                for (key, value) in pairs {
                    let value = self.expand(value);
                    self.extra_labels.insert(key.clone(), value);
                }
                Ok(())
            }
            Instruction::Workdir { path } => {
                let path = self.absolute(&self.expand(path));
                self.make_directory(&path)?;
                self.workdir = Some(path);
                Ok(())
            }
            Instruction::User { user } => {
                self.user = Some(self.expand(user));
                Ok(())
            }
            Instruction::Expose { ports } => {
                self.extra_ports.extend(ports.iter().cloned());
                Ok(())
            }
            Instruction::Volume { paths } => {
                for path in paths {
                    let path = self.absolute(&self.expand(path));
                    self.make_directory(&path)?;
                    self.extra_volumes.push(path);
                }
                Ok(())
            }
            Instruction::Shell { argv } => {
                if argv.is_empty() {
                    return Err(format!("line {line}: SHELL needs a program to run"));
                }
                self.shell = argv.clone();
                Ok(())
            }
            Instruction::Cmd { argv } => {
                self.cmd = Some(self.resolved(argv)?);
                Ok(())
            }
            Instruction::Entrypoint { argv } => {
                self.entrypoint = Some(self.resolved(argv)?);
                Ok(())
            }
            Instruction::StopSignal { signal } => {
                // Stored in the configuration, which is what Docker does with it: the signal a
                // `docker stop` sends first. The runtime reads it from there when it stops a container.
                self.stop_signal = Some(signal.clone());
                Ok(())
            }
            Instruction::Healthcheck { test, options } => self.healthcheck(test, options, line),
            // `MAINTAINER` is **deprecated** and Docker keeps it for one reason: it sets the image's
            // `author`. That is what this does with it, in the OCI configuration's own field.
            Instruction::Maintainer { name } => {
                self.maintainer = Some(self.expand(name));
                Ok(())
            }
            Instruction::Onbuild { argument } => self.onbuild(argument, line),
            Instruction::Run { command, shell_form } => self.run(command, *shell_form, line),
            Instruction::Copy { sources, destination, chown, from } => match from {
                Some(from) => self.copy_from(from, sources, destination, chown.as_deref(), line),
                None => self.copy(sources, destination, false, chown.as_deref(), line),
            },
            Instruction::Add { sources, destination, chown } => {
                self.copy(sources, destination, true, chown.as_deref(), line)
            }
            Instruction::Unsupported { name, argument } => Err(format!(
                "line {line}: {name} is not implemented yet in this build{}",
                if argument.is_empty() { String::new() } else { format!(" ('{argument}')") }
            )),
        }
    }

    /// The image a `FROM` names: a stage that has already finished, or an image in the store — a build
    /// does not pull behind the
    /// operator's back.
    /// The image a `FROM … AS` (or `COPY --from`) names: a stage this file already **finished** —
    /// by its `AS` name or by its index, Docker's own two ways of naming one — or an image in the store.
    fn base_for(&self, reference: &str, line: usize) -> Result<ImageDocument, String> {
        if let Some(stage) = self.finished_stage(reference) {
            return Ok(stage.image.clone());
        }
        // Not finished, but **named later in the file**: a forward reference, which Docker refuses too (a
        // stage can only build on one that came before it). Said before the store lookup, because "pull
        // it first" would be advice about something that is not an image at all.
        if let Some(name) = self
            .stage_names_ahead()
            .into_iter()
            .find(|name| name.eq_ignore_ascii_case(reference))
        {
            return Err(format!(
                "line {line}: '{name}' is a stage this Dockerfile defines **later**, and a stage can only be \
                 built on one that came before it"
            ));
        }
        self.base_image(reference)
    }

    /// The finished stage a reference names: its `AS` name, or its index (`--from=0`), which is Docker's
    /// own way of naming a stage that has none.
    fn finished_stage(&self, reference: &str) -> Option<&FinishedStage> {
        if let Ok(index) = reference.parse::<usize>() {
            return self.stages.get(index);
        }
        self.stages
            .iter()
            .find(|stage| stage.name.as_deref().map(|name| name.eq_ignore_ascii_case(reference)).unwrap_or(false))
    }

    /// The `AS` names this file defines **after** the instruction being applied, which is what a forward
    /// reference in `COPY --from` looks like. Read from the file's steps, not from state, because the
    /// stages themselves do not exist yet.
    fn stage_names_ahead(&self) -> Vec<String> {
        self.steps_ahead
            .iter()
            .filter_map(|step| match &step.instruction {
                Instruction::From { alias: Some(alias), .. } => Some(alias.clone()),
                _ => None,
            })
            .collect()
    }

    /// Finish the stage in progress: commit its container as an **untagged** image in the store and
    /// materialise the tree a later `COPY --from` reads.
    fn finish_stage(&mut self) -> Result<(), String> {
        if !self.from {
            return Ok(());
        }
        // The container's layer, exactly as the final commit takes it. A range must be archived while
        // the user namespace still lives; files owned by mapped subuids are not host-readable.
        if let Some(record) = self.container.take() {
            let layer_result = commit_running_layer(
                &self.store,
                self.manager,
                self.workspace,
                &record.id,
                &self.owners,
            );
            let _ = self.manager.stop(self.workspace, &record.id, Duration::from_secs(5));
            if let Err(err) = self.manager.remove(self.workspace, &record.id, false) {
                harness_log::warn("harness-docker-build", format!("could not remove the build container: {err}"));
            }
            if let Some(layer) = layer_result? {
                self.diff_ids.push(layer.digest.to_string());
                self.layers.push(layer);
            }
        }
        self.owners.clear();
        self.write_stage_config();
        self.record_stage_cache();
        let config_bytes = serde_json::to_vec(&self.config)
            .map_err(|err| format!("cannot write the stage's configuration: {err}"))?;
        let config = self.store.put_blob_bytes(&config_bytes)?;
        let (id, manifest) = synthesise_manifest(&config, config_bytes.len() as u64, &self.layers)?;
        self.store.put_blob_bytes(&manifest)?;
        let (config_body, platform) = parse_oci_config(&config_bytes)?;
        let image = ImageDocument::new(
            id,
            OCI_MANIFEST,
            platform.unwrap_or_else(Platform::host),
            config,
            config_body,
            self.layers.clone(),
            "built",
        );
        // **Untagged on purpose**: an intermediate is not a build product, and a tag here would make
        // `docker images` claim the file built something it did not (§11.1).
        self.store.put_image(&image)?;
        let tree = self.store.unpacked_tree(&image);
        harness_docker_containers::unpack_image(&self.store, &image, &tree)?;
        self.stages.push(FinishedStage { name: self.current_alias.clone(), image, tree });
        Ok(())
    }

    /// Record the stage that just finished in the cache — its chain of step keys against the layer it
    /// committed — and write the same pair into the configuration as a **label**, which is what
    /// `--cache-from=<image>` reads after the image travelled.
    fn record_stage_cache(&mut self) {
        // A stage that was **replayed** records itself too: the layer it just committed is this stage's
        // diff, and the annotation is what keeps `--cache-from` working from this image onwards.
        if self.cache_key.is_empty() {
            return;
        }
        let Some(layer) = self.layers.last() else { return };
        let pair = format!("{}={}", self.cache_key, layer.digest);
        // The **annotation** is part of the image (it describes what built it) and is written even by
        // `--no-cache`, so the image a cold build produced can still seed someone else's build — which is
        // how Docker's own `--no-cache` behaves, since the image it made is the cache. The store's index
        // is what `--no-cache` refuses to touch.
        if !self.no_cache {
            if let Err(err) = self.cache.record_stage(&self.cache_key, &layer.digest) {
                harness_log::warn("harness-docker-build", format!("cannot record the build cache: {err}"));
            }
        }
        let existing = self.config["config"]["Labels"][STAGE_CACHE_LABEL]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if existing.split(';').any(|entry| entry.trim() == pair) {
            return;
        }
        let merged = if existing.is_empty() { pair } else { format!("{existing};{pair}") };
        set(
            &mut self.config,
            &["config", "Labels", STAGE_CACHE_LABEL],
            serde_json::Value::String(merged),
        );
    }

    /// The stage's configuration, as the commit writes it: the same fields, in the same shape, so a
    /// `FROM <stage>` inherits what the stage had (`ENV`, `WORKDIR`, `CMD`, …) exactly as Docker's does.
    fn write_stage_config(&mut self) {
        set(&mut self.config, &["created"], serde_json::Value::String(chrono::Utc::now().to_rfc3339()));
        set(&mut self.config, &["config", "Env"], strings(&self.env));
        if let Some(cmd) = &self.cmd {
            set(&mut self.config, &["config", "Cmd"], strings(cmd));
        }
        if let Some(entrypoint) = &self.entrypoint {
            set(&mut self.config, &["config", "Entrypoint"], strings(entrypoint));
        }
        if let Some(workdir) = &self.workdir {
            set(&mut self.config, &["config", "WorkingDir"], serde_json::Value::String(workdir.clone()));
        }
        if let Some(user) = &self.user {
            set(&mut self.config, &["config", "User"], serde_json::Value::String(user.clone()));
        }
        set(&mut self.config, &["rootfs", "type"], serde_json::Value::String("layers".to_string()));
        set(&mut self.config, &["rootfs", "diff_ids"], strings(&self.diff_ids));
    }

    fn base_image(&self, image: &str) -> Result<ImageDocument, String> {
        if image == "scratch" {
            return Err(
                "a build `FROM scratch` is not implemented yet in this build: the base image must be in the store \
                 (`docker pull` it on the admin surface first)"
                    .to_string(),
            );
        }
        let reference = ImageRef::parse(image).map_err(|err| format!("FROM '{image}': {err}"))?;
        let digest = self
            .store
            .resolve_reference(&reference)?
            .ok_or_else(|| format!("no image '{reference}' is in the store, so the build cannot start from it; pull it first (`docker pull {reference}`)"))?;
        self.store.get_image(&digest)
    }

    fn read_config(&self, document: &ImageDocument) -> Result<serde_json::Value, String> {
        let path = self.store.blob_path(&document.config);
        let text = fs::read_to_string(&path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        serde_json::from_str(&text).map_err(|err| format!("the base image's configuration is not JSON: {err}"))
    }

    fn declared_diff_ids(&self, config: &serde_json::Value) -> Vec<String> {
        config["rootfs"]["diff_ids"]
            .as_array()
            .map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }

    /// `RUN`: an exec into the build's container, with the environment built so far.
    /// `HEALTHCHECK`: store the check the image's containers are checked with.
    ///
    /// The options are Durations in **Go's spelling** (`30s`, `1m30s`, `500ms`), because that is what
    /// Dockerfiles are written with and what Docker parses; one this build cannot read is refused with the
    /// value in the sentence rather than silently defaulted. The command is kept in Docker's own `Test`
    /// shape so the runner does not have to guess how to run it.
    fn healthcheck(&mut self, test: &[String], options: &[(String, String)], line: usize) -> Result<(), String> {
        let mut check = harness_docker_images::Healthcheck {
            test: test.to_vec(),
            ..harness_docker_images::Healthcheck::default()
        };
        for (name, value) in options {
            match name.as_str() {
                // `--retries` is a **count**, not a duration: it is the only option that is.
                "retries" => {
                    check.retries = value
                        .parse::<u32>()
                        .map_err(|_| format!("line {line}: HEALTHCHECK --retries={value} is not a number"))?
                        .max(1);
                }
                // `--start-interval` (Dockerfile 1.7) is the gap between checks during the start period: this
                // build runs every check on `--interval`, so saying so is better than pretending.
                "start-interval" => {
                    return Err(format!(
                        "line {line}: HEALTHCHECK --start-interval is not implemented in this build: checks run \
                         every --interval, including during the start period"
                    ))
                }
                other => {
                    let nanos = parse_go_duration(value)
                        .map_err(|err| format!("line {line}: HEALTHCHECK --{other}={value}: {err}"))?;
                    match other {
                        "interval" => check.interval_ns = nanos.max(1),
                        "timeout" => check.timeout_ns = nanos.max(1),
                        "start-period" => check.start_period_ns = nanos,
                        _ => {
                            return Err(format!(
                                "line {line}: HEALTHCHECK --{other} is not an option this build reads"
                            ))
                        }
                    }
                }
            }
        }
        self.healthcheck = Some(check);
        Ok(())
    }

    /// `ONBUILD <instruction>`: **store** a trigger, do not run it.
    ///
    /// The inner instruction is parsed here, so a trigger nobody could ever run is refused by the build
    /// that writes it rather than by whoever uses the image next; and the three instructions Docker
    /// refuses inside `ONBUILD` are refused by name. The trigger is recorded as the text the file wrote,
    /// which is what `Config.OnBuild` carries and what a child build re-parses.
    fn onbuild(&mut self, argument: &str, line: usize) -> Result<(), String> {
        let trigger = trigger_to_store(argument).map_err(|err| format!("line {line}: {err}"))?;
        if !self.onbuild.contains(&trigger) {
            self.onbuild.push(trigger);
        }
        Ok(())
    }

    /// The triggers a base image carries, run **now**: a build from an image that has `ONBUILD` runs them
    /// before its own first instruction, in the order the image recorded them, and the image this build
    /// produces does **not** carry them on (Docker's rule: they were the base's).
    fn fire_onbuild(&mut self, from_line: usize) -> Result<(), String> {
        let triggers = self
            .base
            .as_ref()
            .map(|base| base.config_body.onbuild.clone())
            .unwrap_or_default();
        for trigger in triggers {
            self.note(format!(" ---> Executing build trigger: {trigger}"));
            let instruction = dockerfile::parse_one(&trigger).map_err(|err| {
                format!("line {from_line}: the base image's ONBUILD trigger '{trigger}' cannot be read: {err}")
            })?;
            self.apply(&Step { instruction, line: from_line }).map_err(|err| {
                format!("line {from_line}: the base image's ONBUILD trigger '{trigger}': {err}")
            })?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ the build cache

    /// The key of the step about to run: the chain key so far, plus this step's own texts.
    fn step_key_for(&self, texts: &[String]) -> String {
        cache::step_key(&self.cache_key, texts)
    }

    /// The delta a step's key was recorded with, when the cache has it and `--no-cache` is not set.
    fn cached(&self, key: &str) -> Option<Digest> {
        if self.no_cache {
            None
        } else {
            self.cache.step(key)
        }
    }

    /// Replay a cached step: its delta is a layer in the store, unpacked into the stage's overlay with the
    /// same whiteout handling an image's layers get.
    fn replay(&mut self, digest: &Digest) -> Result<(), String> {
        let upper = self.upper()?;
        let layer = self.cache.layer_for(digest);
        harness_docker_containers::rootfs::unpack_layer_into(&self.store, &layer, &upper)
            .map_err(|err| format!("cannot replay a cached step: {err}"))
    }

    /// Advance the chain past a step, whatever happened: a **changed** instruction has to invalidate
    /// everything after it, so even a step that was neither cached nor cacheable feeds the next key.
    fn advance(&mut self, key: String) {
        self.cache_key = key.clone();
        self.stage_step_keys.push(key);
    }

    /// The step ran: record the **delta** it made in the overlay under its key.
    fn record_step(&mut self, key: String, upper: &Path, before: &BTreeMap<PathBuf, cache::Stamp>) -> Result<(), String> {
        if self.no_cache {
            self.advance(key);
            return Ok(());
        }
        let after = cache::snapshot(upper)?;
        let delta = cache::delta(before, &after);
        if let Some(layer) = self.cache.store_delta(&self.store, upper, &delta, &self.owners)? {
            self.cache.record_step(&key, &layer.digest)?;
        }
        self.advance(key);
        Ok(())
    }

    /// The key the stage being applied would end on, computed **without running it**: the same chain the
    /// steps would build (the base, then each instruction's own texts), which is what `--cache-from`
    /// matches a recorded stage against.
    ///
    /// The stage's steps are exactly what follows the `FROM` in the file, so this walks them. A step whose
    /// sources cannot be read (a context file that is not there) simply makes the chain un-matchable, and
    /// the build proceeds cold — the error it would really hit comes later, from the step itself.
    fn stage_chain_key(&self) -> Option<String> {
        let mut key = self.cache_key.clone();
        for step in &self.steps_ahead {
            match &step.instruction {
                Instruction::From { .. } => break,
                // A `COPY --from` reads another **stage**, whose identity is not known until that stage has
                // run: a stage that depends on one cannot be matched ahead of time, and says so by not
                // matching (the build then runs it).
                Instruction::Copy { from: Some(_), .. } => return None,
                Instruction::Copy { sources, destination, chown, from: None } => {
                    let mut texts = vec![
                        format!("COPY {}", sources.join(" ")),
                        format!("to:{}", self.absolute(&self.expand(destination))),
                        format!("chown:{}", chown.clone().unwrap_or_default()),
                    ];
                    texts.extend(self.source_fingerprint(sources, step.line).ok()?);
                    key = cache::step_key(&key, &texts);
                }
                Instruction::Add { sources, destination, chown } => {
                    let mut texts = vec![
                        format!("ADD {}", sources.join(" ")),
                        format!("to:{}", self.absolute(&self.expand(destination))),
                        format!("chown:{}", chown.clone().unwrap_or_default()),
                    ];
                    texts.extend(self.source_fingerprint(sources, step.line).ok()?);
                    key = cache::step_key(&key, &texts);
                }
                _ => key = cache::step_key(&key, &[step_text(step)]),
            }
        }
        Some(key)
    }

    /// Read the `--cache-from` images and put the stages they recorded into the cache: their configuration
    /// carries `<chain key>=<layer digest>` (written by this engine when it built them), and the layers
    /// travel with the image, so a stage that was built on another machine can be replayed here.
    fn seed_from_cache_images(&mut self) {
        let images = self.cache_from.clone();
        for reference in &images {
            let digest = match self.store.resolve_reference(reference) {
                Ok(Some(digest)) => digest,
                Ok(None) => {
                    harness_log::info(
                        "harness-docker-build",
                        format!("--cache-from={reference} is not in the store, so it seeded nothing"),
                    );
                    continue;
                }
                Err(err) => {
                    harness_log::warn("harness-docker-build", format!("--cache-from={reference}: {err}"));
                    continue;
                }
            };
            let document = match self.store.get_image(&digest) {
                Ok(document) => document,
                Err(err) => {
                    harness_log::warn("harness-docker-build", format!("--cache-from={reference}: {err}"));
                    continue;
                }
            };
            let Some(annotation) = document.config_body.labels.get(STAGE_CACHE_LABEL) else {
                harness_log::info(
                    "harness-docker-build",
                    format!("--cache-from={reference} records no build-cache stages, so it seeded nothing"),
                );
                continue;
            };
            for pair in annotation.split(';').filter(|pair| !pair.trim().is_empty()) {
                let Some((key, digest)) = pair.split_once('=') else { continue };
                let Ok(digest) = Digest::parse(digest.trim()) else { continue };
                // Only what this store actually holds: an image that arrived without a layer (a broken
                // archive, a pruned blob) seeds nothing rather than a lie.
                if self.store.blob_path(&digest).is_file() {
                    if let Err(err) = self.cache.record_stage(key.trim(), &digest) {
                        harness_log::warn("harness-docker-build", format!("--cache-from={reference}: {err}"));
                    }
                }
            }
        }
    }

    /// What a `COPY`/`ADD` reads, as text for the key: each resolved source's path, mode and contents.
    ///
    /// This is what makes the key **content-addressed**: changing one byte of a file the step copies
    /// changes the key, and a step that copies nothing different is a hit whatever the clock says.
    fn source_fingerprint(&self, sources: &[String], line: usize) -> Result<Vec<String>, String> {
        let mut texts = Vec::new();
        for source in sources {
            let from = self.context_source(source, line)?;
            texts.push(format!("source:{source}"));
            fingerprint_entry(&from, &from, &mut texts)?;
        }
        Ok(texts)
    }

    fn run(&mut self, command: &[String], shell_form: bool, line: usize) -> Result<(), String> {
        // A stage `--cache-from` matched whole: its layer is already in the overlay, so the step that
        // would produce it is skipped (the metadata steps still apply).
        if self.skip_layer_steps {
            return Ok(());
        }
        self.ensure_container()?;
        let argv = if shell_form {
            let mut argv = self.shell.clone();
            let script = command.first().cloned().unwrap_or_default();
            argv.push(match &self.workdir {
                Some(directory) => format!("cd {} && {}", quote(directory), script),
                None => script,
            });
            argv
        } else if let Some(directory) = self.workdir.clone() {
            // The exec form asks for no shell, so a `WORKDIR` is applied by the one shell that is left:
            // `sh -c 'cd "$1" && shift && exec "$@"' sh <dir> <argv…>` passes the command through
            // untouched (no string interpolation of the caller's own words).
            let mut argv = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "cd \"$1\" && shift && exec \"$@\"".to_string(),
                "sh".to_string(),
                directory,
            ];
            argv.extend(command.iter().cloned());
            argv
        } else {
            command.to_vec()
        };
        let env = self.run_environment();
        // The key is the step's own text. The **environment**, `WORKDIR` and `SHELL` are not in it on
        // purpose: every instruction that sets one advances the chain key (that is what the parent is),
        // so a change to any of them already invalidates this step — exactly Docker's mechanism, and it
        // is what lets `--cache-from` recompute the chain without running the file.
        let key = self.step_key_for(&[step_text(&Step { instruction: Instruction::Run { command: command.to_vec(), shell_form }, line })]);
        if let Some(delta) = self.cached(&key) {
            self.replay(&delta)?;
            self.note(" ---> Using cache".to_string());
            self.advance(key);
            return Ok(());
        }
        let upper = self.upper()?;
        let before = if self.no_cache { BTreeMap::new() } else { cache::snapshot(&upper)? };
        let name = self.container.as_ref().expect("ensured").name.clone();
        let output = self.manager.exec(self.workspace, &name, &argv, &env).map_err(|err| {
            format!(
                "line {line}: the command could not run: {err} (a RUN needs an image with a shell in it, and \
                 /bin/sh specifically)"
            )
        })?;
        for text in [output.stdout.as_str(), output.stderr.as_str()] {
            for text in text.lines().take(40) {
                self.note(format!(" ---> {text}"));
            }
        }
        if !output.exit.succeeded() {
            // The command's own words are the answer: `apt-get update` exiting 100 means nothing next to
            // apt's *"setgroups 65534 failed"*. The last lines are the ones that say why.
            let (stdout, stderr) = (output.stdout.as_str(), output.stderr.as_str());
            let tail: Vec<&str> = stdout.lines().chain(stderr.lines()).filter(|line| !line.trim().is_empty()).collect();
            let tail = tail[tail.len().saturating_sub(6)..].join("\n");
            let hint = if stdout.contains("setgroups") || stderr.contains("setgroups") || stdout.contains("seteuid") {
                "\n\n(a container maps **one** uid — the operator's — so a program that drops privileges inside it cannot: \
                 apt has its own `_apt` user, and `RUN echo 'APT::Sandbox::User \"root\";' > /etc/apt/apt.conf.d/99-single-uid` \
                 is what makes it work here; §7.2)"
            } else {
                ""
            };
            return Err(format!(
                "line {line}: the command in `RUN` failed with {}{}{}",
                output.exit.code,
                if tail.is_empty() { String::new() } else { format!(":\n{tail}") },
                hint
            ));
        }
        self.record_step(key, &upper, &before)?;
        Ok(())
    }

    /// `COPY`/`ADD`: from the context into the build's tree (the overlay's upper, which is exactly what
    /// the layer this build commits will hold).
    fn copy(&mut self, sources: &[String], destination: &str, add: bool, chown: Option<&str>, line: usize) -> Result<(), String> {
        if self.skip_layer_steps {
            return Ok(());
        }
        // The container (and with it the unpacked image the copy lands beside) is made **first**: a
        // `--chown` **name** is looked up in the image's own files, which only exist on this side once
        // the image has been unpacked.
        let upper = self.upper()?;
        let owner = match chown {
            Some(spec) => Some(self.resolve_chown(spec, line)?),
            None => None,
        };
        let several = sources.len() > 1;
        let destination = self.absolute(&self.expand(destination));
        let explicit_directory = destination.ends_with('/');
        // The step's key: the instruction, the destination and **what the sources hold**, so a copy that
        // would carry the same bytes is a hit and one byte different is not.
        let mut texts = vec![
            format!("{} {}", if add { "ADD" } else { "COPY" }, sources.join(" ")),
            format!("to:{destination}"),
            format!("chown:{}", chown.unwrap_or_default()),
        ];
        // A URL is not in the context: its own text (with the URL in it) is what its key has, and there is
        // no local file to fingerprint.
        let local: Vec<String> = sources.iter().filter(|source| remote_url(source).is_none()).cloned().collect();
        texts.extend(self.source_fingerprint(&local, line)?);
        let key = self.step_key_for(&texts);
        if let Some(delta) = self.cached(&key) {
            self.replay(&delta)?;
            self.note(" ---> Using cache".to_string());
            self.advance(key);
            return Ok(());
        }
        let before = if self.no_cache { BTreeMap::new() } else { cache::snapshot(&upper)? };
        for source in sources {
            // **`ADD <url>`**: the one form of the two instructions that a URL is allowed in, and the only
            // one that writes bytes the build context does not hold. Docker's rules, each of them a
            // sentence when it is broken: the file is **not** unpacked (even if it is a tar), its
            // permissions are 600, its `mtime` comes from the server's `Last-Modified`, the name comes from
            // the URL's path when the destination is a directory (or when several sources are named), and
            // otherwise the destination *is* the file's name.
            if let Some(url) = remote_url(source) {
                if !add {
                    return Err(format!(
                        "line {line}: COPY cannot take a URL ('{source}'); `ADD {source} {destination}` is the \
                         instruction that fetches one"
                    ));
                }
                let name = url_file_name(&url).map_err(|err| format!("line {line}: {err}"))?;
                let mut target = upper.join(destination.trim_start_matches('/'));
                if several || explicit_directory {
                    target = target.join(&name);
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
                }
                fetch_url_to(&url, &target, ADD_SIZE_CEILING).map_err(|err| format!("line {line}: {err}"))?;
                if let Some((uid, gid)) = owner {
                    self.record_owners(&upper, &target, uid, gid)?;
                }
                self.note(format!(" ---> {}", destination));
                continue;
            }
            let from = self.context_source(source, line)?;
            let directory_source = from.is_dir();
            // Both paths are in the **image**; the upper directory is where they live on this side.
            let mut target = upper.join(destination.trim_start_matches('/'));
            if !directory_source && (several || explicit_directory) {
                target = target.join(from.file_name().unwrap_or_default());
            }
            let relative = from.strip_prefix(&self.context).unwrap_or(&from).to_path_buf();
            copy_tree(&from, &target, &upper, &self.ignore, &relative)?;
            if let Some((uid, gid)) = owner {
                self.record_owners(&upper, &target, uid, gid)?;
            }
            self.note(format!(" ---> {}", destination));
        }
        self.record_step(key, &upper, &before)?;
        Ok(())
    }

    /// `COPY --from=<stage|image> <src>… <dest>`: another filesystem, not the build context.
    ///
    /// The source is a path **inside that stage's root** (absolute, as Dockerfiles write it), and the
    /// destination rules are the build context's: with several sources or a trailing slash the entries go
    /// **inside** the destination, and otherwise the destination is the entry itself. `--chown` applies as
    /// it does anywhere else, and the same `.dockerignore`-free walk copies directories, symlinks and
    /// modes.
    ///
    /// What is refused, by name: a stage that has not finished (including the one in progress — a stage
    /// cannot copy from itself), a name the file defines later, and a wildcard anywhere but the last path
    /// component (Docker's globs are `filepath.Match`; `**` and a pattern in a directory component are not
    /// something this build reads).
    fn copy_from(
        &mut self,
        from: &str,
        sources: &[String],
        destination: &str,
        chown: Option<&str>,
        line: usize,
    ) -> Result<(), String> {
        if self.skip_layer_steps {
            return Ok(());
        }
        if self
            .current_alias
            .as_deref()
            .map(|alias| alias.eq_ignore_ascii_case(from))
            .unwrap_or(false)
        {
            return Err(format!(
                "line {line}: `COPY --from={from}` names the stage this instruction is **in**, and a stage \
                 cannot copy from itself"
            ));
        }
        // A finished **stage** already has its tree (materialised when it finished); an **image** is
        // unpacked here, once, the same way a container's image is. The **source's identity** comes out of
        // the same match: it is what the step's cache key needs, because the step reads that filesystem
        // and not the context.
        let (tree, source_id) = match self.finished_stage(from) {
            Some(stage) => (stage.tree.clone(), stage.image.id.clone()),
            None => {
                let image = self.base_for(from, line).map_err(|err| {
                    format!("line {line}: COPY --from={from}: no stage by that name, and {err}")
                })?;
                let tree = self.store.unpacked_tree(&image);
                harness_docker_containers::unpack_image(&self.store, &image, &tree)
                    .map_err(|err| format!("line {line}: cannot read the filesystem of '{from}': {err}"))?;
                (tree, image.id)
            }
        };
        let owner = match chown {
            Some(spec) => Some(self.resolve_chown(spec, line)?),
            None => None,
        };
        let upper = self.upper()?;
        let several = sources.len() > 1;
        let destination = self.absolute(&self.expand(destination));
        let explicit_directory = destination.ends_with('/');
        // The key: the instruction, the destination and the **source's identity** — a stage or image whose
        // content changed changes this key, so nothing stale is replayed.
        let key = self.step_key_for(&[
            format!("COPY --from={from} {}", sources.join(" ")),
            format!("to:{destination}"),
            format!("chown:{}", chown.unwrap_or_default()),
            format!("source:{source_id}"),
        ]);
        if let Some(delta) = self.cached(&key) {
            self.replay(&delta)?;
            self.note(" ---> Using cache".to_string());
            self.advance(key);
            return Ok(());
        }
        let before = if self.no_cache { BTreeMap::new() } else { cache::snapshot(&upper)? };
        for source in sources {
            for entry in self.stage_entries(&tree, source, line)? {
                let name = entry.file_name().unwrap_or_default().to_os_string();
                let mut target = upper.join(destination.trim_start_matches('/'));
                if several || explicit_directory || entry.is_dir() {
                    target = target.join(&name);
                }
                copy_tree(&entry, &target, &upper, &dockerignore::DockerIgnore::default(), Path::new(""))
                    .map_err(|err| format!("line {line}: {err}"))?;
                if let Some((uid, gid)) = owner {
                    self.record_owners(&upper, &target, uid, gid)?;
                }
            }
            self.note(format!(" ---> {}", destination));
        }
        self.record_step(key, &upper, &before)?;
        Ok(())
    }

    /// The entries a `COPY --from` source names inside a stage's tree: the path itself, or every match
    /// when its **last** component holds a wildcard.
    fn stage_entries(&self, tree: &Path, source: &str, line: usize) -> Result<Vec<PathBuf>, String> {
        let relative = source.trim_start_matches('/');
        if relative.split('/').any(|component| component == "..") {
            return Err(format!("line {line}: '{source}' climbs out of the stage's filesystem"));
        }
        if relative.contains('*') || relative.contains('?') {
            let (directory, pattern) = match relative.rsplit_once('/') {
                Some((directory, pattern)) => (directory.to_string(), pattern.to_string()),
                None => (String::new(), relative.to_string()),
            };
            if directory.contains('*') || directory.contains('?') || pattern.contains("**") {
                return Err(format!(
                    "line {line}: '{source}' is a wildcard this build does not read: only the **last** path \
                     component may hold one"
                ));
            }
            let directory = tree.join(&directory);
            let entries = fs::read_dir(&directory)
                .map_err(|err| format!("line {line}: cannot read '{}' in the stage: {err}", directory.display()))?;
            let mut matches: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(|name| glob_matches(&pattern, name))
                        .unwrap_or(false)
                })
                .collect();
            matches.sort();
            if matches.is_empty() {
                return Err(format!("line {line}: '{source}' matches nothing in the stage"));
            }
            return Ok(matches);
        }
        let path = tree.join(&relative);
        if !path.exists() {
            return Err(format!("line {line}: '{source}' is not in the stage's filesystem"));
        }
        Ok(vec![path])
    }

    /// Who `--chown` names, as a numeric pair.
    ///
    /// A number is taken as it is; a **name** is looked up in the image's own `/etc/passwd` and
    /// `/etc/group`, which is where Docker looks too — the image's files are on this side as the
    /// unpacked tree, so the lookup is a read rather than anything the container has to do. A name the
    /// image does not have is a refusal with a sentence, never a silent `0:0`.
    fn resolve_chown(&self, spec: &str, line: usize) -> Result<(u32, u32), String> {
        let (user, group) = match spec.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None => (spec, None),
        };
        let uid = if user.is_empty() {
            0
        } else if let Ok(uid) = user.parse::<u32>() {
            uid
        } else {
            self.image_id_of(user, "/etc/passwd", line)?
        };
        let gid = match group {
            None | Some("") => uid,
            Some(group) => match group.parse::<u32>() {
                Ok(gid) => gid,
                Err(_) => self.image_id_of(group, "/etc/group", line)?,
            },
        };
        Ok((uid, gid))
    }

    /// The id a name has in the image's own `/etc/passwd` (or `/etc/group`).
    fn image_id_of(&self, name: &str, file: &str, line: usize) -> Result<u32, String> {
        // Both files name the id in their third field: `/etc/passwd` is `name:password:uid:gid:…` and
        // `/etc/group` is `name:password:gid:…`.
        let id_field = 2;
        let Some(base) = &self.base else {
            return Err(format!("line {line}: --chown={name} needs a base image to look the name up in"));
        };
        // The container's upper wins over the image when the build has changed the file, and the image's
        // own tree is the lower half.
        let tree = self
            .manager
            .store()
            .root()
            .join("unpacked")
            .join("sha256")
            .join(base.id.hex());
        // The container's own upper wins over the image when the build has already changed the file;
        // asking for it must not **create** a container just to look a name up, so it is only consulted
        // when the build already has one.
        let changed = self
            .container
            .as_ref()
            .map(|record| record.bundle.join("upper").join(file.trim_start_matches('/')));
        let candidates = [changed, Some(tree.join(file.trim_start_matches('/')))];
        for path in candidates.into_iter().flatten() {
            let Ok(text) = fs::read_to_string(&path) else { continue };
            for entry in text.lines() {
                let fields: Vec<&str> = entry.split(':').collect();
                if fields.first() == Some(&name) {
                    if let Some(id) = fields.get(id_field).and_then(|id| id.parse::<u32>().ok()) {
                        return Ok(id);
                    }
                }
            }
        }
        Err(format!(
            "line {line}: the image has no {file} entry for '{name}', so --chown={name} cannot be honoured; use a \
             numeric id, or add the user to the image"
        ))
    }

    /// Remember the owner of everything a `COPY --chown` put at `target` (the whole subtree for a
    /// directory), in the image's own path spelling.
    fn record_owners(&mut self, upper: &Path, target: &Path, uid: u32, gid: u32) -> Result<(), String> {
        let mut stack = vec![target.to_path_buf()];
        while let Some(path) = stack.pop() {
            if let Ok(inside) = path.strip_prefix(upper) {
                self.owners.insert(inside.to_path_buf(), (uid, gid));
            }
            if path.is_dir() {
                for entry in fs::read_dir(&path).map_err(|err| format!("cannot read {}: {err}", path.display()))? {
                    stack.push(entry.map_err(|err| format!("cannot read {}: {err}", path.display()))?.path());
                }
            }
        }
        Ok(())
    }

    /// A `COPY` source, checked to be inside the context.
    fn context_source(&self, source: &str, line: usize) -> Result<PathBuf, String> {
        let relative = source.trim_start_matches("./");
        let path = if source.starts_with('/') {
            PathBuf::from(relative)
        } else {
            self.context.join(relative)
        };
        let normalised = normalise(&path);
        if !normalised.starts_with(&self.context) {
            return Err(format!("line {line}: '{source}' is outside the build context"));
        }
        if !normalised.exists() {
            return Err(format!("line {line}: '{source}' is not in the build context"));
        }
        // The context's `.dockerignore` decides what the context **is**: a source it excludes is not there
        // to copy, and saying so beats copying a file the operator meant to keep out.
        let relative = normalised.strip_prefix(&self.context).unwrap_or(&normalised);
        let is_dir = normalised.is_dir();
        if self.ignore.ignored(relative, is_dir) {
            return Err(format!(
                "line {line}: '{source}' is excluded by the build context's .dockerignore, so it cannot be copied into the image"
            ));
        }
        Ok(normalised)
    }

    fn resolved(&self, argv: &[String]) -> Result<Vec<String>, String> {
        if argv.is_empty() {
            return Err("CMD/ENTRYPOINT needs a command".to_string());
        }
        Ok(argv.to_vec())
    }

    /// The container the build works in, created on first use (a `FROM` + metadata-only Dockerfile
    /// never needs one).
    fn ensure_container(&mut self) -> Result<(), String> {
        if self.container.is_some() {
            return Ok(());
        }
        let Some(base) = self.base.clone() else {
            return Err("the Dockerfile uses the filesystem before any FROM".to_string());
        };
        let request = CreateRequest {
            name: normalize_name(&self.name)?,
            session: Some("build".to_string()),
            entrypoint: None,
            // A container that stays up: every RUN is an exec into it, so the overlay's upper is the
            // build's own diff and nothing has to be copied between steps.
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "while :; do sleep 3600; done".to_string(),
            ],
            env: self.env.clone(),
            workdir: self.workdir.clone(),
            user: self.user.clone(),
            hostname: None,
            volumes: Vec::new(),
            // A build container sees the store's image tree and nothing the operator owns: a Dockerfile
            // cannot name a host path, and the engine has no `-v` to give it one.
            binds: Vec::new(),
            ports: Vec::new(),
            exposed_ports: Vec::new(),
            // The manager reads this: a **build** container must not have the image's non-root owners
            // applied to it. That application is a `chown`, and a `chown` on an overlay file copies it
            // up — so the base image's `root:shadow` files would land in the layer this build commits,
            // as if the Dockerfile had touched them. The base's ownership is already in the base layers,
            // and it is applied again when a container is run from the finished image.
            labels: [("harness.build".to_string(), "1".to_string())].into_iter().collect(),
            tty: false,
            stdin_open: false,
            healthcheck: None,
            memory_limit: None,
            cpu_limit: None,
            auto_remove: false,
        };
        let record = self.manager.create(self.workspace, &base, &request).map_err(|err| {
            format!("the build could not create its container: {err}")
        })?;
        self.manager
            .start(self.workspace, &record.id)
            .map_err(|err| format!("the build could not start its container (a RUN needs a shell in the image): {err}"))?;
        self.container = Some(record);
        Ok(())
    }

    /// Stop and remove the build's container, whatever happened: a failed build must leave nothing behind.
    fn discard(&mut self) {
        if let Some(record) = self.container.take() {
            let _ = self.manager.stop(self.workspace, &record.id, Duration::from_secs(5));
            if let Err(err) = self.manager.remove(self.workspace, &record.id, false) {
                harness_log::warn("harness-docker-build", format!("could not remove the build container: {err}"));
            }
        }
    }

    fn upper(&mut self) -> Result<PathBuf, String> {
        self.ensure_container()?;
        let record = self.container.as_ref().expect("ensured");
        let upper = record.bundle.join("upper");
        fs::create_dir_all(&upper).map_err(|err| format!("cannot create {}: {err}", upper.display()))?;
        Ok(upper)
    }

    /// A directory inside the tree the build is making (the overlay's upper, where the merged view would
    /// show it).
    fn make_directory(&mut self, path: &str) -> Result<(), String> {
        // The container is only created when there is a filesystem to touch, and a metadata-only
        // instruction set does not need one: `WORKDIR` on a `scratch`-less build always does.
        let upper = self.upper()?;
        let target = upper.join(path.trim_start_matches('/'));
        fs::create_dir_all(&target).map_err(|err| format!("cannot create {}: {err}", target.display()))
    }

    /// The environment a `RUN` sees: the build args, with `ENV` winning over them (Docker's order).
    fn run_environment(&self) -> Vec<String> {
        let mut env: Vec<String> = self
            .args
            .iter()
            .filter(|(name, _)| !self.env.iter().any(|pair| pair.starts_with(&format!("{name}="))))
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        env.extend(self.env.iter().cloned());
        env
    }

    fn set_env(&mut self, key: &str, value: &str) {
        let pair = format!("{key}={value}");
        match self.env.iter_mut().find(|existing| existing.starts_with(&format!("{key}="))) {
            Some(existing) => *existing = pair,
            None => self.env.push(pair),
        }
    }

    /// `$VAR` and `${VAR}` expansion, from the build args and the environment — what Docker applies to
    /// the instructions that take a value.
    fn expand(&self, text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(index) = rest.find('$') {
            out.push_str(&rest[..index]);
            let after = &rest[index + 1..];
            let (name, consumed) = if let Some(stripped) = after.strip_prefix('{') {
                match stripped.find('}') {
                    Some(end) => (&stripped[..end], end + 2),
                    None => {
                        out.push('$');
                        rest = after;
                        continue;
                    }
                }
            } else {
                let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
                if end == 0 {
                    out.push('$');
                    rest = after;
                    continue;
                }
                (&after[..end], end)
            };
            match self.value_of(name) {
                Some(value) => out.push_str(&value),
                None => out.push_str(&rest[index..index + 1 + consumed]),
            }
            rest = &rest[index + 1 + consumed..];
        }
        out.push_str(rest);
        out
    }

    fn value_of(&self, name: &str) -> Option<String> {
        if let Some(pair) = self.env.iter().rev().find(|pair| pair.starts_with(&format!("{name}="))) {
            return pair.split_once('=').map(|(_, value)| value.to_string());
        }
        self.args.get(name).cloned()
    }

    /// An absolute path in the image, resolved the way Docker resolves one: relative to the current
    /// `WORKDIR`.
    fn absolute(&self, path: &str) -> String {
        if path.starts_with('/') {
            return path.to_string();
        }
        match &self.workdir {
            Some(directory) => format!("{}/{}", directory.trim_end_matches('/'), path),
            None => format!("/{path}"),
        }
    }

    /// Commit: the upper as a layer (when there is one), the configuration merged, the manifest written
    /// and the tags pointed at it.
    fn commit(&mut self, request: &BuildRequest) -> Result<(ImageDocument, Vec<ImageRef>), String> {
        if let Some(record) = self.container.take() {
            let layer_result = commit_running_layer(
                &self.store,
                self.manager,
                self.workspace,
                &record.id,
                &self.owners,
            );
            let _ = self.manager.stop(self.workspace, &record.id, Duration::from_secs(5));
            if let Err(err) = self.manager.remove(self.workspace, &record.id, false) {
                harness_log::warn("harness-docker-build", format!("could not remove the build container: {err}"));
            }
            if let Some(layer) = layer_result? {
                self.diff_ids.push(layer.digest.to_string());
                self.layers.push(layer);
            }
        }

        self.record_stage_cache();
        let now = chrono::Utc::now().to_rfc3339();
        set(&mut self.config, &["created"], serde_json::Value::String(now.clone()));
        set(&mut self.config, &["config", "Env"], strings(&self.env));
        if let Some(cmd) = &self.cmd {
            set(&mut self.config, &["config", "Cmd"], strings(cmd));
        }
        if let Some(entrypoint) = &self.entrypoint {
            set(&mut self.config, &["config", "Entrypoint"], strings(entrypoint));
        }
        if let Some(workdir) = &self.workdir {
            set(&mut self.config, &["config", "WorkingDir"], serde_json::Value::String(workdir.clone()));
        }
        if let Some(user) = &self.user {
            set(&mut self.config, &["config", "User"], serde_json::Value::String(user.clone()));
        }
        for port in &self.extra_ports {
            let port = if port.contains('/') { port.clone() } else { format!("{port}/tcp") };
            set(&mut self.config, &["config", "ExposedPorts", &port], serde_json::json!({}));
        }
        for (key, value) in &self.extra_labels {
            set(&mut self.config, &["config", "Labels", key], serde_json::Value::String(value.clone()));
        }
        for volume in &self.extra_volumes {
            set(&mut self.config, &["config", "Volumes", volume], serde_json::json!({}));
        }
        if let Some(signal) = &self.stop_signal {
            set(&mut self.config, &["config", "StopSignal"], serde_json::Value::String(signal.clone()));
        }
        if !self.onbuild.is_empty() {
            set(&mut self.config, &["config", "OnBuild"], strings(&self.onbuild));
        }
        if let Some(author) = &self.maintainer {
            // The OCI configuration's own `author`, which is where `MAINTAINER` has always landed.
            set(&mut self.config, &["author"], serde_json::Value::String(author.clone()));
        }
        if let Some(check) = &self.healthcheck {
            // The OCI shape another engine reads: `Test` plus the durations in **nanoseconds**.
            set(
                &mut self.config,
                &["config", "Healthcheck"],
                serde_json::json!({
                    "Test": check.test,
                    "Interval": check.interval_ns,
                    "Timeout": check.timeout_ns,
                    "StartPeriod": check.start_period_ns,
                    "Retries": check.retries,
                }),
            );
        }
        set(&mut self.config, &["rootfs", "type"], serde_json::Value::String("layers".to_string()));
        set(&mut self.config, &["rootfs", "diff_ids"], strings(&self.diff_ids));
        let mut history = self.config["history"].as_array().cloned().unwrap_or_default();
        // An `ONBUILD` changes no files: the classic builder records it as an **empty layer**, which is
        // what keeps `docker history`'s SIZE column paired with the layers that do exist (§6.6).
        for trigger in &self.onbuild {
            history.push(serde_json::json!({
                "created": now,
                "created_by": format!("ONBUILD {trigger}"),
                "empty_layer": true,
            }));
        }
        history.push(serde_json::json!({ "created": now, "created_by": "harness-docker-build" }));
        set(&mut self.config, &["history"], serde_json::Value::Array(history));

        let config_bytes = serde_json::to_vec(&self.config)
            .map_err(|err| format!("cannot write the image's configuration: {err}"))?;
        let config = self.store.put_blob_bytes(&config_bytes)?;
        let (id, manifest) = synthesise_manifest(&config, config_bytes.len() as u64, &self.layers)?;
        self.store.put_blob_bytes(&manifest)?;
        let (config_body, platform) = parse_oci_config(&config_bytes)?;
        let document = ImageDocument::new(
            id,
            OCI_MANIFEST,
            platform.unwrap_or_else(Platform::host),
            config,
            config_body,
            self.layers.clone(),
            "built",
        );
        self.store.put_image(&document)?;
        let mut refs = Vec::new();
        for reference in &request.tags {
            self.store.add_ref(&document.id, reference.clone())?;
            refs.push(reference.clone());
        }
        Ok((self.store.get_image(&document.id)?, refs))
    }
}

/// A single-quoted shell word, which is what a path in a `cd` needs.
pub(crate) fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}
