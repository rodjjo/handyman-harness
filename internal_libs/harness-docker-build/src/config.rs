//! The configuration and history instructions: merging an image's OCI configuration (`docker commit` and
//! its `--change` list), the text a step is logged and keyed by, the `ONBUILD` trigger check and Go's
//! duration spelling.
//!
//! Child of the crate root; the build engine lives in `build` and the layer adapters in `layer`.

use std::collections::BTreeMap;
use std::fs;

use harness_docker_containers::{ContainerManager, WorkspaceRef};
use harness_docker_images::archive::{synthesise_manifest, OCI_MANIFEST};
use harness_docker_images::{parse_oci_config, ImageDocument, ImageRef, Platform};

use crate::dockerfile::{self, Instruction, Step};
use crate::layer::commit_layer;

/// The trigger an `ONBUILD` stores, checked — the one place both the build path and a `commit --change`
/// go through.
///
/// The instruction is **parsed now**, so a trigger nobody could run is refused by whatever writes it
/// rather than by the next person who builds from the image; and the three instructions Docker refuses
/// inside `ONBUILD` are refused by name: a `FROM` would start the build it is supposed to run in, and
/// `MAINTAINER`/`ONBUILD` are not things a child build can run.
pub(crate) fn trigger_to_store(argument: &str) -> Result<String, String> {
    let inner = dockerfile::parse_one(argument).map_err(|err| format!("ONBUILD: {err}"))?;
    match inner.name() {
        "FROM" | "MAINTAINER" | "ONBUILD" => Err(format!(
            "`ONBUILD {}` cannot be stored: {} is not an instruction that can be deferred to a build from this \
             image",
            inner.name(),
            inner.name()
        )),
        _ => {
            let text = step_text(&Step { instruction: inner, line: 0 });
            Ok(text.strip_prefix("ONBUILD ").unwrap_or(&text).to_string())
        }
    }
}

