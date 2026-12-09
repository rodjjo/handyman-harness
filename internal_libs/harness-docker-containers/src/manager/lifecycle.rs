//! The lifecycle transitions — create, start, wait, stop and remove — and the two sweeps, so a
//! container's life has one clear state-transition path.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// Create a container: unpack the image if it is not unpacked, lay out its bundle, create the
    /// volumes it names, generate and write the OCI document, and ask the runtime to make whatever must
    /// exist before it runs.
    ///
    /// Everything this can fail on happens **before** the record exists, and a failure removes what it
    /// made: a create that fails leaves nothing behind, which is what makes "a container in a listing is
    /// a container that exists" true.
    pub fn create(
        &self,
        workspace: &WorkspaceRef,
        image: &ImageDocument,
        request: &CreateRequest,
    ) -> Result<ContainerRecord, String> {
        let name = normalize_name(&request.name)?;
        if let Some(existing) = self.find_by_name(&workspace.id, &name)? {
            return Err(format!(
                "a container named '{name}' already exists in this workspace ({})",
                existing.id
            ));
        }
        let id = new_id();
        let bundle = self.bundle_path(&workspace.id, &id);

        // The image tree is shared and unpacked once (an image already unpacked is reused, and the
        // marker inside the tree is what says so).
        let tree = self.image_tree_path(image);
        if let Err(err) = unpack_image(&self.store, image, &tree) {
            return Err(format!("cannot prepare the image for '{}': {err}", image.display_name()));
        }

        // The address is leased **before** the container exists: it goes into the OCI plan the helper
        // reads, and a create that fails gives it straight back.
        let reservation = match &self.network {
            Some(network) => match network.reserve(&workspace.id, &name) {
                Ok(reservation) => Some(reservation),
                Err(err) => return Err(format!("cannot put '{name}' on the workspace's network: {err}")),
            },
            None => None,
        };
        let plan = Plan {
            name: name.clone(),
            bundle: bundle.clone(),
            // A build container keeps the base image's files as the shared tree has them (the manager's
            // caller marks itself with `harness.build`): applying the image's owners is a `chown`, a
            // `chown` is a copy-up, and the copy would be committed as part of the build's own diff.
            owners: (!request.labels.contains_key("harness.build"))
                .then(|| crate::rootfs::owners_path(&tree)),
            image_tree: tree,
            rootfs: bundle.join("rootfs"),
            upper: bundle.join("upper"),
            work: bundle.join("work"),
            // The network namespace is built by the network half (§5) and handed over as a path; a
            // container created before that lands has no network of its own.
            netns: None,
            // The tap is created by the helper inside the container's own namespace (an unprivileged
            // process can never join one the host owns), which is why the plan carries the address
            // rather than a namespace path.
            network: reservation.as_ref().map(|reservation| crate::spec::NetworkPlan {
                cidr: reservation.cidr.clone(),
                gateway: reservation.gateway.clone(),
                mac: reservation.mac.clone(),
                interface: "tap0".to_string(),
                report_fd: crate::spec::REPORT_FD,
            }),
            log: bundle.join("log"),
            workspace: workspace.id.clone(),
            session: request.session.clone(),
            wants_stdio: request.tty || request.stdin_open,
            stdio_report_fd: crate::spec::STDIO_REPORT_FD,
            uid_range: self.uid_range,
        };
        let spec = build(image, request, &plan, &workspace.root);

        // The bundle first, so a failure has somewhere to clean up and the log sink exists before a
        // process can write to it.
        // The resolver the container gets: its own gateway when it is a peer on the workspace's network
        // (the relay answers a peer's name and proxies everything else to the host's resolver), and the
        // deployment's own file when it has no network at all.
        let gateway = reservation.as_ref().map(|reservation| reservation.gateway.clone());
        if let Err(err) = lay_out_bundle(&plan, &name, gateway.as_deref()) {
            let _ = std::fs::remove_dir_all(&bundle);
            return Err(err);
        }
        let outcome = (|| -> Result<ContainerRecord, String> {
            write_spec(&spec)?;
            for volume in &request.volumes {
                create_volume(&workspace.root, volume, &plan.image_tree)?;
            }
            // A path bind's source is made if it is not there (Docker does the same for a `-v` host path),
            // so `-v ./project:/project` works on a directory the operator has not created yet.
            for bind in &request.binds {
                create_bind_source(bind)?;
            }
            self.runtime.create(&spec)?;
            let mut record = ContainerRecord::created(
                id.clone(),
                name.clone(),
                workspace.id.clone(),
                image.id.to_string(),
                request.session.clone(),
                spec.oci["process"]["args"]
                    .as_array()
                    .map(|args| args.iter().filter_map(|arg| arg.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
                request.tty,
                request.volumes.iter().map(|volume| volume.name.clone()).collect(),
                bundle.clone(),
            );
            // Docker's `--rm`: recorded now, honoured by whichever wait records the exit.
            record.auto_remove = request.auto_remove;
            // `-i`/`-it`: kept in the record, because an `attach` that wants to write is a different
            // call from the create and has to know the container was meant to read stdin.
            record.stdin_open = request.stdin_open;
            // `STOPSIGNAL`: the image's own choice of signal for a plain stop, remembered so the stop
            // (a later call, perhaps in a later harness process) sends what the image asked for.
            record.stop_signal = image.config_body.stop_signal.clone();
            // `HEALTHCHECK`: the image's own check, unless the client asked for another (`--health-cmd`,
            // `--no-healthcheck`, `--health-interval`…). A check the client set to `NONE` is kept as
            // `NONE` — it is how a container **disables** the image's — and the runner treats it as none.
            record.healthcheck = request.healthcheck.clone().or_else(|| image.config_body.healthcheck.clone());
            record.ports = request.ports.clone();
            record.exposed_ports = request.exposed_ports.clone();
            // The workspace's gateway ports are reserved **here**, so a duplicate is refused while the
            // caller is still looking at the create (naming the container that holds it) rather than
            // when the process starts.
            if !request.ports.is_empty() {
                let Some(network) = &self.network else {
                    return Err(
                        "this container has no network, so its ports cannot be published on the workspace's \
                         gateway; create it on a workspace network, or drop the port mapping"
                            .to_string(),
                    );
                };
                let reservation = reservation.as_ref().expect("a network reservation");
                network.publish(reservation, &request.ports)?;
            }
            record.network = reservation.clone();
            record.write()?;
            harness_log::info(
                "harness-docker-containers",
                format!("created container '{}' ({}) in workspace {}", name, record.id, workspace.id),
            );
            Ok(record)
        })();
        if let Err(err) = outcome {
            // Nothing half-made survives: the runtime's kernel state, the bundle, and the lease this
            // create took — a container that does not exist must not hold an address.
            let _ = self.runtime.destroy(&spec);
            let _ = remove_tree(&bundle);
            if let (Some(network), Some(reservation)) = (&self.network, &reservation) {
                network.release(reservation);
            }
            return Err(err);
        }
        if let Ok(record) = &outcome {
            self.announce("create", record, None);
        }
        outcome
    }

    /// Start a created (or previously exited) container, recording the pid it became.
    pub fn start(&self, workspace: &WorkspaceRef, id_or_name: &str) -> Result<ContainerRecord, String> {
        let mut record = self.get(workspace, id_or_name)?;
        let mut spec = load_spec(&record.bundle)?;
        // **A restart leases a fresh address.** A stop gives the address back to the workspace's pool
        // (§5), so the reservation in a stopped container's record is no longer one the network knows and
        // `attach` refuses it — measured live: `docker stop` then `docker start` answered *"no reservation
        // 'cmd-ctr-cp-box-…' is outstanding"* and the container stayed down. The address, its prefix and
        // the MAC are **in the plan the helper reads**, so the plan is rewritten with the new lease before
        // the helper is spawned; a container whose first start follows its create keeps the lease the
        // create took.
        if spec.plan.network.is_some() {
            let outstanding = record
                .network
                .as_ref()
                .map(|reservation| self.network.as_ref().map(|network| network.is_outstanding(reservation)).unwrap_or(false))
                .unwrap_or(false);
            if !outstanding {
                let network = self.network.as_ref().ok_or_else(|| {
                    format!(
                        "container '{}' was created on a workspace network, and this deployment has none now",
                        record.name
                    )
                })?;
                let reservation = network.reserve(&workspace.id, &record.name)?;
                spec.plan.network = Some(crate::spec::NetworkPlan {
                    cidr: reservation.cidr.clone(),
                    gateway: reservation.gateway.clone(),
                    mac: reservation.mac.clone(),
                    interface: "tap0".to_string(),
                    report_fd: crate::spec::REPORT_FD,
                });
                write_spec(&spec)?;
                record.network = Some(reservation);
            }
        }
        // The published ports go back on the gateway **before** the process starts, so a port another
        // container took while this one was stopped is a refusal with nothing running to clean up.
        if !record.ports.is_empty() {
            if let (Some(network), Some(reservation)) = (&self.network, &record.network) {
                if let Err(err) = network.publish(reservation, &record.ports) {
                    // A start that cannot publish leaves nothing half-leased behind.
                    self.release_network(&record);
                    return Err(err);
                }
            }
        }
        let Spawned { pid, init_pid, tap, stdio } = match self.runtime.spawn(&spec) {
            Ok(spawned) => spawned,
            Err(err) => {
                self.release_network(&record);
                return Err(err);
            }
        };
        // A container that asked for `-i`/`-t` reported the far end of its stdin (a pipe) or its
        // **terminal master**. A terminal's output goes nowhere else — the container writes it to the
        // pty's slave — so the manager reads the master once and appends it to the same bounded log the
        // helper's own stdio feeds, which is what keeps `docker logs` working for a tty container. The
        // master is then kept for attached input.
        if let Some(stdio) = stdio {
            let tty = spec.oci["process"]["terminal"].as_bool().unwrap_or(false);
            if tty {
                match stdio.try_clone() {
                    Ok(reader) => {
                        if let Err(err) = self.runtime.capture_stdio(pid, reader) {
                            harness_log::warn(
                                "harness-docker-containers",
                                format!("cannot capture '{}' terminal output: {err}", record.name),
                            );
                        }
                    }
                    Err(err) => harness_log::warn(
                        "harness-docker-containers",
                        format!("cannot read '{}' terminal output: {err}", record.name),
                    ),
                }
            }
            self.register_stdio(&record.id, stdio, tty);
        }
        // The tap is the container's place on the wire, and it is attached **before** the start is
        // reported: a container the caller believes is running while its network is not attached would
        // be worse than a refusal. A tap that cannot be attached stops the container rather than leaving
        // it running and unreachable.
        if let (Some(network), Some(reservation), Some(tap)) = (&self.network, &record.network, tap) {
            if let Err(err) = network.attach(reservation, tap) {
                let _ = self.runtime.signal(&spec, init_pid, libc::SIGKILL);
                let _ = self.runtime.wait(&spec, pid, Some(Duration::from_secs(5)));
                self.forget_stdio(&record.id);
                return Err(format!("cannot put '{}' on the workspace's network: {err}", record.name));
            }
        }
        if let Err(err) = record.mark_running_with_init(pid, init_pid) {
            self.forget_stdio(&record.id);
            return Err(err);
        }
        record.write()?;
        self.announce("start", &record, None);
        // The healthcheck runner starts **after** the container is on the record as running: its first
        // act is to re-read that record, and it would stop immediately if the start had not landed yet.
        self.start_health_runner(&record, &spec);
        Ok(record)
    }

    /// Wait for a running container, recording how it ended. `timeout` of `None` waits indefinitely.
    pub fn wait_for(&self, workspace: &WorkspaceRef, id_or_name: &str, timeout: Option<Duration>) -> Result<ContainerRecord, String> {
        let mut record = self.get(workspace, id_or_name)?;
        if !record.status.is_running() {
            return Ok(record);
        }
        let spec = load_spec(&record.bundle)?;
        let pid = record.pid.ok_or_else(|| format!("the container {} has no pid recorded", record.name))?;
        match self.runtime.wait(&spec, pid, timeout)? {
            Some(exit) => {
                record.mark_exited(exit.clone())?;
                record.write()?;
                self.forget_stdio(&record.id);
                self.announce("die", &record, Some(exit.code));
                // Docker's `--rm`: a container that asked to be removed when it ends is removed **now**,
                // with the exit status it just recorded as the answer (the caller still reads it — the
                // record it holds is a snapshot, and the bundle is what has gone).
                if record.auto_remove {
                    if let Err(err) = self.remove(workspace, &record.id, false) {
                        // A removal that fails is worth a line, not a failed wait: the container ended,
                        // which is what the caller asked about.
                        harness_log::warn(
                            "harness-docker-containers",
                            format!("could not remove '{}' after it exited: {err}", record.name),
                        );
                    }
                    // The volumes and the image stay: `--rm` removes the container, never the data the
                    // operator may have put in a volume.
                }
                let _ = exit;
            }
            None => {}
        }
        Ok(record)
    }

    /// Stop a container: SIGTERM, then SIGKILL after `grace`, then record the exit.
    ///
    /// Stopping what is not running is not an error — `docker stop` on an exited container is a no-op
    /// that answers success, and a harness shutdown must not fail over one.
    pub fn stop(&self, workspace: &WorkspaceRef, id_or_name: &str, grace: Duration) -> Result<ContainerRecord, String> {
        let record = self.get(workspace, id_or_name)?;
        self.stop_record(record, grace)
    }

    /// Stop one container the caller already holds the record for.
    ///
    /// The shutdown sweep walks the runtime directory and holds records, not workspace refs: the name it
    /// walked to is a workspace **key** ([`crate::workspace_key`]), so asking the manager to resolve it as
    /// an id would search a directory that never existed and the container would be destroyed without
    /// ever being asked to stop. The stopping itself lives here so both callers signal the same way.
    fn stop_record(&self, mut record: ContainerRecord, grace: Duration) -> Result<ContainerRecord, String> {
        if !record.status.is_running() {
            // A container that is not running takes its gateway ports off anyway: a stop is a stop, and a
            // **created** container holds the number only until somebody says it should not (a later start
            // publishes it again). Without this, `docker create -p 8080:80` would hold 8080 for ever.
            self.release_ports(&record);
            return Ok(record);
        }
        let spec = load_spec(&record.bundle)?;
        let pid = record.pid.ok_or_else(|| format!("the container {} has no pid recorded", record.name))?;
        let signal_pid = record.init_pid.unwrap_or(pid);
        // The polite request: `SIGTERM`, or whatever `STOPSIGNAL` named (Docker sends the image's signal
        // first and always falls back to `SIGKILL`, which is exactly what happens below).
        let polite = match record.stop_signal.as_deref().map(stop_signal_number) {
            Some(Some(number)) => number,
            Some(None) => {
                harness_log::warn(
                    "harness-docker-containers",
                    format!(
                        "container '{}' asks for stop signal '{}', which is not a signal this harness knows; sending SIGTERM",
                        record.name,
                        record.stop_signal.as_deref().unwrap_or_default()
                    ),
                );
                libc::SIGTERM
            }
            None => libc::SIGTERM,
        };
        self.runtime.signal(&spec, signal_pid, polite)?;
        if let Some(exit) = self.runtime.wait(&spec, pid, Some(grace))? {
            record.mark_exited(exit)?;
            record.write()?;
            self.forget_stdio(&record.id);
            self.release_ports(&record);
            self.release_network(&record);
            self.announce("stop", &record, None);
            return Ok(record);
        }
        // It did not go: SIGKILL, and the whole namespace goes with it.
        self.runtime.signal(&spec, signal_pid, libc::SIGKILL)?;
        let exit = self
            .runtime
            .wait(&spec, pid, Some(Duration::from_secs(5)))?
            .unwrap_or_else(|| Exit::signalled(libc::SIGKILL));
        record.mark_exited(exit)?;
        record.write()?;
        self.forget_stdio(&record.id);
        self.release_ports(&record);
        self.release_network(&record);
        self.announce("kill", &record, None);
        harness_log::warn(
            "harness-docker-containers",
            format!("container '{}' did not stop within the grace period and was killed", record.name),
        );
        Ok(record)
    }

    /// Remove a container: stop it if it is running, tear down the kernel state, delete the bundle, and
    /// the volumes **only** when the caller asked (requirement 9: nothing is deleted implicitly).
    pub fn remove(&self, workspace: &WorkspaceRef, id_or_name: &str, remove_volumes: bool) -> Result<(), String> {
        let mut record = self.get(workspace, id_or_name)?;
        if record.status.is_running() {
            record = self.stop(workspace, id_or_name, DEFAULT_GRACE)?;
        }
        if let Ok(spec) = load_spec(&record.bundle) {
            // A running range-mapped container may have written 0700 directories owned by subuids. Once
            // it is stopped, the original namespace is gone, so a short-lived parent-mapped helper grants
            // the host's deleter directory access before it recursively removes the bundle.
            if spec.plan.uid_range > 0 && record.status != crate::state::Status::Created {
                self.runtime.prepare_upper_for_removal(&spec, None)?;
            }
            if let Err(err) = self.runtime.destroy(&spec) {
                // A runtime that cannot tear down is worth a line but not a refusal: the bundle is ours,
                // and a killed harness clears the namespaces with the process tree anyway.
                harness_log::warn("harness-docker-containers", format!("tearing down '{}': {err}", record.name));
            }
            // The container's handle goes with it: a runtime that keeps one (a pidfd) must not hold it for
            // a container that no longer exists.
            if let Some(pid) = record.pid {
                self.runtime.forget(pid);
            }
        }
        // The volumes are the workspace's, so the workspace is what says where they are (requirement 9):
        // the caller passes the workspace it resolved, not a path guessed from a bundle.
        let volumes = crate::spec::volume_root(&workspace.root);
        self.release_network(&record);
        self.forget_stdio(&record.id);
        record.mark_removed();
        remove_tree(&record.bundle)?;
        if remove_volumes {
            for name in &record.volumes {
                remove_volume(&volumes, name)?;
            }
        }
        self.announce("destroy", &record, None);
        harness_log::info(
            "harness-docker-containers",
            format!("removed container '{}' ({})", record.name, record.id),
        );
        Ok(())
    }

    /// Delete every container of the previous run. Called **before the first request is served**.
    ///
    /// This is the half of requirement 4 a clean shutdown cannot cover: a harness that was `kill -9`ed
    /// leaves containers, overlays and logs behind, and none of them is a container any more. A ranged
    /// upper can hold mode-0700 directories owned by subuids, so before deleting the tree a fresh
    /// parent-mapped helper grants the host deleter access after the old user namespace has died.
    pub fn sweep_at_start_up(&self) -> Result<Sweep, String> {
        let sweep = self.count()?;
        if self.root.exists() {
            for workspace in self.workspaces()? {
                for record in self.list_in(&self.root.join(&workspace))? {
                    if let Ok(spec) = load_spec(&record.bundle) {
                        if spec.plan.uid_range > 0 {
                            self.runtime.prepare_upper_for_removal(&spec, None)?;
                        }
                    }
                }
            }
            remove_tree(&self.root)?;
        }
        if sweep.containers > 0 {
            harness_log::warn(
                "harness-docker-containers",
                format!(
                    "{} container(s) from a previous run were cleaned up (images and volumes are untouched)",
                    sweep.containers
                ),
            );
        }
        Ok(sweep)
    }

    /// Stop everything that is running and delete the tree. Called at shutdown, so the next start has
    /// nothing to find — and so an operator's stop does not leave a container running for the seconds
    /// between the signal and the process tree's end.
    pub fn sweep_at_shutdown(&self) -> Result<Sweep, String> {
        let mut sweep = Sweep::default();
        for workspace in self.workspaces()? {
            for record in self.list_in(&self.root.join(&workspace))? {
                sweep.containers += 1;
                // The bundle is captured before stopping, so a container that could not be stopped is
                // still torn down: the tree is deleted wholesale a few lines below either way.
                let bundle = record.bundle.clone();
                if record.status.is_running() {
                    if let Err(err) = self.stop_record(record, DEFAULT_GRACE) {
                        harness_log::warn(
                            "harness-docker-containers",
                            format!("stopping a container during shutdown: {err}"),
                        );
                    }
                }
                if let Ok(spec) = load_spec(&bundle) {
                    if spec.plan.uid_range > 0 {
                        if let Err(err) = self.runtime.prepare_upper_for_removal(&spec, None) {
                            harness_log::warn("harness-docker-containers", format!("preparing a ranged upper during shutdown: {err}"));
                        }
                    }
                    let _ = self.runtime.destroy(&spec);
                }
            }
            sweep.workspaces += 1;
        }
        if self.root.exists() {
            remove_tree(&self.root)?;
        }
        Ok(sweep)
    }
}

/// The signal a `STOPSIGNAL` names, as a number: `SIGTERM`, `term` and `15` are all the same signal.
///
/// `None` means the spelling is not one this harness knows, and the caller warns and sends `SIGTERM`
/// instead of failing the stop: a container that asks for a signal we cannot name must still be
/// stoppable, and the second half of a stop is always `SIGKILL` whatever this says.
pub(crate) fn stop_signal_number(text: &str) -> Option<i32> {
    let trimmed = text.trim();
    if let Ok(number) = trimmed.parse::<i32>() {
        // Signal numbers run 1..=64 on Linux (the real-time block ends at 64); anything else is a
        // typo rather than a signal.
        return (1..=64).contains(&number).then_some(number);
    }
    let name = trimmed.to_ascii_uppercase();
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    Some(match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" | "IOT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "STKFLT" => libc::SIGSTKFLT,
        "CHLD" | "CLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "WINCH" => libc::SIGWINCH,
        "IO" | "POLL" => libc::SIGIO,
        "PWR" => libc::SIGPWR,
        "SYS" => libc::SIGSYS,
        _ => return None,
    })
}
