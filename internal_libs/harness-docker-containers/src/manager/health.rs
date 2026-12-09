//! The container's **health runner**: one thread per started container that runs its check every
//! `--interval` and records what it said, so `docker ps` and `inspect` can read it.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// How much of a check's output the record keeps, which is Docker's own cap (4 KiB).
    const HEALTH_OUTPUT_LIMIT: usize = 4096;

    /// Start a container's healthcheck runner: one thread that runs the check every `--interval` until the
    /// container is no longer the one it started for.
    ///
    /// The thread is the manager's, not the container's: it re-reads the record each time round, so a stop,
    /// a remove or a **restart** ends it (a restart is a different `started_at`, and the new start spawns
    /// its own runner). Every result is written to the record, which is where `docker ps`, `inspect` and a
    /// later harness process read it from.
    pub(crate) fn start_health_runner(&self, record: &ContainerRecord, spec: &ContainerSpec) {
        let Some(check) = record.healthcheck.clone().filter(|check| !check.is_none()) else { return };
        let Some(command) = check.command(&shell_of(spec)) else { return };
        // There must be a process to check: the runner re-reads the pid each time round, because a restart
        // gives the container a new one.
        if record.init_pid.or(record.pid).is_none() {
            return;
        }
        let runtime = Arc::clone(&self.runtime);
        let events = self.events.clone();
        let bundle = record.bundle.clone();
        let id = record.id.clone();
        let name = record.name.clone();
        let workspace = record.workspace.clone();
        let generation = record.started_at.clone();
        let env = environment_of_oci(spec);
        let interval = Duration::from_nanos(check.interval_ns.max(1_000_000));
        let timeout = Duration::from_nanos(check.timeout_ns.max(1_000_000));
        let start_period = Duration::from_nanos(check.start_period_ns);
        let retries = check.retries.max(1);
        let spec = spec.clone();
        let started = std::time::Instant::now();
        let thread = std::thread::Builder::new()
            .name(format!("health-{}", &record.id[..record.id.len().min(12)]))
            .spawn(move || loop {
                std::thread::sleep(interval);
                // **Whose runner is this?** A record that is no longer running — or is running as a
                // different generation (a restart) — ends this thread rather than checking a container
                // somebody else is now responsible for.
                let Ok(mut current) = ContainerRecord::read(&bundle) else { return };
                if !current.status.is_running() || current.started_at != generation {
                    return;
                }
                let Some(pid) = current.init_pid.or(current.pid) else { return };
                let began = chrono::Utc::now().to_rfc3339();
                let answer = runtime.exec_bounded(&spec, pid, &command, &env, Some(timeout));
                let ended = chrono::Utc::now().to_rfc3339();
                let (code, output) = match answer {
                    Ok(answer) => (answer.exit.code, format!("{}{}", answer.stdout, answer.stderr)),
                    // A check that could not be run at all is a failure, which is what Docker reports with
                    // exit `-1` and the runtime's own sentence as the output.
                    Err(err) => (-1, err),
                };
                // The check took time, and a **stop** (or a restart) can land inside it. Re-read the
                // record before touching it: the copy this thread holds was read *before* the check, so
                // writing it back would undo the stop — the record would say `running` again, claiming a
                // container that is gone and the ports and network the stop has already released. With
                // the read here the window is one read-to-write instead of one check-to-write.
                let Ok(fresh) = ContainerRecord::read(&bundle) else { return };
                if !fresh.status.is_running() || fresh.started_at != generation {
                    // Somebody else owns this container now: this runner's last tick is not recorded.
                    return;
                }
                current = fresh;
                let in_start_period = started.elapsed() < start_period;
                let health = current.health.get_or_insert_with(Health::starting);
                health.log.push(HealthCheck {
                    start: began,
                    end: ended,
                    exit_code: code,
                    output: output.chars().take(Self::HEALTH_OUTPUT_LIMIT).collect(),
                });
                if health.log.len() > HEALTH_LOG_LIMIT {
                    let excess = health.log.len() - HEALTH_LOG_LIMIT;
                    health.log.drain(..excess);
                }
                let previous = health.status;
                if code == 0 {
                    health.status = HealthStatus::Healthy;
                    health.failing_streak = 0;
                } else {
                    health.failing_streak += 1;
                    // Inside `--start-period` a failure is counted but the container is not called
                    // unhealthy yet: that is what the grace time is for.
                    health.status = if in_start_period {
                        HealthStatus::Starting
                    } else if health.failing_streak >= retries {
                        HealthStatus::Unhealthy
                    } else {
                        health.status
                    };
                }
                let status = health.status;
                if let Err(err) = current.write() {
                    harness_log::warn("harness-docker-containers", format!("cannot record the health of '{name}': {err}"));
                }
                if status != previous {
                    // Docker's own event for it: `health_status: healthy`, which is also what the events
                    // filters (item 8 of §11.1) match on.
                    let _ = events.send(ContainerEvent {
                        action: format!("health_status: {}", status.as_docker_status()),
                        id: id.clone(),
                        name: name.clone(),
                        workspace: workspace.clone(),
                        exit: None,
                        time: chrono::Utc::now().to_rfc3339(),
                    });
                }
            });
        if let Err(err) = thread {
            harness_log::warn(
                "harness-docker-containers",
                format!("cannot start the healthcheck runner for '{}': {err}", record.name),
            );
        }
    }
}

/// The shell a `CMD-SHELL` healthcheck runs through: the image's own `SHELL`, or Docker's default.
pub(crate) fn shell_of(spec: &ContainerSpec) -> Vec<String> {
    spec.oci["config"]["Shell"]
        .as_array()
        .map(|shell| shell.iter().filter_map(|word| word.as_str().map(str::to_string)).collect())
        .filter(|shell: &Vec<String>| !shell.is_empty())
        .unwrap_or_else(|| vec!["/bin/sh".to_string(), "-c".to_string()])
}

/// The environment a check runs with: the container's own, exactly as its process has it.
pub(crate) fn environment_of_oci(spec: &ContainerSpec) -> Vec<String> {
    spec.oci["config"]["Env"]
        .as_array()
        .map(|env| env.iter().filter_map(|pair| pair.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}