/// The Dockerfile line a progress line repeats, the way the classic client prints it.
pub(crate) fn step_text(step: &Step) -> String {
    match &step.instruction {
        Instruction::From { image, alias } => match alias {
            Some(alias) => format!("FROM {image} AS {alias}"),
            None => format!("FROM {image}"),
        },
        Instruction::Run { command, shell_form } => {
            if *shell_form {
                format!("RUN {}", command.join(" "))
            } else {
                format!("RUN [{}]", command.iter().map(|word| format!("\"{word}\"")).collect::<Vec<_>>().join(", "))
            }
        }
        Instruction::Copy { sources, destination, chown, from } => {
            format!(
                "COPY {}{}{} {}",
                from.as_ref().map(|stage| format!("--from={stage} ")).unwrap_or_default(),
                chown.as_ref().map(|c| format!("--chown={c} ")).unwrap_or_default(),
                sources.join(" "),
                destination
            )
        }
        Instruction::Add { sources, destination, chown } => {
            format!("ADD {}{} {}", chown.as_ref().map(|c| format!("--chown={c} ")).unwrap_or_default(), sources.join(" "), destination)
        }
        Instruction::Env { pairs } => {
            format!("ENV {}", pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "))
        }
        Instruction::Arg { name, default } => match default {
            Some(default) => format!("ARG {name}={default}"),
            None => format!("ARG {name}"),
        },
        Instruction::Workdir { path } => format!("WORKDIR {path}"),
        Instruction::User { user } => format!("USER {user}"),
        Instruction::Cmd { argv } => format!("CMD [{}]", argv.join(", ")),
        Instruction::Entrypoint { argv } => format!("ENTRYPOINT [{}]", argv.join(", ")),
        Instruction::Expose { ports } => format!("EXPOSE {}", ports.join(" ")),
        Instruction::Label { pairs } => {
            format!("LABEL {}", pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "))
        }
        Instruction::Volume { paths } => format!("VOLUME [{}]", paths.join(", ")),
        Instruction::Shell { argv } => format!("SHELL [{}]", argv.join(", ")),
        Instruction::StopSignal { signal } => format!("STOPSIGNAL {signal}"),
        Instruction::Onbuild { argument } => format!("ONBUILD {argument}"),
        Instruction::Maintainer { name } => format!("MAINTAINER {name}"),
        Instruction::Healthcheck { test, options } => {
            let mut text = String::from("HEALTHCHECK");
            for (name, value) in options {
                text.push_str(&format!(" --{name}={value}"));
            }
            match test.first().map(String::as_str) {
                Some("NONE") => text.push_str(" NONE"),
                Some("CMD-SHELL") => text.push_str(&format!(" CMD {}", test.get(1).cloned().unwrap_or_default())),
                _ => text.push_str(&format!(" CMD [{}]", test[1..].iter().map(|word| format!("\"{word}\"")).collect::<Vec<_>>().join(", "))),
            }
            text
        }
        Instruction::Unsupported { name, argument } => format!("{name} {argument}").trim_end().to_string(),
    }
}

/// What a `docker commit` asks for.
#[derive(Debug, Clone)]
pub struct CommitRequest {
    /// The container, by id or name.
    pub container: String,
    /// The tags to point at the image it produces.
    pub tags: Vec<ImageRef>,
    /// The commit's message, stored on the configuration.
    pub comment: Option<String>,
    /// Who committed it, stored on the configuration.
    pub author: Option<String>,
    /// Configuration changes, each written like a Dockerfile instruction (`CMD ["x"]`, `ENV a=b`…).
    pub changes: Vec<String>,
}

/// Turn a container's filesystem into an image (`docker commit`).
///
/// The same engine a build uses, on the same seam: the container's overlay **upper** is the diff, so it
/// becomes one layer over the image the container was created from, and the configuration it inherits is
/// the one that image had plus whatever `changes` say. `changes` are read by the **same parser** a
/// Dockerfile is, and only the metadata instructions are allowed in them: a `RUN` or a `COPY` in a commit
/// is refused, because a commit changes no files — it copies the ones the container already has.
pub fn commit_container(
    manager: &ContainerManager,
    workspace: &WorkspaceRef,
    request: &CommitRequest,
) -> Result<ImageDocument, String> {
    let record = manager.get(workspace, &request.container)?;
    let store = manager.store().clone();
    let digest = harness_docker_images::Digest::parse(&record.image)
        .map_err(|err| format!("the container's image '{}' is not a digest: {err}", record.image))?;
    let base = store.get_image(&digest)?;
    let config_path = store.blob_path(&base.config);
    let config_text = fs::read_to_string(&config_path)
        .map_err(|err| format!("cannot read the container's configuration: {err}"))?;
    let mut config: serde_json::Value = serde_json::from_str(&config_text)
        .map_err(|err| format!("the container's configuration is not JSON: {err}"))?;

    // `changes`: the metadata instructions a commit may carry, applied exactly as a build applies them.
    for change in &request.changes {
        let steps = dockerfile::parse(change)?;
        for step in steps {
            match &step.instruction {
                Instruction::Env { pairs } => {
                    for (key, value) in pairs {
                        // Merged first: `merge_env` reads the configuration the `set` would borrow.
                        let merged = merge_env(&config, key, value);
                        set(&mut config, &["config", "Env"], merged);
                    }
                }
                Instruction::Cmd { argv } => set(&mut config, &["config", "Cmd"], strings(argv)),
                Instruction::Entrypoint { argv } => {
                    set(&mut config, &["config", "Entrypoint"], strings(argv))
                }
                Instruction::Workdir { path } => {
                    set(&mut config, &["config", "WorkingDir"], serde_json::Value::String(path.clone()))
                }
                Instruction::User { user } => {
                    set(&mut config, &["config", "User"], serde_json::Value::String(user.clone()))
                }
                Instruction::Expose { ports } => {
                    for port in ports {
                        let port = if port.contains('/') { port.clone() } else { format!("{port}/tcp") };
                        set(&mut config, &["config", "ExposedPorts", &port], serde_json::json!({}));
                    }
                }
                Instruction::Label { pairs } => {
                    for (key, value) in pairs {
                        set(&mut config, &["config", "Labels", key], serde_json::Value::String(value.clone()));
                    }
                }
                Instruction::Volume { paths } => {
                    for path in paths {
                        set(&mut config, &["config", "Volumes", path], serde_json::json!({}));
                    }
                }
                Instruction::Shell { argv } => {
                    set(&mut config, &["config", "Shell"], strings(argv));
                }
                Instruction::Onbuild { argument } => {
                    // `docker commit --change 'ONBUILD RUN …'` stores a trigger exactly as a build does,
                    // and the same check refuses what cannot be deferred.
                    let trigger =
                        trigger_to_store(argument).map_err(|err| format!("line {}: {err}", step.line))?;
                    let mut triggers = config["config"]["OnBuild"].as_array().cloned().unwrap_or_default();
                    triggers.push(serde_json::Value::String(trigger));
                    set(&mut config, &["config", "OnBuild"], serde_json::Value::Array(triggers));
                }
                other => {
                    return Err(format!(
                        "line {}: {} cannot be a commit change: a commit copies the filesystem the container \
                         already has, so only the configuration instructions (CMD, ENTRYPOINT, ENV, WORKDIR, USER, \
                         EXPOSE, LABEL, VOLUME, SHELL, ONBUILD) make sense in `changes`",
                        step.line,
                        other.name()
                    ))
                }
            }
        }
    }

    // The layer: whatever the container changed, exactly as a build commits it.
    let mut layers = base.layers.clone();
    let mut diff_ids = config["rootfs"]["diff_ids"]
        .as_array()
        .map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_string)).collect::<Vec<_>>())
        .unwrap_or_default();
    // A `docker commit` carries no `--chown`: the ownership is whatever the container made, which on this
    // host is the operator's one mapped uid.
    if let Some(layer) = commit_layer(&store, &record.bundle.join("upper"), &BTreeMap::new())? {
        diff_ids.push(layer.digest.to_string());
        layers.push(layer);
    }

    let now = chrono::Utc::now().to_rfc3339();
    set(&mut config, &["created"], serde_json::Value::String(now.clone()));
    if let Some(author) = &request.author {
        set(&mut config, &["author"], serde_json::Value::String(author.clone()));
    }
    if let Some(comment) = &request.comment {
        set(&mut config, &["comment"], serde_json::Value::String(comment.clone()));
    }
    set(&mut config, &["rootfs", "type"], serde_json::Value::String("layers".to_string()));
    set(&mut config, &["rootfs", "diff_ids"], strings(&diff_ids));
    let mut history = config["history"].as_array().cloned().unwrap_or_default();
    history.push(serde_json::json!({
        "created": now,
        "created_by": format!("docker commit {}", record.id),
        "comment": request.comment.clone().unwrap_or_default(),
    }));
    set(&mut config, &["history"], serde_json::Value::Array(history));

    let config_bytes = serde_json::to_vec(&config).map_err(|err| format!("cannot write the configuration: {err}"))?;
    let config_digest = store.put_blob_bytes(&config_bytes)?;
    let (id, manifest) = synthesise_manifest(&config_digest, config_bytes.len() as u64, &layers)?;
    store.put_blob_bytes(&manifest)?;
    let (config_body, platform) = parse_oci_config(&config_bytes)?;
    let document = ImageDocument::new(
        id,
        OCI_MANIFEST,
        platform.unwrap_or_else(Platform::host),
        config_digest,
        config_body,
        layers,
        "committed",
    );
    store.put_image(&document)?;
    for reference in &request.tags {
        store.add_ref(&document.id, reference.clone())?;
    }
    harness_log::info(
        "harness-docker-build",
        format!("committed {} as {}", record.name, document.id),
    );
    store.get_image(&document.id)
}

/// `ENV` as a commit change: the value replaces the variable it names, or is appended.
pub(crate) fn merge_env(config: &serde_json::Value, key: &str, value: &str) -> serde_json::Value {
    let mut env: Vec<String> = config["config"]["Env"]
        .as_array()
        .map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let pair = format!("{key}={value}");
    match env.iter_mut().find(|existing| existing.starts_with(&format!("{key}="))) {
        Some(existing) => *existing = pair,
        None => env.push(pair),
    }
    strings(&env)
}

/// The `ENV` a base image declares, as `NAME=value`.
pub(crate) fn environment_of(config: &serde_json::Value) -> Vec<String> {
    config["config"]["Env"]
        .as_array()
        .map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

pub(crate) fn strings(values: &[String]) -> serde_json::Value {
    serde_json::Value::Array(values.iter().map(|value| serde_json::Value::String(value.clone())).collect())
}

/// Set a nested field, creating the objects on the way.
pub(crate) fn set(config: &mut serde_json::Value, path: &[&str], value: serde_json::Value) {
    let mut current = config;
    for key in &path[..path.len() - 1] {
        if !current.is_object() {
            *current = serde_json::json!({});
        }
        let object = current.as_object_mut().expect("an object");
        current = object.entry((*key).to_string()).or_insert_with(|| serde_json::json!({}));
    }
    if !current.is_object() {
        *current = serde_json::json!({});
    }
    if let Some(object) = current.as_object_mut() {
        object.insert(path[path.len() - 1].to_string(), value);
    }
}

/// A duration in Go's spelling, which is what a Dockerfile writes and Docker parses: one or more
/// `<number><unit>` groups, where the unit is `ns`, `us`/`µs`, `ms`, `s`, `m` or `h` (`1m30s`, `500ms`).
///
/// A bare number is refused — Go's `time.ParseDuration` refuses it too, and a Dockerfile that writes
/// `--interval=30` meant something the file did not say — and so is a duration with no unit at all.
pub(crate) fn parse_go_duration(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("a duration is needed, as `30s` or `1m30s`".to_string());
    }
    let mut nanos: u64 = 0;
    let mut rest = text;
    let mut groups = 0;
    while !rest.is_empty() {
        let digits = rest.find(|character: char| !character.is_ascii_digit() && character != '.').unwrap_or(rest.len());
        if digits == 0 {
            return Err(format!("'{text}' is not a duration: it does not start with a number"));
        }
        let (number, after) = rest.split_at(digits);
        let amount: f64 = number
            .parse()
            .map_err(|_| format!("'{number}' in '{text}' is not a number"))?;
        // The longest unit that matches, so `ms` is not read as `m`.
        let (unit, after) = ["ns", "us", "µs", "ms", "s", "m", "h"]
            .into_iter()
            .find_map(|unit| after.strip_prefix(unit).map(|after| (unit, after)))
            .ok_or_else(|| format!("'{text}' has a number with no unit ('{}')", after.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')))?;
        let scale: f64 = match unit {
            "ns" => 1.0,
            "us" | "µs" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" => 1_000_000_000.0,
            "m" => 60_000_000_000.0,
            _ => 3_600_000_000_000.0,
        };
        nanos = nanos.saturating_add((amount * scale) as u64);
        groups += 1;
        rest = after;
    }
    if groups == 0 {
        return Err(format!("'{text}' is not a duration"));
    }
    Ok(nanos)
}
