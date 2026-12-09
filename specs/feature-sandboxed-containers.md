# Sandboxed containers — a per-workspace container system with the harness's own image store

**Status: implemented, gated and verified.** Every requirement of §0 is served, every phase of §11
(P0–P6) has landed, and §11.1's list is closed — the operator's own `dockerfiles/guestfs.Dockerfile`
builds and runs through the harness with no workaround (§7.2, §11.1). Three things are *not* gaps and are
recorded so they cannot be mistaken for them: the one build flag the engine still refuses (`--target`),
the four items listed under **deliberately not planned** below §11.1, and the Docker verbs the API surface
does not answer at all (`pause`/`unpause`, `rename`, `update`, container `export`, `system df`, `login`)
— all three are in §11.1/§11.2. Written from the
operator's request (§0), grounded in the mechanisms the harness already has (§2), and ordered so that the
parts that must be ours came first.

Related: `specs/qemu-vms-specs.md` (the machines, whose shape this deliberately mirrors),
`specs/qemu-vms-specs.md` §4 (`harness-vm-network`, the network containers would join),
`specs/feature-sandboxed-containers.md` §6 (the two API surfaces),
`docs/architecture.md` (`harness-sandbox`, `harness-vm-network`, `harness-database`).

---

## 0. What was asked for

> "Lets talk about containers, docker containers. I want our harness to support containers
> management, however I do not want a global container service where the docker connects to, I want
> a container system that stores the image inside our harness database, the containers run inside the
> runtime folder that we clean up whenever our harness service is restarted, containers are all user
> mode (rootless), the network is the same network where our vms at the sandbox are. the harness
> expose an API endpoint were we can connect docker client with full access, to pull and push image,
> build image and so on. from the sandbox perspective the the docker client can connect in a socket
> were it only can create and run containers of existing images, can not pull or push images, and the
> containers can only create volume inside that workspace, containers from one workspace is not
> visible to the one of other workspace, it's like each workspace having a services that run their
> containers (like we have with virtual machines). the images are available for all workspace where
> we allow to use containers feature, once we allow the workspace to have containers enabled, we need
> to allow/deny each image the workspace can see and use."

Unpacked, in the order it constrains the design:

| # | Requirement | What it forbids |
|---|---|---|
| 1 | The harness manages containers; a **real `docker` client** can drive it | — |
| 2 | **No global container service.** | A single host-wide `dockerd` everything talks to |
| 3 | **Images live in the harness database** | An opaque engine-owned graph as the source of truth |
| 4 | Containers run in the **runtime folder, wiped at shutdown *and* at start-up** | Containers surviving a harness restart, or a restart verb that pretends they can |
| 5 | **All rootless** (user mode) | Root daemons, privileged containers |
| 6 | The **same network as the sandbox's VMs** | `--network=host`, a private bridge with NAT-only reach |
| 7 | An **admin API** a docker client connects to with **full access** (pull, push, build, …), on **its own TCP port**, distinct from the front-end API's | Sharing the front-end port, or a read-only/partial admin surface |
| 8 | A **workspace unix socket** that may only **create and run containers of existing images**, found through an environment variable the harness sets (`DOCKER_HOST`) and reachable from our tool calls | Pull, push, build, import from that socket; a workspace reaching another's |
| 9 | Containers may only create **volumes inside their workspace** | Any mount outside the workspace, named or bind |
| 10 | **Workspace invisibility**: one workspace's containers are not another's | A shared container namespace, shared volumes |
| 11 | The feature is **per workspace**, like `vm: true` | Containers in a workspace that has not opted in |
| 12 | **Per-image allow/deny**: the images a workspace may see and use | Every stored image being visible to every container-enabled workspace |
| 13 | Runs on **Ubuntu 22.04 and 24.04** alike — the hosts the harness is deployed on | A design that needs a 24.04-only kernel or AppArmor feature, or a third-party repository |
| 14 | **Special workspaces may manage the images**: **one or more** workspaces an operator marks as *image administrators* may pull, build and remove images in the **shared** store — the ones every workspace then chooses from | Running images and changing what every workspace can run being the same power; the designation being exclusive (one administrator only) or being the only kind of container workspace |

Requirement 10 with requirement 6 is the interesting pair: the containers must be *peers* on one
shared virtual network **and** invisible across workspaces. The harness already answers exactly that
for machines — `harness-vm-network` leases addresses to peers, gives each workspace its own view
(`isolation: per-workspace`), resolves `vm-<name>` in DNS and refuses everything outside — so this
document treats "a container is a local peer of its workspace, exactly as a command and a machine
are" as the load-bearing decision (§5).

---

## 1. Goals and non-goals

**Goals**

1. `docker pull`, `docker push`, `docker build`, `docker images`, `docker run`, `docker ps`,
   `docker logs`, `docker exec`, `docker rm`, `docker volume` work from the **admin** surface
   against a harness-owned store, with no host-wide daemon.
2. The **agent** of a container-enabled workspace can *run* allowed images from inside its sandbox,
   with no ability to reach the registry, the host, or another workspace.
3. Images are a **harness resource**: one store, one digest namespace, per-workspace visibility.
4. Container filesystems are **ephemeral**; volumes are **the workspace's** and counted in its usage.
5. A container is a **first-class peer** on `harness-vm-network`: addressable by the machines, able
   to reach them and the internet through the relay, invisible outside its workspace.

**Non-goals (this document, deliberately)**

- Swarm, Kubernetes, compose stacks, container orchestration. One container at a time is enough.
- Multi-architecture images (the store records a platform; the engine runs the host's, like the
  machines' `arch` does not apply here). Emulated foreign-arch containers are a later question.
- A Docker-API *complete* surface. The target is "the `docker` CLI's everyday verbs", enumerated in
  §6.5, with unknown endpoints refused by name rather than silently succeeding.
- Container-to-container DNS beyond what the relay already does for peers.

---

## 2. What the harness already has that this rests on

| Mechanism | Where | How the container system uses it |
|---|---|---|
| A per-workspace feature switch (`vm: bool`, `gpu: bool`, `desktop: bool`) | `harness-database` (`Workspace`), `PATCH /api/workspaces/{id}`, the workspace settings dialog | `containers: bool` is the twelfth switch; the same shape, the same dialog |
| A per-workspace catalog with instances | `harness-qemu` (recipes → machines; media library at `<db>/vm-images`) | images → containers; the store at `<db>/container-images` |
| The machines' network: `NetworkHub`, `reserve_local_peer`/`attach_local_peer`/`detach_local_peer`, `Conduit::tap`, the relay's DHCP/DNS/NAT, `isolation: per-workspace` | `harness-vm-network/src/engine.rs` | **one container = one local peer**, exactly as a command joins (§5) |
| A command's network namespace is created by the wrapper and its tap descriptor handed back over `SCM_RIGHTS` | `harness-sandbox-exec`, `§4.11` of the machines spec | the same hand-off, with the container's netns instead of a command's |
| Content-addressed storage inside the database directory | attachments (`Database::write_mcp_attachment`), the media library | image blobs: `<db>/container-images/blobs/sha256/<hex>` |
| Persistence is **documents and files, never a database engine** | `harness-database` (`workspace_<uuid>.yaml`, one YAML per session), `harness-qemu::images::MediaLibrary` (`<db>/vm-images/<id>/` + one spec document per item) | the image catalogue is the same shape (§4.1), and §4.2 answers the operator's "could this be `redb` instead?" |
| Sockets bound into the sandbox's fresh `/run` | `harness-sandbox`'s resolver sockets (`RESOLVER_SOCKETS`, bound by the wrapper) | the workspace container socket, for the agent's `docker` client |
| `${VAR}` references for secrets | providers' `api_key`, MCP server environments (`harness-database::EnvVar`, `interpolate`) | registry credentials: a registry gets `${DOCKERHUB_TOKEN}`, never a stored secret |
| The runtime directory, emptied at every start, holding per-session state | `<db>/runtime` (the machines' `runtime/vm/…`, the console sockets) | container bundles, overlay upper/work dirs, sockets — **ephemeral by construction** (§4) |
| Landlock/userns sandbox for commands | `harness-sandbox`, `harness-sandbox-exec` | the *client* side only: the agent talks to a socket; it never runs a container itself |

The last row is the security boundary worth stating early: **the engine runs in the harness process,
outside the agent's sandbox.** The agent's command only opens a unix socket (a write grant on a
socket inode, the same grant the resolver sockets already need) — or calls a tool, which needs no
socket at all. Everything a container may
do is therefore decided by our policy code, not by Landlock — which is why §7 is the most important
section in this document.

---

## 3. The engine, the crates, and what the host needs

**One engine, and it is our own** — what the earlier drafts weighed as *Option A* and the operator then
chose. The harness process owns the store, the lifecycle, the OCI spec, the namespaces, the policy and the
Docker API; an OCI runtime does the last inch. The two alternatives those drafts considered — a rootless
`dockerd`/`podman` per workspace, and `containerd` + `nerdctl` — are **removed from this document**: they
were rejected (the network model of §5, the store of §4 and the isolation of §7 are ours, and a daemon
would put a service with full authority underneath them), so keeping their designs here would invite a
decision that has been made. §3.2 and §3.3 are deliberately left as gaps in the numbering: cross-references
elsewhere name §3.4 onward, and renumbering would silently repoint them.

### 3.1 Our own manager, driving an OCI runtime directly (`libcontainer`/crun)

The harness process owns: the image store, the container lifecycle, the OCI spec it generates, the
network namespace, the policy, and the Docker API. An OCI runtime — **`youki`'s `libcontainer`
crates (pure Rust, no daemon, no external binary at all)** or **`crun`** as a small external binary —
does the last inch: clone the namespaces, `pivot_root`, drop capabilities, exec.

- **Fits every requirement**: one container = one netns we created = one peer on our relay (§5,
  impossible to do cleanly with a daemon's own bridge); images in our DB (the daemon-free design has
  no competing store); rootless and ephemeral by construction; no host service.
- **Cost**: we write the Docker API subset (§6), a registry client (pull/push), and image unpacking.
  Build is the expensive one (§6.6).
- **Dependency**: none beyond a runtime crate/binary — the same class of dependency as QEMU
  (`youki` vendored, or `crun` installed like `qemu-system-*`).

### 3.2, 3.3 — removed

The two engine options this section used to weigh (a per-workspace rootless `dockerd`/`podman`, and
`containerd` + `nerdctl` per workspace) are gone from the document with the decision. What they argued is
settled: a daemon underneath our store, our network and our policy is what §3.1 exists to avoid, and
`nerdctl` exposes no Docker-API socket at all (§6). §3.4 onward keeps its numbering.

### 3.4 Ubuntu 22.04 and 24.04 compatibility (the AppArmor question, asked of this section)

The feature has to work on **both hosts the harness runs on — 22.04 (jammy) and 24.04 (noble)** — and
the two releases differ in exactly one container-relevant policy: **24.04 restricts unprivileged user
namespaces to processes whose AppArmor profile carries `userns,`** (or that hold `CAP_SYS_ADMIN`;
`kernel.apparmor_restrict_unprivileged_userns` turns the restriction off), where **22.04 has no such
restriction at all** — its 5.15 kernel predates the mediation, which arrived with 23.10's AppArmor
4.0. `docs/regression-coverage.md`'s nested-userns row is where the same rule bit our own sandbox, and
`docs/running.md` is where the profile we already ship is written down.

| | 22.04 (jammy, kernel 5.15) | 24.04 (noble, kernel 6.8) |
|---|---|---|
| unprivileged user namespaces | **allowed** — no profile, no sysctl | restricted unless the process's AppArmor profile grants `userns,` |
| what that costs us | nothing new: `harness-sandbox-exec` already creates a userns there | one profile we own, already written for the sandbox (`/etc/apparmor.d/harness-sandbox-exec`) |
| Landlock | **ABI v1**, reported as `partial` (`docs/architecture.md`): no `LANDLOCK_ACCESS_FS_REFER`, so an unpack that moves a file into place must link+unlink rather than rename | ABI v2+ |
| the archive's engines | `podman` **3.4.4**, `crun` **0.17**, `rootlesskit` **0.14.6**, `slirp4netns` 1.0.1, `fuse-overlayfs` 1.7.1, `uidmap`, `docker.io` — all universe | `podman` **4.9.3**, `crun` **1.14.1**, newer everything, plus the shipped `userns,` profiles |
| cgroup v2 (the unified hierarchy) | default since 21.10, so neither release needs anything special | default |
| unprivileged overlayfs (`userxattr`) | **measured on this host (22.04.5): it works** — lower visible, a write in the upper, the lower untouched, with and without `userxattr` (the helper passes it anyway, which is harmless where it is not needed). Re-measure on any other host: the kernel's configuration, not its version, decides | to measure |

The jammy row has a consequence worth stating before a 22.04 host is the one that has to run it: **this
engine behaves identically on both releases**, because the manager, the spec, the store and the policy are
our code and the only host-dependent inch is the runtime inside the helper we ship. A design that deferred
to a distribution's engine would instead inherit whichever podman that release froze (jammy's 3.4.4 and
crun 0.17 are frozen for the life of the release, against noble's 4.9.3 and 1.14.1).

On 24.04 specifically the `userns,` grant is needed by **whatever calls `unshare(CLONE_NEWUSER)`**, and
here that is **our own helper** (`harness-container-exec`, §7.2) — it creates the user namespace itself and
the runtime never creates one. 24.04 therefore costs **one AppArmor profile we ship**, naming our binary's
real path: the same fix the sandbox's error message already documents for `harness-sandbox-exec`, and the
reason one profile covers the feature. That cost is not new on a host that already runs our sandbox — a
host where `bash` tool calls work under `--isolate` has already either profiled a userns-creating binary of
ours or relaxed the sysctl. `uidmap` is the one package the range adds, and the range is on by default (§3.6,
§7.2); `--container-uid-range 0` is a deployment that does not need it. Everything else is what the harness already needs.

### 3.5 The crates this lands in

The engine decision says *who runs a container*; this says *who owns the code*. The names are the
operator's, extended to the full set by the repository's habit of one crate per concern plus a
`-tools` sibling when the agent gets tools for it (`harness-qemu` + `harness-vm-network` +
`harness-qemu-tools`).

| Crate | Owns | Depends on |
|---|---|---|
| `harness-docker-admin` | **the Docker API server** (the operator's "docker api server for administration"): both unix sockets, HTTP/1.1 framing and the hijack, the `/v1.x/…` routes, version negotiation, streaming (`logs`, `stats`, `events`, `attach`), Docker-shaped errors and the refusal sentences — and the **one** place a request is judged: the admin profile in full, the workspace profile filtered (§6.3) | `harness-docker-images`, `harness-docker-containers` |
| `harness-docker-images` | **the image store**: blobs under `<db>/container-images/blobs/sha256/<hex>`, the catalogue (§4.1), manifest/config parsing and platform resolution, layer unpacking, the registry v2 client (pull and push) with `${VAR}` credentials, digests, the allow-list view, GC | `harness-database`, `harness-config` |
| `harness-docker-containers` | **the container lifecycle**: the OCI spec we generate, the per-container user namespace and cgroup, rootfs assembly, volume binds confined to a workspace, create/start/stop/wait/remove, log capture, and the `runtime` module — the `Runtime` trait with `ProcessRuntime` behind it, driving the helper binary this repository ships (`harness-container-exec`: it creates the namespaces, assembles and mounts the rootfs, pivots and execs), so §13.3 is answered by our own code rather than by a dependency | `harness-docker-images`, `harness-docker-network` |
| `harness-docker-network` | **the peer**: the container's network namespace, the tap handed into it, `ctr-<name>` in the relay's DNS, port mappings in the shared table. Split from `harness-docker-containers` for the same reason `harness-vm-network` is split from `harness-qemu` | `harness-vm-network` |
| `harness-docker-tools` | **the agent's tools** (`container_images`, `container_list`, `container_create`, `container_start`, `container_exec`, `container_stop`, `container_logs`, `container_status`, `container_remove` — mirroring the `vm_*` set), calling the *same* policy entry points the workspace socket uses, in process, so there is one policy implementation and no socket on this path | `harness-docker-*`, `harness-tools` |
| `harness-docker-build` | **the Dockerfile engine** (§6.6): the parser (`dockerfile`), and the builder that drives the manager for every `RUN` and commits the overlay's upper as one layer. The legacy `POST /build` is what calls it, and the `image_build` tool calls the same function in process. **No embedded `buildkitd`**: BuildKit runs as a per-workspace rootless host daemon this crate supervises, and the Docker API's `/grpc`/`/session` are proxied to it (`specs/buildkit-support.md` §4–§5) | `harness-docker-containers`, `harness-docker-images` |

What deliberately does **not** become a crate:

- the **switch and the allow list** are workspace attributes, so they live in `harness-database` (the
  `Workspace` fields) and `harness-config` (the policy document), exactly as `vm`/`gpu`/`desktop` do;
- **registration and the switch resolver** stay in `harness-core`, and the HTTPS API with the
  Containers tab's routes in `harness-httpd` — the same touch points every switch has;
- the **OCI runtime abstraction** is a module inside `harness-docker-containers`: one trait, two
  implementations, no independent consumers;
- a second crate for the **workspace socket** is not worth it — it is the same routes under a
  different policy *profile*, and splitting it would duplicate the routing §6.3 filters.

The dependency direction is acyclic and one-way: `admin → {images, containers}`, `containers →
{images, network}`, `network → harness-vm-network`, `tools → {admin, containers}`, `build → images`.
Nothing under `harness-docker-*` is reachable from `harness-sandbox`, `harness-bash-tools` or the
agent's own process: the sandbox only ever sees a socket inode (§2).

### 3.6 What must be installed on the host (answered for 22.04 and 24.04)

The answer is deliberately short, because the hard parts are already ours:

| | 22.04 (jammy) | 24.04 (noble) |
|---|---|---|
| **packages** | **none** beyond what the harness already needs | same |
| **AppArmor** | nothing to do — unprivileged user namespaces are unrestricted | **one file we install**, granting `userns,` to our namespace helper — installed by the same script that installs the sandbox's profile today, with the same check `install-system-deps.sh` already runs for `harness-sandbox-exec` |
| **kernel** | 5.15: user namespaces, cgroup v2, `tun`, overlayfs in a user namespace (`userxattr`) | 6.8: the same, with a complete Landlock ABI |
| **if the kernel refuses an unprivileged overlay mount** | `apt install fuse-overlayfs` (universe) — the only optional package, and only on a host that refuses. The mode is probed at start-up and logged, like the Landlock ABI | same |
| **the agent's own `docker` commands** | `apt install docker.io` (the CLI — universe) — **optional**: our tool calls need nothing installed | same |
| **never needed** | a `dockerd`, `containerd`, `podman`, `slirp4netns`, root, or any daemon at all. `uidmap` (`newuidmap`/`newgidmap`) comes with the default install — `install-system-deps.sh`'s `containers` group, `uidmap` on Debian, `shadow-utils` on Fedora, `shadow` on Arch — because the uid range (§7.2) is **on by default**; `--container-uid-range 0` is the deployment that does not need it | same |

Four of those deserve a sentence:

- **The namespaces are created by us, not by a runtime.** §5 needs the container's network namespace to be
  one *we* built (a tap peer of the relay), so **our helper** (`harness-container-exec`) creates the user
  and network namespaces, assembles and mounts the rootfs, pivots and execs — there is no separate runtime
  process to hand the namespace to, which is what keeps 24.04's AppArmor story to **one profile naming one
  binary of ours**.
- **The runtime dependency is answered, and the answer is none** (was open question §13.3): the kernel
  half is this repository's own helper binary, driven through the `Runtime` trait. Nothing is installed,
  nothing varies between the two releases, and there is no daemon to babysit.
- **The uid range is on by default, and it is what a real image needs.** A container always maps the
  operator's own uid to `0` inside its namespace — "root inside is the operator outside" — and §7.2's
  **default** adds the operator's whole `/etc/subuid` block as uids `1..=65536`, which is what makes
  `apt`'s `_apt`, a `USER app` account and a `chown` inside a `RUN` work the way they do under rootless
  Docker. That range is a second id-map line, which only the setuid helper may write, so the base install
  carries `uidmap`; a deployment that wants every file to stay the operator's own asks for
  `--container-uid-range 0` (one uid, no `/etc/subuid`, no setuid helper), and a host without either is
  told which package to install or which value to ask for rather than left with an errno.
- **The harness probes and reports, once**, in the house habit the Landlock ABI line established:
  user namespaces usable, overlay mode (`overlay` or `fuse-overlayfs`), cgroup v2 delegation, the
  helper present and runnable, the admin port bindable — and a probe that fails becomes a sentence at the
  feature's edge, never a half-working container.

### 3.7 Decision summary

| Decision | Choice | Why |
|---|---|---|
| Process model | one **manager in the harness process**, per-workspace state | requirement 2; mirrors `harness-qemu`'s manager |
| Container execution | our own helper (`harness-container-exec`), started by us | no daemon, no runtime package; we own the spec and the namespaces |
| Image store | **our database directory** (content-addressed blobs + catalogue documents, §4.1–§4.2) | requirement 3; source of truth, engine-independent |
| Container filesystem | overlay in `<db>/runtime/containers/<ws>/<id>/` | requirement 4 |
| Volumes | `<ws>/.harness/containers/volumes/<name>`, bind sources confined to the workspace | requirement 9 |
| Network | one local peer per container on `harness-vm-network` | requirements 6 and 10 |
| API surfaces | an admin **TLS port of its own**, a per-workspace **unix socket** with `DOCKER_HOST`, two policies, both enforced in our code | requirements 7 and 8 |
| Visibility | the store is global; a workspace sees its **allowed** images only | requirements 11 and 12 |
| Code shape | six `harness-docker-*` crates, one policy implementation | operator's naming, the `harness-qemu`/`harness-vm-network` precedent (§3.5) |

---

## 4. Storage: three lifetimes

Three kinds of state with three different lifetimes, and keeping them apart is most of the design.

| State | Lives in | Lifetime | Why there |
|---|---|---|---|
| **Images** (blobs, manifests, refs, allow lists) | `<db>/container-images/` — blobs and catalogue documents (§4.1–§4.2) — plus the allow list on the workspace | until deleted by the operator | requirement 3; shared by every container-enabled workspace, subject to §7 |
| **Containers** (bundle, `config.json`, overlay upper/work, state, logs, the workspace socket) | `<db>/runtime/containers/<workspace>/<container>/` | **until the harness stops** — swept at shutdown *and* at start-up | requirement 4, and already the directory's own rule: `Database::runtime_root` documents that it "is cleared once at start-up"; §9.4 adds the shutdown half |
| **Volumes** | `<ws>/.harness/containers/volumes/<name>/` | with the workspace | requirement 9; data the operator means to keep, counted in the workspace's usage |

### 4.1 The image store

```
<db>/container-images/
    blobs/sha256/<hex>            # content-addressed: layer tarballs, configs, manifests
    images/sha256/<hex>.yaml      # the catalogue: one document per image, hand-readable
    incoming/<uuid>.part          # a download in flight (swept at start-up if a run was killed)
```

- **Content addressing is the same rule as attachments**: the blob's name is the digest of its
  bytes, written to a temporary file and renamed into place, so a re-pull of the same layer costs
  nothing and a corrupt blob is detectable by reading it back.
- **The catalogue is documents read by a directory scan, not tables** (§4.2 is the argument for
  that). One document per image, in the shape the machines' media library already uses
  (`harness-qemu::images::MediaLibrary` — a directory of items, each with a serialised spec):
  - `id` — the manifest digest; `media_type`; `platform { os, arch }`;
  - `config` — what a container needs from the OCI config: `entrypoint`, `cmd`, `env`, `workdir`,
    `user`, exposed ports, labels;
  - `refs` — `(repository, tag)` pairs, many per image;
  - `layers` — the ordered layer digests, which is also the only "is this blob still needed?" index
    there is;
  - `size`, `source_registry`, `pulled_at`.
- **Pull** (admin only): registry v2 API over HTTPS (`/v2/<name>/manifests/<ref>`, `Accept` for
  manifest lists and OCI indexes, `/v2/<name>/blobs/<digest>`), then: resolve the platform, download
  the config and every layer, verify each digest **before** committing it, and write the **document
  last**, with a write-then-rename — so a failed pull leaves blobs (harmless: content-addressed, and
  collectable) but never a half-image.
- **Push** (admin only): the same protocol in reverse, from our blobs.
- **Delete**: unlink the document, then unlink each of its layer blobs **only when no remaining
  document lists that digest** — one scan of a small catalogue instead of a reference-count table,
  and the same "the files are the truth" discipline the media library already follows.
- **Credentials**: a registry entry carries a `${VAR}` reference (the provider pattern), resolved at
  pull/push time from the harness process's environment. Nothing stored is a secret.

### 4.2 The catalogue's engine (asked: could `redb` be used instead of SQLite tables?)

**There are no SQLite tables to replace: the harness has no SQL engine anywhere.** Persistence is YAML
documents on disk (`workspace_<uuid>.yaml`, one file per session) plus content-addressed files for
attachments, and the machines' media library is a directory of per-item directories, each carrying a
serialised spec. So the honest question is narrower — *documents on disk, or an embedded store such as
[`redb`](https://github.com/cberner/redb)?* — and both are real:

| | documents + files (recommended; the house pattern) | `redb` (pure Rust, ACID, MVCC, single file) |
|---|---|---|
| consistency with the rest of the harness | total — one style of persistence, one backup story, one migration habit (a missing field defaults) | a second on-disk format that nothing else in the repository writes |
| the operator's hands | an image document can be read, edited, `grep`ed and attached to a ticket | needs the harness (or a redb tool) to inspect |
| a failed pull | atomic write-then-rename of one document; blobs are already content-addressed | a real transaction — strictly nicer |
| lookups | a scan of a small catalogue (hundreds of images, thousands of layers) | O(log n) by key — strictly better at scale |
| concurrent readers | the document is re-read whole; fine at this size, and a pull holds no lock | MVCC: readers continue while a writer commits |
| cost | zero new dependencies | one new dependency; values are copied into its copy-on-write B+tree, and deletes leave the file needing an explicit `compact()` — a store that pulls and prunes layers churns exactly that |

**Recommendation: documents and files, with the blob layout unchanged should that ever stop being
enough.** The layers are files either way — a multi-hundred-megabyte layer as a `redb` *value* would
be copied into the B+tree and rewritten on every commit, which is precisely what this design avoids.
Keeping the catalogue behind a small read/write API (§3.5's `harness-docker-images`) means the engine
stays a swappable detail: if the catalogue ever outgrows "a few thousand documents", or the UI needs a
real index over labels and layers, `redb` can be introduced *behind that same API* with no change to
the blobs, the images or the containers. Its data shape suits this well — `image:<digest>` → the
document, `tag:<repo>:<tag>` → digest, `blob:<digest>` → size — which is why it is the store to reach
for *if* we reach for one. Introducing it now would buy transactions we do not yet need at the price
of a second persistence mechanism in a repository that has exactly one (open question §13.11).

### 4.3 A container's filesystem

- The bundle is generated from the image's config (entrypoint, cmd, env, workdir, user, ports) plus
  the harness's own additions (§7).
- Root filesystem: **overlay**, lower = the image's **flattened tree**, upper/work = the container's
  own directory in the runtime folder. The tree is built **once per image**
  (`<db>/container-images/unpacked/sha256/<manifest-digest>/`, marked complete when it is whole) by
  applying the layers in order and flattening them: a layer's whiteout (`.wh.<name>`, or
  `.wh..wh..opq` for a whole directory) deletes what the layers below put there, which is what the
  character device overlayfs would interpret — and an unprivileged process cannot create a device node
  on a host filesystem (measured: the superblock belongs to the initial namespace). Flattening once is
  also why a container's rootfs needs no whiteout awareness of its own, and every container of an image
  shares one copy. Unprivileged overlayfs needs kernel ≥ 5.11 with `userxattr`, so both of our releases
  qualify *by version* — but §3.4 is the reason to **measure the mount on each host**, because it is the
  kernel's configuration, not its version, that decides. When the mount is refused the fallback is a
  plain copy (slow but correct): the store's design does not change, only the mount.
- Nothing the container writes survives its container: no upper dir is promoted to a volume implicitly.

---

## 5. The network: a container is a peer, exactly like a machine

This is the section that decides the engine, and it reuses the machinery a sandboxed *command*
already uses (`specs/qemu-vms-specs.md` §4.11 — a command that joins the machines' network).

For each container, the manager:

1. `hub.reserve_local_peer("ctr-<name>")` — an address from the same allocator a machine uses, so
   containers, machines and shell commands never collide.
2. Creates the container's **network namespace** (done by our manager, before the runtime is
   invoked), creates a **tap** inside it, configures address, MTU, default route and the relay as
   its resolver — the same steps `harness-sandbox-exec` performs for a command.
3. Hands the tap descriptor to the relay over `SCM_RIGHTS` and calls
   `hub.attach_local_peer(&peer, workspace, name, Conduit::tap(fd))`.
4. Passes the netns **path** to the runtime through the OCI spec's `linux.namespaces` entry (an OCI
   runtime can join an existing namespace), so the container is born on our wire and has no other.

Consequences, all of them things the machines already have:

- The container reaches the machines of its workspace, and they reach it: `ping`, `ssh`, HTTP, any
  protocol — it is a peer, not a NAT.
- DNS: the relay answers `ctr-<name>` and the bare slug for its workspace's peers, `vm-<name>` for
  machines, and forwards the rest — so a container can `curl vm-build:8080`.
- The internet arrives through the relay's NAT (packages install inside a container as they do
  inside a machine).
- **Inbound** is by explicit port mapping, exactly as for a machine (`ports: [{host, to, proto}]`,
  loopback unless an address is written). A container gets the same table.
- **Isolation is `per-workspace`** (the same setting the machines use): another workspace's
  containers and machines are as far away as any host, and the DNS view is scoped the same way.
- `--network=host`, `--net=host` and `--network=container:<id>` from the client are **refused** (the
  container's network is ours; a client may only choose `none` — no network — or our network).
- IPv6 rides along the same way it does for machines: an RA/ULA lease on the conduit.

**All three peer kinds see each other inside one workspace** — a machine, a container and a sandboxed
command — because all three are local peers of the same `harness-vm-network` view:

| From → to | container | machine | sandboxed command |
|---|---|---|---|
| **container** | yes (same workspace) | yes, `vm-<name>` | yes, *while the command is listening* — and only then, because a command's descendants die with the command |
| **machine** | yes, `ctr-<name>` | yes (as today) | yes, *while the command is listening* |
| **sandboxed command** | yes — `curl 10.177.x.y:8080`, or `curl ctr-web:8080` | yes, `vm-<name>` | yes, while both live |

The leased address is **directly addressable**: no port mapping and no host loopback are involved. The
port-mapping table above exists for traffic from **outside** the workspace — the host and whatever can
reach it — which is the only traffic that needs a door. **By name** every peer is reachable in the
workspace that owns it and nowhere else: a container answers to **`ctr-<name>`** (registered by the
network driver), a machine to **`vm-<name>`**, and a sandboxed command to **`shell`** while it listens.
The name lookup is scoped **while looking**, not after: two workspaces may each have a container named
`web`, and each resolves its own `ctr-web` (measured before this: the second workspace's entry shadowed
the first's and the first then resolved to nothing, because the lookup had committed to the other
workspace's entry and the isolation rule could only refuse it). A name
**Loopback comes up before anything runs.** A container gets a network namespace of its own, and a
fresh namespace starts with `lo` **down and without its address** — the kernel assigns `127.0.0.1/8` to
the loopback interface when it is brought up. Until then a process inside cannot even *bind* it: an
image whose entrypoint binds loopback (a dev server, a database, `gunicorn --bind 127.0.0.1`, `nc -l
127.0.0.1`) died at start-up with `Cannot assign requested address` (measured: `python3 -m http.server
--bind 127.0.0.1` → `OSError: [Errno 99]`), which is most images that serve anything. The container
helper brings `lo` up as it joins the network — `harness_vm_network::tap::bring_up`, the same call the
sandbox wrapper makes for a command's own namespace, so the two peer kinds cannot drift apart — and it
is best-effort: a container that does not use loopback must still start.
answers with a **routable** address and nothing else: a peer's IPv6 link-local is *not* published as an
AAAA, because a link-local needs the interface's scope id and a resolver cannot carry one — answering it
made every ordinary client fail by name (`getaddrinfo` threw the whole reply away, `curl`/`wget`/`ping`
reporting *"Name or service not known"*, while `nslookup` — which asks without EDNS0 and prints what it
gets — showed the right address). A family a peer has no routable address in is answered **NODATA**
(rcode 0, no answers), and the answer is the question section plus the record: echoing the client's own
EDNS0 OPT record with the counts patched is a packet whose sections do not add up, which glibc discards
for the same reason. Every element of a workspace joins this network — a command, a container, a
machine — so a container's address is reachable from the workspace's commands and its machines. There
is no setting that puts an element outside it: the workspace socket and the admin port are not network
paths either way.

The asymmetry worth designing around is the command's lifetime: a container is a *service* and a
command is a *process*. So the durable direction is `command → container` (an agent curling, testing
or driving the service it started) and `machine → container`; `container → command` succeeds only
while that command is running — which is what a **background job** makes useful: it joins the network
like any other command (it used to keep the host's network, so two calls of one workspace could not
reach each other at all), it holds its peer for as long as the *job* runs, and the tool's answer names
the address and the name (`cmd-<8 hex>`) so the other peers of the workspace can dial it. Anything
longer-lived than that still belongs in a container or a machine. `127.0.0.1` is never the answer
across peers: each has its own network namespace, so it means that peer alone.

One thing the machines have that containers should **not** get by default: the machine's `vm-<name>`
DNS name is the *container's* view of the machines, but a container's own name is `ctr-<name>`, so a
name can never be ambiguous between a machine and a container of the same slug.

---

## 6. The two API surfaces

Requirements 7 and 8 are one mechanism twice — a Docker-API front end and a policy — on two different
transports, because the two callers live in different places:

| Surface | Transport | Who connects | Policy |
|---|---|---|---|
| **Admin** | **its own TCP port**, TLS with a client certificate — never the front-end API's port, never plain HTTP | the operator and `docker -H tcp://…`; the front end's own image page calls the same manager in process | **everything**: pull, push, build, tag, rm, prune, create/start/exec/attach/logs/rm, volumes, events |
| **Workspace** | a **unix file socket** inside the sandbox's `/run`, named by an environment variable the harness sets, plus the in-process tool calls | any command of that workspace, and the agent's tools | run and manage **its own** containers of **allowed** images, with volumes only inside the workspace (§6.3) |

### 6.1 The transports, exactly

**Admin — a port of its own.** The harness gains `--docker-port` (and `RDH_DOCKER_PORT`), default
**off**: a second listener that speaks the Docker API and nothing else, separate from the front-end
API's `--port` so that exposing one never exposes the other. It is TLS-only, like everything else the
harness serves, and it **requires a client certificate** (mutual TLS) — the harness already mints a CA
and a server certificate (`handyman-cert`), so the operator's setup is one command:

```
docker context create harness \
  --docker host=tcp://host:2376,ca=<db>/tls/ca.pem,cert=<db>/docker-admin/client.pem,key=<db>/docker-admin/client-key.pem
docker --context harness ps
```

**The reserved admin workspace.** A container belongs to a workspace (requirement 11), and the admin
port serves the whole deployment, so the surface needs to know whose container a request is about. It
has a default of its own rather than requiring the client to say: the deployment keeps one workspace
named **`harness-admin`**, created at start-up under the database (`<db>/admin-workspace`) with its
`containers` and `image_admin` switches on and `visibility: archived` — hidden from the operator's
workspace list, because it is the deployment's own and not one of theirs — and **every** request on the
port acts in it. A workspace already named `harness-admin` is used as it is, apart from those two
switches. Its containers are not special: the start-up sweep (§9.4) deletes every container a previous
run left, whichever workspace it belonged to, so a container created on the admin port never outlives the
harness.

**The `x-harness-workspace` header is refused by name**, and this is a correction rather than a
preference: buildx's own client — the one every BuildKit call comes from — never forwards a custom
header, so a header could never carry the workspace on the path that needs it most; and a client that
names a workspace and silently gets another one is worse than a sentence. **A workspace is reached
through its own container socket** (`<db>/runtime/containers/<key>/docker.sock`), which is what a command
running in that workspace already has as `DOCKER_HOST` and what the agent's container tools use
in-process (§8.4). The port's answer to the header says exactly that.

The client pair is minted by the **deployment** at start-up, into `<db>/docker-admin`, from the CA the
server's own certificate was signed by (never a second authority, and the CA's private key is never
copied there). An existing pair is kept, so a restart does not rotate the certificate out from under a
`docker` context that already works. The front end shows that line — both halves of it — with the
deployment's real paths, the way it already shows the TLS fingerprint (`GET /api/container-admin`, §8.2).

**A client for another machine is an export.** A pair beside the CA is useless where the `docker`
client actually runs: it has neither the certificate nor the CA that verifies the *server*, and a
bundle that is missing either cannot connect at all. `make client-cert OUT=<folder>` — the same thing
by hand is `handyman-cert --client <name> --out-dir <folder> --ca-dir <db>/tls` — mints a pair **from
the deployment's CA** into a directory of its own and adds the two things the pair alone lacks: a copy
of the CA's **public** certificate (byte for byte, `0644`; the CA's **private** key never travels,
because that is the one file that mints more certificates) and a `HOW-TO-USE.txt` written for someone
who has never seen this checkout — what each file is and which one is the secret, the
`docker context create` line **with relative file names** (so the bundle keeps working after it is
copied, which is the whole point), which workspace the port acts in, the `curl --cert`
equivalent, what the port may do, and what each failure means. The address it points at is an argument
(`--admin-host`/`--admin-port`), because no certificate can know it. Nothing is replaced without
`FORCE=1`, and a folder that already holds a `ca.pem` is refused rather than mixed with a fresh
certificate: a stale CA beside a new pair is a handshake that fails for a reason nobody would guess.
Measured with the real client: a bundle exported from a scratch deployment, then `docker context
create` **run from inside that folder** with the relative names, `docker version` (server `0.1.0`, API
`1.43`), `docker ps` and the `curl --cacert/--cert/--key` line of the instructions (`/_ping` → `OK`).

**Two things a real client needs, both measured rather than assumed:**

* **the workspace.** A container belongs to a workspace (requirement 11) and the operator's port serves
  the whole deployment, so it acts in the deployment's own reserved workspace, by name nowhere the client
  has to send: the context line is the whole configuration.
* **the API version prefix.** A `docker` client reads `API-Version` from `/_ping` and then puts that
  version in every path (`/v1.43/containers/json`). The harness answers `API-Version: 1.43` on `/_ping`
  (its own subset's version) and serves the same route table again under `/v1.43`, because axum picks the
  route **before** any middleware could rewrite the path — a client pointed at a server without either
  half gets *"the harness does not implement GET /v1.54/version"* for requests the harness does serve.

Two consequences worth stating: **plain `tcp://…:2375` is never served** (that would be
full container control, unauthenticated, reachable from the network), and the client certificate *is*
the authorization — no certificate signed by our CA, no admin surface. A bearer token is the
alternative if the operator prefers one (open question §13.12).

**Workspace — a unix socket with an environment variable.** One socket per workspace at
`<db>/runtime/containers/<key>/docker.sock` (`<key>` as in §8.1), bound into the command's fresh `/run` as
`/run/harness-containers.sock` exactly the way the resolver sockets already are (`RESOLVER_SOCKETS`
— the hand-off §4.11 of the machines spec describes), with
**`DOCKER_HOST=unix:///run/harness-containers.sock` set in the managed environment** of every command
of a container-enabled workspace — so `docker ps` works in the sandbox with no arguments and no
discovery. The socket belongs to the **workspace**, not to a session (a container is tagged with the
session that asked, so the front end can show who started what without the container's life depending
on the session's), and it needs write permission on the socket inode, which the sandbox's Landlock
writable tier already grants for `/run`.

**Tools need no socket at all.** The agent's `container_*` tools call the same policy entry point in
process (§3.5), so a sandboxed `docker` command and a tool call are judged by identical code and
differ only in transport.

### 6.2 What the admin surface may do

Everything, because it is the operator, authenticated by certificate: `/version`, `/_ping`,
`/images/*` (list, inspect, pull, push, tag, rm, prune), `/build`, `/containers/*` (create, start,
stop, restart, kill, logs, inspect, exec, attach, rm), `/volumes/*`, `/networks` (read-only — ours
are the harness's), `/events`.
Images pulled here are stored in the DB and become **visible to every container-enabled workspace
whose allow list names them** (§7.4) — or, if the operator prefers, invisible until allowed.

**What this build serves, measured.** The subset is the one the tests drive with a real `docker`
client: `/version`, `/_ping`, `/images/json`, `/images/create`, `/images/{name}` (DELETE), `/images/{name}/history`,
**`POST /images/load`, `GET /images/get`, `POST /images/{name}/tag`, `POST /images/{name}/push`,
`POST /commit` and `POST /build`** (the archive doors, the store's own tag/commit/push, `docker history`, and
the Dockerfile engine — §6.6),
`/info`, `/events`, `/volumes` (list, create, inspect, remove — a volume is a **directory of the
workspace**, §7.5), the **prunes** (`/images/prune`, `/containers/prune`, `/volumes/prune`,
`/build/prune`, `/networks/prune` — what `docker image prune` and `docker system prune` ask for, with the
rules below), `/containers/json`,
`/containers/create` (with `-p`/`-P`: a port is published on the **workspace's gateway**, §13.8),
`/containers/{id}/{json,logs,attach,diff,port,top,stats,start,stop,kill,restart,wait}`,
`/containers/{id}/archive` (GET/HEAD/PUT — `docker cp`, on a running container's merged view or a
stopped one's one-shot overlay mount, §11.1)
(`wait` **acknowledges before it answers**, which is what lets `docker run` register its wait before the
start and then read the run's own exit code),
`/containers/{id}` (DELETE), and the **exec** handshake — `/containers/{id}/exec`, `/exec/{id}/start`,
`/exec/{id}/json`, `/exec/{id}/resize` — which is what `docker exec` (and `docker exec -it`) speaks.
Everything else — networks, swarm, `search`, `pause`/`unpause`, `export`, `rename`, `update` — answers a
**501 with a sentence**, never a silent success: the fallback names the endpoint and the set the harness
serves (version, `_ping`, images `json`/`create`/`load`/`get`/`tag`/`rm`/`prune`, build, commit,
containers `create`/`attach`/`start`/`stop`/`kill`/`restart`/`wait`/`logs`/`inspect`/`exec`/`rm`/`prune`,
info, events, volumes and their prune) — a summary rather than an inventory, so the things the surface
does **not** answer are enumerated in §11.2. (`docker diff` used to be on that list for a reason worth
remembering: its handler was routed at `/containers/{id}/diff`, while the CLI asks
`GET /containers/{id}/changes` — measured, and fixed: the endpoint is served at the path the client uses.) Every route whose *name* is a **repository** goes through one wildcard (`/images/{*rest}`, the verb as
the tail), because a repository has slashes (`ghcr.io/owner/app`) and a single-segment parameter cannot
hold one — Docker's own API spells it `{name:.*}` for the same reason. A verb whose path a **parameterised route would
shadow** gets a route of its own rather than the fallback's answer: `load`, `get`, `search` and `prune`
under `/images/` otherwise match `/images/{name}` (the removal route) and are answered a bare `405
Method Not Allowed` with an empty body — measured with the real client, which then prints its own
*"request returned 405 Method Not Allowed … check if the server supports the requested API version"* —
so each is a named route, judged by the policy and answered with its own sentence. Two details of the
transport are the client's own
and are answered in kind: a container **without** a terminal gets the multiplexed framing
(`vnd.docker.raw-stream`: a stream byte, three padding bytes, a big-endian length — a plain-text body is
refused by the CLI with *"unrecognized stream: 104"*), and one that asked for a terminal gets its bytes
unframed; an **exec** is always streamed on an **upgraded** connection, because the `docker` CLI upgrades
for every exec (not only `-i`/`-it`), framing a non-terminal command's two streams (stdout 1, stderr 2)
and copying a terminal's bytes as they are.

### 6.3 What the workspace socket may do (and the tools, without it)

Exactly requirement 8, enforced **server-side** on every request, never by the client — and by the same
function the tool calls enter, so neither transport can be the loophole:

| Allowed | Refused (with the reason) |
|---|---|
| `GET /images/json` — **filtered** to the workspace's allowed images; **unfiltered** for an image administrator (it is managing the store, not choosing from it); **`GET /images/get`, `/images/{name}/get`** (export) and **`/images/{name}/history`** for an image it is allowed to **run**, even without the switch — the same rootfs and the same metadata it can read from inside a container | `POST /images/create` (pull), `POST /images/{name}/push`, `DELETE /images/{name}`, `POST /images/load`, `GET /images/search`, `POST /images/prune`, `POST /images/{name}/tag` and `POST /commit` — **unless the workspace is an image administrator** (§7.4), in which case all eight are allowed (`search` and `prune` then answer §6.2's not-implemented sentence, which is a capability and not a permission; `load`, `tag`, `commit` and `push` are implemented, §6.6) |
| `POST /containers/create` **only** for an allowed image (a tag that is not resolvable to an allowed digest is refused before anything runs); `POST /containers/{id}/start`, `stop`, `kill`, `restart`, `wait`, `DELETE`. A `-p`/`-P` mapping publishes on the **workspace's gateway** (§13.8) — the workspace's own table, one number each, so a duplicate is refused naming the container that holds it — while a **host IP** in the binding and a **UDP** mapping are refused by name | `POST /build` — **unless the workspace is an image administrator** (§7.4), and then it is §6.6's engine (whose base image may be any image in the store, not only an allowed one: a build is a store act) |
| `GET /containers/json` — **every** container of this workspace, whoever created it — `/containers/{id}/json`, `/logs`, `/changes` (Docker's own path for `docker diff`: the upper against the image's tree), `/port` (the workspace's own published mappings, §13.8), `/top` (the process table, read from `/proc` and reported with the pids **inside** the container), `/stats` (samples from the container's own cgroup v2 — memory, CPU time and process count; `stream=true`, the CLI's own default, is a **stream** of one sample a second on the one connection, each carrying the sample before it as `precpu_stats` so a client can show a **rate**, and it ends when the container does; `one-shot=true`/`stream=false` is one sample), `POST /containers/{id}/attach` (the container's own output, followed live — what a plain `docker run` needs; writing to its stdin is served for a container created with `-i`/`-t`, §13.2), `POST /containers/{id}/exec` (allowed: §13.2), and `/containers/{id}/archive` — `GET`/`HEAD` read a path **inside** the container (the running merged view, or a one-shot mount of a stopped one), while `PUT` writes one under exactly `exec`'s authority (§13.2), since a workspace that may run a command in its container may write the same file with `cp` | Anything naming a container of another workspace |
| `POST /containers/prune` and `POST /volumes/prune` — removing its **own** stopped containers and its own unused volumes, which is what removing them one by one already is; `POST /build/prune` and `POST /networks/prune` delete **nothing** (there is no build cache, and the networks are the deployment's own) and answer the empty shape rather than a 501, because `docker system prune` asks every door | `POST /images/prune` — **unless the workspace is an image administrator** (the store is shared): a prune is a bulk `rmi`, and it keeps an image a container record references and one any workspace's allow list names |
| `GET /version`, `/_ping`, and `/events` — what happens to **its own** containers while the client is connected (the bus is live: nothing is kept for a client that was not there, and another workspace's events are never streamed). The client's `filters` are **applied** — `type` (only `container` exists here, and asking for another type yields nothing rather than an error), `event` (Docker's action names, with `health_status` matching its states) and `container` (a name, an id, or an id prefix) — `--until` ends the stream at its time, and `--since` in the past is refused **with a sentence**: the harness keeps no event history, and an empty stream would look like a quiet deployment | Anything touching another workspace, the host, `/volumes` outside the workspace, `/networks/{id}/connect` |
| A **named** volume through `POST /containers/create`, and the `/volumes/*` **endpoints** too (`create`, `ls`, `inspect`, `rm`) — every one confined to the workspace's own directory (`<ws>/.harness/containers/volumes/<name>`, §7.5), so it is the operator's own file; a `rm` while a container still mounts the volume is refused naming the container, and `force` removes it anyway (what `docker volume rm -f` means) | `HostConfig.Privileged`, `CapAdd`, `Devices`, `PidMode=host`, `IpcMode=host`, `UsernsMode=host`, bind sources outside the workspace, `--network=host` |

**The scope is the workspace, not the session.** The socket carries a workspace, so `docker ps`,
`docker stop` and `docker rm` reach every container of that workspace: the ones this session started,
the ones another session started, and the ones the operator started through the admin port. That is
requirement 11 read together with requirement 10 — invisibility is *between* workspaces, and a
workspace is one service that runs its containers. `docker ps` shows which session created each
container (and the front end labels it), but the label is not a boundary; if the operator wants a
container the agent can see but not stop, that is the one policy question left open (§13.14).

Every refusal is a **sentence naming the field and the reason**, in the house style, not a bare
`403`: a model that asked for `--privileged` should be told that privileged containers are not
available in a workspace sandbox, and what it can do instead.

### 6.4 How it is implemented

A single in-process HTTP server (the same hyper/axum stack the HTTPS API uses) per surface — the admin
port and each workspace's socket — with one policy layer between routing and the manager:

```
request → parse (Docker API types) → policy(workspace, request) → manager → container runtime
                                          │
                                          └── refusal: a sentence, as the Docker API's own error JSON
```

`docker` compatibility details worth pinning down early, because they are what "it works" means:

1. `/_ping` and `/version` must answer with an `ApiVersion` and `MinAPIVersion` the client accepts,
   or every other call is refused client-side.
2. `docker run` is `create` + `attach` + `start`, and the attach upgrades the connection to a
   **hijacked** stream (raw HTTP/1.1 over the socket after `101 Upgrade`), which must carry the
   container's stdio — done: it is the container's own log, followed until the container ends (§6.2).
   This was the fiddliest part of the API, and the `exec` hijack proved the mechanism first.
3. `docker logs` needs `Content-Type: application/vnd.docker.raw-stream` framing.
4. `docker exec` (if allowed, §13.2) needs the exec-create/start pair plus the same hijack.
5. Errors are JSON `{"message": "…"}` with the right status; the CLI prints `message` verbatim, so
   our refusals reach the user.

### 6.5 The compatibility target

The verbs verified in the live probe (a real `docker` CLI against each surface) are the contract.
Proposed P0 set: `version`, `info` (a stub that states what we are), `pull`, `images`, `tag`,
`rmi`, `run`, `ps`, `logs`, `stop`, `rm`, `volume create/ls/rm`. P1: `exec`, `cp`, `stats`, `events`.
**The archive doors** (`load` and `save`) and **`build`** are done (§6.6), in both shapes: the legacy
`POST /build` with the harness's own engine, and BuildKit's own client — `/grpc` and `/session` proxied
to the workspace's rootless `buildkitd`, so a plain `docker build` needs no flags
(`specs/buildkit-support.md` §4). **`push`** is the remaining image verb. Anything outside the
set answers `501` with a sentence naming the endpoint — never a silent success.

### 6.6 Build, honestly

`docker build` is where compatibility gets expensive, in two independent ways:

- **The client's builder.** Modern `docker` defaults to **BuildKit**, which does not use `POST /build`
  at all: the CLI opens the docker socket, performs a BuildKit gRPC session over it (the `h2` upgrade
  path) and expects a BuildKit daemon on the other end. Serving that is a separate protocol, not a
  Docker API method — and **it cannot be steered by a header**, which is exactly what these two surfaces
  need in order to know *whose* build it is (measured below).
- **The Dockerfile engine itself.** Legacy `POST /build` still means parsing a Dockerfile and executing
  `RUN`/`COPY`/`ENV`/`WORKDIR`/… as containers. A minimal correct builder is its own project.

**Decided, and it follows from §3.1: the harness serves the legacy `POST /build` with its own engine,
and runs no *embedded* BuildKit daemon.** There were only ever two honest shapes: refuse BuildKit's
session with a sentence telling the caller to set `DOCKER_BUILDKIT=0` and implement the legacy
`POST /build` (context tar in, JSON progress stream out), or run a rootless `buildkitd` and proxy to it.
Embedding the daemon §3.1 exists to avoid is still off the table; **running one rootless `buildkitd` per
workspace beside the harness is not**, and that is what landed
([`buildkit-support.md`](buildkit-support.md) §5): the engine is ours, in process, behind the store we
already have, and `DOCKER_BUILDKIT=0 docker build` remains the legacy path. BuildKit's own client is met
where it is — `POST /api/workspaces/{id}/buildkit` hands an image-administrator workspace the
`docker buildx create --driver remote unix://…` line — **and** the Docker API's BuildKit path is served
too: `/_ping` answers `builder-version: 2` and `/grpc`/`/session` proxy the client's connection to that
same daemon, so a plain `docker build -f … .` works with no flags at all
([`buildkit-support.md`](buildkit-support.md) §4).

**Why a header cannot carry a workspace into BuildKit — measured** with a header-logging TLS probe
(`temp/buildx_headers_probe.py`) and `docker` 29.4.0:

| client | what it sent |
|---|---|
| `docker version` (the CLI's own client) | `HEAD /_ping`, `GET /v1.43/version` — **both** carrying `x-harness-workspace` (`DOCKER_CUSTOM_HEADERS` works) |
| `DOCKER_BUILDKIT=0 docker build` (legacy builder, the CLI's own client) | `POST /v1.43/build?dockerfile=…&t=…&version=1`, `Content-Type: application/x-tar`, **with** the header |
| `docker build` / `docker buildx build` (BuildKit) | a second `HEAD /_ping` from `Go-http-client/1.1` **without** the header, then `POST /grpc` with `Upgrade: h2c`, then `GET /v1.43/containers/buildx_buildkit_<context>/json` — buildx's **own** client, which does not read `DOCKER_CUSTOM_HEADERS` at all |

(The header in those rows is what the clients *sent*; **this deployment no longer reads it** — the port
always acts in its reserved admin workspace, and a request that carries it is refused by name. The
measurement is kept because it is the reason: the path that matters could never carry it.)

That measurement is why a BuildKit build cannot name its workspace through a header — and why the header
was removed rather than kept: the client's own path never carries it. It does not need to: a **workspace
socket** already belongs to one workspace, and the operator's port always acts in the reserved **admin
workspace** (§6.1) — the same rule every other route follows. P5
answers `/grpc` — the BuildKit session upgrade — by proxying it to the workspace's rootless `buildkitd`
(`specs/buildkit-support.md` §4.1), so a plain `docker build` builds in the workspace the request
resolved to. The privileged builder container buildx falls back to when BuildKit is unavailable — the
`moby/buildkit:buildx-stable-1` pull, the builder-container inspect, the create — stays refused, with a
sentence that **names the builder** buildx was booting and how to clear the selection
(`docker buildx rm <name>` for a builder you created, `docker context rm <context>` for a context's
own), so the fallback is legible instead of a bare
*"no container 'buildx_buildkit_…' is in this workspace"*. Measured: buildx chooses that driver from
`/_ping`'s `Builder-Version` — a daemon answering `1` (an older binary, or `--no-buildkit`) is the whole
reason a build ever lands there.

**What this build does today, measured through every door** (`POST /build`, the real `docker` CLI and
raw HTTP, against a deployment serving both surfaces):

| door | who asks | answer |
|---|---|---|
| admin port (mutual TLS, always its reserved admin workspace) | the operator | **builds** (the stream above): the admin surface may do everything the API implements |
| workspace socket, `image_admin: true` | a command in that workspace | **builds** the same way: the policy allowed it and the engine is the same one |
| workspace socket, `image_admin: false` | a command in that workspace | `403` `{"message":"a workspace cannot build images; an image is built on the admin surface and then allowed for the workspace"}` (§7.4), *before* the engine is consulted |
| a workspace with `containers: false` | — | there is no socket to ask: the refusal is the absence |
| the Docker API's BuildKit path (`/grpc` + `/session`) | plain `docker build` (its own client, which carries no workspace header) | **builds**: proxied to the workspace's rootless `buildkitd`, in the workspace the request resolved to — the socket's own, or the reserved admin workspace on the operator's port (§6.1) |
| the agent's `image_build` tool | an image administrator's session | **builds** through the same engine, in process, from the Dockerfile text it was given (§8.4) |

**The Dockerfile engine is implemented** (§6.6's own decision): `POST /build` — and the `image_build`
tool, which calls the same function in process — reads a Dockerfile and returns an image. How it runs is
the design worth stating, because it is what owning the engine buys:

1. `FROM` looks the base image up **in the store** (a build never pulls behind the operator's back: the
   sentence says to `docker pull` it);
2. a **container** is created from it, lazily, at the first instruction that needs a filesystem — its
   overlay's **upper** directory is exactly "what this build changed";
3. `RUN` is an `exec` into that container (the same helper and the same confinement every other
   container join uses, with the accumulated `ENV`/`ARG` and the current `WORKDIR`), `COPY`/`ADD` write
   into the upper, and the metadata instructions change the configuration being built;
4. the commit tars the upper into **one layer** — with a deleted file becoming the `.wh.<name>` whiteout
   and a cleared directory the `.wh..wh..opq` marker the unpacker reads, so a deletion in a `RUN` means
   something — merges the configuration (`Env`, `Cmd`, `Entrypoint`, `WorkingDir`, `User`,
   `ExposedPorts`, `Labels`, `Volumes`, `rootfs.diff_ids`, `history`) and points the tags at the result.
   The deployment's own `resolv.conf`/`hostname`/`hosts` are **excluded** from the diff: the runtime
   mounts them over the image's, and overlayfs copies a file up when it is mounted over, so they appear
   in the upper without the build having changed anything.

A build that fails leaves **nothing** behind — the container it works in is stopped and removed
whatever happens — and the sentence carries the failing command's **own output** (apt's *"setgroups
65534 failed"* is the answer; `exit 100` is not). The layer writer writes **long names** too: a path
over 100 bytes goes in as a GNU long-name entry, which is what apt's own cache files need
(`…_binary-amd64_Packages.lz4` — the first version refused one with *"provided value is too long when
setting path"*, after the `apt-get` itself had succeeded).

**A ranged build works, and it is the shape a real image needs.** With `--container-uid-range` the build's
own container is created with the range too, so `useradd`, `chown $USER:$USER` and a final `USER $USER` are
honoured exactly as they are at run time (§7.2). Four things about that path were settled by running the
operator's `dockerfiles/guestfs.Dockerfile` end to end, and each is a measured fact rather than a
preference: the id maps are written by a **parent** (a process cannot `newuidmap` *itself* — the setuid
helper refuses the self-map), and the child waits for both maps to land before it execs, because an exec
with an empty map loses the namespace-root capabilities the build needs; each upper layer is **streamed
out of the container's user namespace**, because the host operator may not read a mode-0700 directory a
mapped user owns; the build **bypasses its step cache** in that mode, since the cache's delta snapshot runs
on the host side (the default one-uid build keeps its cache); and a `USER` **name** is resolved against the
**image's own** `/etc/passwd` and `/etc/group`, never the host's NSS database, with the host's
supplementary groups cleared. Cleanup is part of the contract, not an afterthought: after the commit the
helper opens the overlay's `upper` **and** its `work` to **every** permission class so the host can delete
the bundle. A directory a container user creates can carry the operator's own *gid* — the container's gid
`0` is mapped to it — so the operator matches that file's **group** class, and POSIX applies the class that
matches rather than falling through to `other`; opening only `other` left apt's mode-0700 `partial`
directories unremovable (measured: the build reported success while its own log said the removal, and then
the next start-up sweep, failed with `Permission denied`).

What it refuses, it refuses **by name and line** — every instruction of Docker's own set is served, so what
is refused is a word that is not one, and the flags below: a custom `# escape=` directive, `--pull`,
a `--target`, another platform, a `COPY` that climbs out of the context, and a base image
that is not in the store. **`MAINTAINER`** is served (§11.1), the one deprecated field of Docker's set: Docker keeps it for a single
reason — it sets the image's `author` — and that is what this does, in the OCI configuration's own `author`
field, which is where a registry, a `docker save` and a `docker load` carry it. `ONBUILD MAINTAINER` is
still refused (a `MAINTAINER` is not something a child build runs), and an empty `MAINTAINER` is a sentence.
**multi-stage** is served (§11.1): a file may hold several `FROM`s, each starting a **stage** with its own
base image, its own filesystem (its own container, committed when the stage ends) and its own configuration
(`ENV`, `WORKDIR`, `CMD`, …). `FROM … AS <name>` names one, and a later `FROM <name>` builds on the stage's
image — so what the earlier stage configured is inherited, exactly as Docker does it. `COPY --from=<name>`
(or `--from=<index>`, Docker's way of naming a stage that has none, or `--from=<image>` for an image in the
store) reads that filesystem instead of the context: the source is a path **inside** the stage, the usual
destination rules apply (several sources or a trailing slash put the entries inside the destination), a
`*`/`?` in the last path component is a glob and anywhere else is refused by name, and so is a stage that
has not finished — including the stage the instruction is **in** (a stage cannot copy from itself) and a
name the file defines **later** (a stage can only build on one that came before it). The **last** stage is
the build's product and the only one that gets the tags; every finished stage before it is committed as an
**untagged** image in the store (Docker keeps its intermediates untagged too), with its layers unpacked once
so a `COPY --from` walks a tree rather than re-deriving one. `--target` (building a stage that is not the
last) stays refused by name, as it has been.
**The build cache** is served (§11.1): every instruction has a **content-addressed key** — the key before
it plus the instruction's own text, and for a `COPY`/`ADD` the bytes it carries (or the identity of the
image a `COPY --from` reads), so a change anywhere invalidates that step and everything after it, and the
same file and context rebuild to the *same layers*. A key the store has seen means the step is **replayed**
instead of run: what the step changed is recorded as a delta (a tar of the entries it wrote and one
whiteout per path it deleted) in a blob, and a hit unpacks that delta into the stage's overlay and says
`Using cache` in the progress — no shell, no network, no work. The cache is **store-local and shared by
every build** (the whole deployment's), which is what makes a second build of the same file free in any
workspace. A **whole stage** whose chain of step keys matches a recorded one is replayed as a single layer,
with its metadata instructions still applied, so the stage's configuration is what this file asked for.
`--no-cache` neither reads the cache nor writes its index (the image it makes still records its own stage,
which is how Docker's `--no-cache` also leaves a cache behind); `--cache-from=<image>` reads the stage
annotations a built image carries — `<chain key>=<layer digest>`, a label the layer travels with, so an
image that arrived from another machine can seed this one — and says so when an image carries none.
`docker build prune` drops every entry and then reclaims the blobs no image names any more (a layer an
image still points at is kept: the catalogue is the reference count).
**`HEALTHCHECK`** is served (§11.1), and it is a **real runner**, not a stored field: the instruction's
`Test` array and its options (`--interval`, `--timeout`, `--start-period`, `--retries`, in Go's duration
spelling) go into the image's configuration as Docker writes them — nanoseconds, so another engine reads
them the same way — and a **container** created from that image (or told `--health-cmd` itself, which
overrides it, or `--no-healthcheck`, which disables it) gets a thread of the manager's that runs the check
**inside the container** every interval, with `--timeout` killing a check that hangs (exit `124`, the code
`timeout(1)` uses) and recording `-1` with the runtime's own sentence when it cannot be run at all. Every
result is written to the container's **record** — where `docker ps`'s `(healthy)`/`(unhealthy)` and
`inspect`'s `State.Health` (status, failing streak, the last five runs with their output) read it — and a
**change** of status is announced on the events bus as `health_status: healthy|unhealthy`, which is
Docker's own event. `--start-period` is a grace time: a failure inside it is counted but does not make the
container unhealthy. `--start-interval` (Dockerfile 1.7, a different gap during the start period) is
refused **by name** rather than silently treated as `--interval`. The runner belongs to the manager, not to
the container's process tree: it re-reads the record each time round, so a stop, a remove or a **restart**
(a new `started_at`) ends it, and a **stopped** container keeps the last verdict for `inspect` while
`docker ps` shows only its exit.
**`ONBUILD`** is served (§11.1): the instruction is **stored** in the image's configuration
(`Config.OnBuild`, which is what a registry, a `docker save` and a `docker load` carry) and **fired** when
that image is a build's base — before the child's own first instruction, in the order the image recorded
them, with the child's build context for a `COPY`/`ADD` trigger. The triggers are the base's and are not
carried on: the image a child build produces has an empty `OnBuild`, exactly as Docker's does. Storing one
parses the inner instruction **now**, so a trigger nobody could run is refused by the build that writes it
rather than by the next person who builds from the image, and the three instructions Docker refuses inside
`ONBUILD` (`FROM`, `MAINTAINER`, `ONBUILD`) are refused by name; `ONBUILD` with nothing after it is a
sentence. The trigger commits **no layer**, and the configuration's history records it with
`empty_layer: true`, which is what keeps `docker history`'s sizes paired with the layers that exist.
`docker commit --change 'ONBUILD RUN …'` stores one too, through the same check.
Remote **`ADD <url>`** is served (§11.1), with Docker's own rules: the bytes are
written verbatim (a tar is **not** unpacked), the file is `600`, its `mtime` comes from the server's
`Last-Modified`, the name comes from the URL's path when the destination is a directory, a URL with no
name in its path is refused, and only `http`/`https` are fetched — a `file://` or `ftp://` source is not a
URL this build reaches for. A `RUN` in an image
with no `/bin/sh` fails with the shell that is missing, not silently.

A context's **`.dockerignore`** is applied rather than refused (it was refused, with a sentence, because
including a file the operator meant to exclude is the one build mistake that leaks something — honouring
the file is the other way of not leaking it). The rules are the ones Docker and `gitignore` share: `#` is a
comment, `!` re-includes, a trailing `/` is a directory **and everything inside it**, a leading `/` anchors
to the context root, a pattern with a `/` in it is anchored, one without matches at any depth, `*`/`?` stay
inside a component, `**` crosses them, and the **last** matching line decides. A `COPY` of something the
file excludes is refused naming the `.dockerignore`, so a source that is not there is never silently
absent from the image.

`FROM scratch` **is** served: it is not an image, it is the absence of one — nothing is looked up in the
store, the build starts from an empty tree and an empty configuration, and the image it makes has only
the layers the build itself wrote (the shape a statically linked program ships in). A `RUN` on scratch
fails naming the shell it does not have, which is the honest answer rather than a step that did nothing.

`--chown` **is** served, on `COPY` and `ADD`: the tar header of every file the copy carried in gets the
uid and gid it asked for, because ownership is the one piece of a file's metadata an unprivileged build
cannot put on the host's copy (a container maps one uid, §7.2) — so it is carried in the build and written
into the layer, where the unpacker applies it inside the image. A **name** is looked up in the image's own
`/etc/passwd` and `/etc/group` (the unpacked tree on this side, exactly where Docker looks); a name the
image does not have is a refusal naming it, never a silent `0:0`.

`STOPSIGNAL` is **not** on the refused list either: the parser reads it, the build writes it into the configuration
(`Config.StopSignal`), the image summary carries it (`ImageConfig::stop_signal`), and a container
created from such an image records it, so a plain `stop` sends the image's own signal first and
`SIGKILL` after the grace period exactly as before. A name the harness does not know (`SIGWHATEVER`)
is a **warning and `SIGTERM`**, never a failed stop — a container that asks for a signal we cannot
name must still be stoppable — while `SIGINT`, `INT` and `2` are all the same signal.

Measured with the real client: `DOCKER_BUILDKIT=0 docker --context harness build -t from-harness:1 .` on a
five-instruction Dockerfile printed the classic stream — `Step 1/5 : FROM alpine:3.20` … `Successfully
built e255b5269302` / `Successfully tagged docker.io/library/from-harness:1` — exit 0; the built image's
own layer holds exactly `built.txt` (written by the `RUN`) and `hello.txt` (the `COPY`); the operator
allowed it, `docker run -d` started a container from it, and its `CMD` printed the file the `RUN` had
written. `docker save` of the **built** image then carried two layers (the base's and the build's), so
what a build produces is an image like any other.

**The archive doors are implemented** — P5's first half. `POST /images/load` reads a `docker save`
archive: the legacy `manifest.json` shape Docker writes *and*, when the archive carries one, the **OCI
layout** (`index.json`, `blobs/sha256/…`) that `buildx --output type=oci` writes; `GET /images/get?names=…`
(the route the client actually uses, plus the older `GET /images/{name}/get`) writes the legacy shape,
which every `docker load` since 1.10 reads. Three properties are what make an import safe to trust:

* **an entry may not name a path outside the archive.** The files are staged in a directory under the
  store's `incoming/` (which the start-up sweep clears, so a killed import leaves nothing), and an
  absolute path, or one with `..`, is refused rather than written.
* **the bytes are checked against what the archive claims.** A file named after a digest is checked
  against it, and a layer is checked against the configuration's `rootfs.diff_ids` — the only claim an
  older archive makes, because its `<layer-id>/layer.tar` names the layer **id**, not the tar's digest.
  A mismatch is refused naming both digests and the blob it wrote is taken back out.
* **nothing is committed until everything is there**: blobs first, the catalogue document last.

**The metadata verbs read what is really there.** `docker history` pairs the configuration's own entries
with the layers they name (`empty_layer` marks the ones that have none), and an image whose configuration
records no history — a loaded archive — gets one entry per layer saying so rather than a blank table;
`docker top` walks the container's process tree through `/proc` and reports each row with the pid the
process has **inside** the container (from `NSpid`) and the container's own user, with `-` in the two
columns this process cannot measure honestly (CPU utilisation needs a sampling interval, and a container
has no terminal yet); `docker info` reports the deployment's own numbers (its driver is `harness`, there
is no Docker daemon behind it). None of the three invents a field.

**A networked container resolves through the relay.** The bundle's `resolv.conf` used to be a copy of
the deployment's own — the note beside it said *"the network half replaces it"*, and that half had
landed without it. This host's resolver is systemd-resolved's stub at `127.0.0.53`, which inside a
container is the container's own loopback, so a **networked** container could not resolve anything: the
operator's Dockerfile showed it as `apt-get update` exiting 100 with the route through `tap0` right
there. A container that has a network now gets its **gateway** as its nameserver
(`nameserver 10.177.0.1`), which answers a peer's own name and proxies everything else to the host's
resolver — measured: `getent hosts archive.ubuntu.com` answers from inside a container, and an
`apt-get install` fetches 48.6 MB through it.

**A tag and a commit are the store's own calls too**: `POST /images/{name}/tag` is `add_ref` — the same
call a pull and a build use to write a name, which moves a tag that already pointed elsewhere and reports
what it moved from — and `POST /commit` commits a container's overlay upper as one layer over the image it
was created from, with `changes` read by the **same Dockerfile parser** (only the configuration
instructions are allowed in them: a `RUN` or `COPY` there is refused, because a commit changes no files).
A commit copies a **running** container's filesystem without freezing it — the one difference from
Docker's `--pause`, which this runtime has no way to honour yet — and says so in the log.

The policy is the store's, with one deliberate asymmetry: loading needs the **image-administrator
switch** (it changes the shared store), while **exporting only needs the allow list** — a workspace may
export an image it is allowed to *run*, because that rootfs is what it can already read from inside a
container of it. The operator's port needs neither. A `docker save` of several names is one archive with
one `manifest.json` entry per image, and each blob is written once however many images name it.

Measured with the real client, both directions: `docker save busybox` on the host daemon →
`docker --context harness load -i busybox.tar` → *"Loaded image: docker.io/library/busybox:latest"*; then
`docker --context harness save busybox -o out.tar` → `docker load -i out.tar` on the host → *"Loaded
image: busybox:latest"* — and the loaded image, once the operator allowed it, **ran**: `docker run -d
busybox sh -c 'echo loaded-and-running; sleep 2'` answered the container id, `docker logs` printed
`loaded-and-running`. One limit is worth stating rather than discovering: a zstd-compressed layer
cannot be exported (the same limit the unpacker has) — it is refused by name. (`docker run` **without
`-d`** used to be the other, answering *"unable to upgrade to tcp, received 501"*; `attach` is served
now, §6.2 — `-i`/`-it` included — and the one thing it still refuses by name is a stream without the
upgrade the client performs.)

One bug this found, in the **unpacker** rather than the archive code: Docker's own layers begin with a
`./` entry, and the unpacker refused it as *"no path at all"*, so a loaded busybox could not be prepared
for a container. `safe_path` now answers "the tree's own root" for such an entry, which exists by
definition, and it is counted as skipped — the same fix is what makes **any** image whose layer names
`./` runnable, pulled or loaded.

**What remains of P5 is `push`** — the registry client in reverse — and the Dockerfile surface the
engine does not read yet (multi-stage, `.dockerignore`, a build cache: §13.15). Everything else is in
the build and tested: the parser, the three doors (`POST /build` on the operator's port and on an
image-administrator's socket, and the `image_build` tool in process), the container the build runs in,
the layer it commits, and the sentences it refuses with.

---

## 7. Isolation and policy (the part that must be ours)

### 7.1 The engine is outside the agent's sandbox

The manager runs in the harness process. An agent's command never creates a container; it writes to
a socket. So:

- The agent cannot name a host path in a mount (the *policy* sees the request and refuses it, §7.5).
- The agent cannot reach the registry (no pull on its socket; and `harness-vm-network`'s NAT is not
  a policy gate, so the refusal must be ours, in the front end).
- The agent cannot see another workspace's containers: the socket *is* the workspace scope, and every
  listing is filtered by the workspace on the manager's side.

### 7.2 One user namespace per container (requirement 5)

*(Implemented and measured: the mapping is `0 <the operator> 1` — root inside, the operator outside — plus
the operator's whole `/etc/subuid` block as uids `1..=65536`, which is the **default**. **A third
consequence was measured the hard way**, by the operator's own Dockerfile: with only the single mapping a
program that **drops privileges** inside a `RUN` cannot, because the uid it drops to does not exist in the
namespace — `apt-get update` exited 100 with
*"setgroups 65534 failed - setgroups (1: Operation not permitted)"*, its `_apt` sandbox user being uid
100. The failure sentence says so, and the range is what removes the cause. **The range is on by default**
(`--container-uid-range <N>` / `RDH_CONTAINER_UID_RANGE` / `container_uid_range:`, `65536`): uid `0` maps
to the operator (as always) and uids `1..=N` come from the operator's
`/etc/subuid` and `/etc/subgid` blocks, so `_apt` and every package postinst exist inside the container.
Two consequences are deliberate, and both are documented where they bite: the switch needs
**`newuidmap`/`newgidmap`** (the `uidmap` package, which `install-system-deps.sh` installs), because the
kernel lets an unprivileged process write exactly one line of its own id map and a range is a second; and
`setgroups` is **not** denied in that mode, since the helper wrote the gid map holding `CAP_SETGID` — which
is the other half of what apt's sandbox needs. The range is written by a **parent**, not by the process being mapped: the helper forks before unsharing, `newuidmap`/`newgidmap` write both lines from outside, and the child waits until both maps land before it execs (the measured self-map is refused, and exec with an empty map loses namespace-root capabilities). With the range on, a file written by a mapped non-root uid
belongs to the operator's *subuid* range (`100000:65536` on a stock Ubuntu) rather than to the operator —
still the operator's own delegation on the host, which is why a deployment that wants every file to stay
the operator's own asks for `--container-uid-range 0`. Its
**gid is the operator's own** whenever the container's gid is `0` (the ordinary case, and what apt's files
carry): the host then holds `<subuid>:<the operator's gid>`, an inode the operator neither owns nor may
read at mode 0700 — but *is* in the group of, so any permission widening for a cleanup must open the
**group** class too, never only `other`. The
helper refuses with a sentence when the range is on (the default) and the tools are missing, or when
`/etc/subuid` has no block for the operator.

**Four things about the range were settled by making it real** (they were the difference between a switch
that existed and one that could work). (1) The operator's **name** is read *before* the user namespace
exists: `getpwuid(getuid())` after the unshare answers `nobody`, and `/etc/subuid` is keyed by the real name,
so the lookup asked for a user with no block and the range could never be mapped — measured, and the first
thing the acceptance work found. (2) A requested range **wider than the operator's blocks is refused**, never
narrowed: a silent clamp would fail much later, inside a `chown` in some build, with a kernel sentence
instead of one naming the block and `usermod --add-subuids`. (3) A container that asks for a **non-root
user** is honoured when the range can represent it (`USER 1000` runs as uid 1000 — inside a range that id is
a real id outside, from the operator's block — with the container's process and every `exec` in it
`setuid`-ing to it) and refused **by name** when it cannot, naming the range or the switch; under
`--container-uid-range 0` that is the sentence it always was. (4) The one thing the architecture cannot supply itself
is the setuid helper: the kernel lets an unprivileged process write exactly one line of its own id map, and
a range is a second line, so the host needs **`newuidmap`/`newgidmap`** (`uidmap`) — which
`install-system-deps.sh` installs and which a host without it is told to install, by name, when the range is
on — which is the default.

Two consequences of a single mapping are deliberate and documented rather than worked around: a container
that asks for a **non-root user** is refused with a sentence (unless a range covers it, above) — running it
as root while it asked for somebody else would be a lie — and the container's `/dev` is populated by
**binding the host's device nodes**, because `mknod` of a character device is checked against the initial
user namespace and so is impossible without privileges.)*

Every container runs in its own user namespace with the operator's uid mapped to `0` inside — and, by
default, the operator's subuid block as `1..=65536` — the same rootless shape the command sandbox has,
and the same consequence we measured and documented
for it (`docs/regression-coverage.md`, the nested-userns row): **a container's `root` is the
operator's uid on the host.** A file a container creates in a workspace volume is the operator's;
`chown` inside can only target ids the namespace maps; no device node can be created on a host
filesystem. This is what makes rootless honest rather than cosmetic.

Host prerequisite worth stating up front, because we have already met it: on Ubuntu 24.04 the
AppArmor restriction (`kernel.apparmor_restrict_unprivileged_userns=1`) refuses user namespaces to
unconfined programs, so the **harness binary** — not a sandboxed command — needs an AppArmor profile
granting `userns,`, or the sysctl relaxed. The same conversation applies to containers verbatim.

### 7.3 What is never allowed, in either surface

`--privileged`, added capabilities, host devices (**none at all** — GPU classes included, §13.4),
`PidMode=host`, `IpcMode=host`, `UsernsMode=host`, `--network=host`, **paths outside the workspace**,
`--pid=container:` of a container outside the workspace, and any container in a workspace whose
`containers` switch is off. Each is a refusal with a sentence naming the field.

**A `-v` source is a path inside the workspace, or a named volume.** Docker's own rule decides which: a
source containing a `/` is a path, one without is a volume name. A relative path resolves against the
workspace root, an absolute one must lie inside it, and the check canonicalises **both** sides — so `..`
and a symlink pointing out are refused, not clamped, with a sentence naming the path and the workspace.
A source that is not there yet is created if its parent is inside (Docker creates a missing `-v` host
path); a destination must be an absolute path inside the container; `:ro`/`:rw` are the two modes.
A **file** source is mounted as the file it is.

The **operator's port** is the exception, and it is the *surface* that decides: a bind there may name
**any** host path, whether the request belongs to the reserved admin workspace (`§6.1`, the one a client
that names none gets), which is the one it always acts in — the operator is the one asking. A **workspace socket** is the workspace, so its binds are confined to its own root: that is the
surface a sandboxed command and the agent's own `container_create` reach, which is where the boundary
does real work.

Ownership is the one thing that does not change with a bind: the container's root is the operator, so the
operator's files appear inside as `root:root` and an image with a non-root `USER` cannot write to them —
running the container with `--user 0` is the way, the same shape as rootless Docker's.

### 7.4 Per-image allow/deny (requirement 12)

The switch enables the *feature*; the allow list decides which images the workspace may use:

- The allow list is a **field of the workspace document** (`allowed_images: [{rule, digest?}, …]`),
  managed from the workspace settings dialog (a list beside the switch, the way recipes sit beside the
  `vm` switch) and the API — a workspace attribute, like the switch itself, so it lives with it in
  `harness-database`. **Implemented**: `Workspace { containers: bool, allowed_images: Vec<AllowedImage> }`,
  both `#[serde(default)]` so a file written before the feature reads as *off with nothing allowed* — the
  only safe reading of a document that predates it.
- Matching is by **digest** first (immutable) and by **reference** (a tag or `repo:*`) as the
  operator's shorthand; a reference rule is resolved to digests when it is written, and re-resolved
  when the tag moves (with the change reported in the UI, because a moved tag silently changing what
  a workspace may run is exactly the kind of surprise the allow list exists to prevent).
- Unknown image: `POST /containers/create` refuses with the image's digest and the sentence that it
  is not allowed in this workspace.
- Default policy when the switch is turned on: **nothing allowed** (an explicit list is a decision),
  with the dialog saying so rather than shipping a surprise `alpine:latest` grant.
- **The reserved admin workspace is the exception, and only it**: it carries the wildcard rule (`*`),
  so a plain `docker build` on the operator's port may use anything the store holds — `docker pull X`
  and then `docker build FROM X` is the whole workflow there. The wildcard has no recorded digest and is
  resolved against the catalogue on every request, so an image pulled a moment ago is already allowed
  (`specs/buildkit-support.md` §5.5). It is a property of *that workspace*, not of the admin port: a
  workspace socket keeps its explicit grants.
- **An image administrator's own image is allowed for it, once it is really in the store** (asked for by
  the operator: *"when a workspace with image admin access enabled creates or pulls an image, it makes
  sense that workspace to have access to that image automatically … currently … the user is forced to
  open the workspace setting to allow the workspace that just pulled/created the image"*). The workspace
  that pulled, built, loaded or committed an image wrote it into the shared store with the power this
  switch grants, so the rule that lets it **run** what it just made is written with it: the reference the
  client used (the digest, for a build that named no tag), resolved through the store and recorded with
  the same digest the settings dialog records, in the same field the dialog edits — so the dialog shows
  the rule, editing or removing it works exactly as before, and another workspace still gets nothing
  (`Workspaces::allow_image`, one implementation the workspace socket, the operator's port and the agent's
  image tools all reach). It happens **only in the success branch, after the image is in the store**: a
  pull that failed, a build that failed and an import that failed allow nothing, and a workspace that is
  not an image administrator never gets here at all — its pull or build was already refused.
#### The image-administrator workspace (requirement 14)

The second switch, `image_admin`, makes a workspace a **special workspace that manages the images** —
**one or more** of them can be marked, and the designation is per workspace and nothing else: two
workspaces may both be image administrators, and neither is "the" one. It is an ordinary boolean on the
workspace document, so the deployment cannot get it wrong by keeping a list somewhere else
(asked for by the operator: *"is that possible we have an additional enable/disable check in the modal
settings to allow a workspace to build, push and remove images (only containers with opt docker image
admin enabled can manage the global images of the harness)?"*).

Off by default and **independent** of `containers`: running an image the operator allowed and changing
what **every** workspace can run are different powers. **A per-workspace switch is exactly why "one or
more" needs no list anywhere**: each workspace carries its own answer, so the deployment cannot disagree
with itself, there is no "the administrator" to hand over, and granting or revoking it is one field in one
document. An image administrator must still have
`containers: true` (it is a container workspace), and it gains, on all three of its doors:

| Door | An ordinary container workspace | An image administrator |
|---|---|---|
| the workspace socket | `GET /images/json` **filtered** to its allow list; pull, push and remove refused with a sentence | the **whole store** is listed; `POST /images/create` (pull), `POST /images/{name}/push`, `DELETE /images/{name}` and `POST /build` are allowed (build is answered by §6.6's engine sentence until P5) |
| the agent's tools | `container_images` filtered to the allow list, and no store-facing tool at all | the same nine container tools **plus** `image_list`, `image_pull`, `image_remove`, `image_build` |
| the admin port | (the same either way: it is the operator's, and it needs no switch) | — |

Every image administrator sees the **same** store — it is the harness's, not a workspace's — so two
administrators pulling the same layer store it once and either may remove what the other pulled. That is
the point of the shared store (requirement 3), and it is why the switch grants *store* authority rather
than per-workspace authority.

Two rules keep this from being a widening of every workspace's authority:

- the switch is the **operator's**, set in the workspace settings dialog beside the container switch; a
  session cannot grant it to itself, and there is no tool that changes it;
- an image administrator **still needs an allowed image to run one**: the allow list is about *running*
  and the switch is about *the store*, so pulling an image does not by itself make it runnable in that
  workspace (the operator allows it, or an administrator does and every workspace that is allowed it can
  then run it).

Each refusal names the switch — *"a workspace cannot remove images … only an image administrator changes
them"* — rather than a bare 403, because both the agent and the `docker` client print what we say.

### 7.4.1 What a real `docker` client sends (and what a create must therefore accept)

Six behaviours were found by pointing a real client — and a real registry — at a real harness, and each
is now a rule rather than a surprise (all six have tests, and five have live ones):

- **A create body is full of `null`s.** The CLI sends `"Env":null`, `"Labels":null`,
  `"HostConfig":{"Binds":null,…}` and more on *every* create. `#[serde(default)]` covers a field that is
  absent, not one that is explicitly `null`, so those fields are read with a `null_default`: `null` means
  the same as absent. (Refused before: *"the create request is not valid JSON: invalid type: null,
  expected a sequence at line 1 column 161"*.)
- **A bare command name is a command.** `execve` does not search `PATH`; Docker's runtime does, and
  `docker run alpine sleep 300` must run `/bin/sleep` out of the image. The helper searches the
  **container's own** `PATH` after the pivot, keeps the caller's spelling as `argv[0]`, and exits 127
  naming what the caller asked for when nothing matches. (Before: exit 127, *"cannot run 'sleep': No
  such file or directory"* — every fixture named `/bin/sh`, which is why nothing had caught it.)
- **A digest is a selector like a tag is.** `docker run sha256:<hex>` puts a digest where a tag would go,
  and `ImageRef::parse` reads that as the repository `sha256` with a hexadecimal tag, which resolves to
  nothing. `ImageStore::resolve_selector` therefore tries a digest **first** and a reference second, and
  both the API and the tools use it.
- **A real image's configuration says `null` where the image has nothing to say.** `ubuntu:22.04` — the
  operator's own example — carries `"Entrypoint": null`, because Ubuntu's images have no entrypoint, and
  the pull was refused with *"the image configuration is not valid JSON: invalid type: null, expected a
  sequence at line 1 column 442"* (`image_pull` with `{"image":"ubuntu:22.04"}`). A `null` means the same
  as an absent field, which is the same as the empty list: no entrypoint, no default command, no labels.
  `harness-docker-images::json::null_default` is that reading, in one place for the whole feature — the
  `docker` client's **create** body has sent `"Env":null`/`"Binds":null` all along — and the fields a
  format *requires* (a manifest's `layers`, a descriptor's `digest`) are deliberately still strict, so a
  malformed manifest stays a refusal rather than becoming an image with no layers.
- **An `exec` is a join, and a join has four traps.** Running a command inside a running container
  (`docker exec`, the agent's `container_exec`) is `setns` into the container's namespaces — and each trap
  was found by a real client, not by reasoning:
  1. **the PID namespace is `pid_for_children`, not `pid`** — `unshare(CLONE_NEWPID)` applies to
     *children*, so the process the manager recorded (the invocation that holds the container's
     namespaces) is itself still in the host's PID namespace: `/proc/<pid>/ns/pid` is the host's (and
     `setns` to it is refused with `EPERM`, because the check is against the initial user namespace),
     while `/proc/<pid>/ns/pid_for_children` is the container's;
  2. **joining a mount namespace does not move the caller's root** — `fs->root` still references the
     namespace the process came from, so absolute paths resolve to the **host's** filesystem (measured:
     `/proc/1` answered `systemd` and `/etc/motd` was the host's) while the container's mounts sit in the
     namespace just joined. The fix is the standard one: `fchdir` to `/proc/<pid>/root` (opened before the
     joins, resolved by the kernel in the target's namespace) and `chroot(".")`;
  3. **the user namespace is joined first**, because it is what grants the `CAP_SYS_ADMIN` the other joins
     are checked against; and the **PID** join is followed by a `fork`, so the command is born inside the
     container while the helper stays outside to report its exit status;
  4. **a container is not "running" the moment its process exists.** A join that arrives while the helper
     is still mounting and pivoting lands in the host's mount namespace — refused, or worse, accepted.
     The helper therefore writes one byte to `<bundle>/started` immediately before the container's
     `execve`, and `Runtime::spawn` waits for it before it reports the container running; a helper that
     exits without writing it is not a timeout but a container that ran and failed, whose exit status and
     log sentence are the answer.
  The command runs with the container's own environment and working directory, and `docker exec -e`
  (`container_exec`'s `env`) **adds to** that environment, the caller's value winning for a name the
  container already has. `-t` gives the command a **pty of the container's own** (the helper relays it,
  and a `resize` reaches it through a size file the helper reads); the CLI *always* upgrades the
  connection for an exec, so the harness streams on the upgrade in both cases.
- **A reference is completed the way Docker completes it.** `docker pull alpine:3.20` arrives as
  `fromImage=docker.io/library/alpine` (the CLI normalises) while `docker run alpine:3.20` sends
  `alpine:3.20` (it does not) — so `ImageRef::parse` completes a bare name to `docker.io/library/…` and
  an owner-only name to `docker.io/…`, and the two spellings become the same reference. Without it,
  running an image the same client had just pulled and the operator had just allowed answered *"no
  image 'alpine:3.20' is in the store"*. The operator's **rule text** still keeps their own spelling
  (that is what the dialog shows back), because the recorded digest is what the workspace is allowed.

### 7.5 Volumes and mounts (requirement 9)

- Named volumes: `<ws>/.harness/containers/volumes/<name>`, created on demand, listed and removed
  through the API, counted in the workspace's usage like every other file under it.
- Bind sources: resolved (symlinks first) and required to be **inside the workspace**; anything else
  is refused naming the path. Anonymous volumes go under the same directory, keyed by container id.
- Container-to-container volumes: only inside one workspace (§7.6).
- Ownership: the container's userns maps `0` → the operator, so files land as the operator and the
  editor/file tools can read them (`§7.2`). No idmapped mounts are needed while every container of a
  workspace shares one mapping; if containers ever get *different* mappings, idmapped mounts are the
  tool (kernel ≥ 5.12).

### 7.6 Workspace invisibility (requirement 10)

| Surface | Enforced by |
|---|---|
| Addresses and DNS | `harness-vm-network`'s `isolation: per-workspace` (already true for machines) |
| Container listing and control | the manager keys every container by workspace; the socket carries the workspace; there is no API that names another's container |
| Volumes | the path rule of §7.5 (a volume is a directory under one workspace) |
| Images | the store is shared, the *visibility* is per workspace via the allow list — the one place a workspace sees something that is not inside it, and by design |
| Logs and exec | scoped by container → workspace, checked before the stream is opened |
| Within a workspace | **nothing is subdivided**: every session's commands and tools list, stop, exec into and remove every container of the workspace, including the operator's own. The session tag is a label for the UI, not a permission boundary (§6.3) |

A per-workspace daemon would have needed all of this as a filter in front of a service that already has
full authority; here it is the only code that exists.

### 7.7 Resource limits

CPU and memory limits are the one place where rootless containers cannot promise what the client
asks for: cgroup v2 delegation is needed to enforce them without root, and whether the operator's
session has a delegated subtree is a host property. The design therefore: **request** the limits
(cgroup v2, a per-workspace subtree if delegated), **report** in `docker inspect`/`info` whether they
are enforced, and never silently pretend. `--memory` that cannot be enforced is a sentence, not a
lied-about limit — the machines' spec makes the same bargain about KVM versus TCG.

---

## 8. The harness's own surface

### 8.1 Database and paths

```
<db>/container-images/blobs/sha256/<hex>          # content-addressed layers/configs/manifests
<db>/container-images/images/sha256/<hex>.yaml    # the catalogue: one document per image (§4.1)
<db>/container-images/registries.yml              # the registry list with ${VAR} credentials (§8.3)
<db>/container-images/unpacked/sha256/<hex>/      # an image's flattened tree (the overlay's lower)
<db>/docker-admin/client.pem                      # the admin port's client certificate (§6.1)
<db>/runtime/containers/<key>/docker.sock         # the workspace's socket, bound into /run
<db>/runtime/containers/<key>/<id>/               # bundle, config.json, overlay upper/work, logs
<db>/runtime/containers/<key>/<id>/started        # one byte, written just before the container's execve
<ws>/.harness/containers/volumes/<name>/          # durable volumes
```

**`<key>` is not the workspace id**, and the reason is a hard limit rather than tidiness: an
`AF_UNIX` path may be at most `SUN_LEN` bytes (108 including the NUL), and a 36-character uuid under
an operator's database directory overflows it — `bind` answers *"path must be shorter than SUN_LEN"*
and the workspace has **no socket at all**. Measured on the first real deployment: the socket for a
workspace under `…/temp/live-containers/db` was 125 bytes. `<key>` is therefore
`sha256(workspace)[..12]`: 12 hex characters, stable across runs (so a `kill -9` is swept as the same
workspace's next time), filesystem-safe, and short enough to leave room. A database directory that is
*still* too deep is refused with a sentence naming the length and `--database-dir`, before anything is
created, because no amount of retrying would help.

A deployment run from the checkout gets it from the Makefile: `make run` serves the admin port on
**2376** beside the front end's 8383 (`DOCKER_PORT`, which **defers to `RDH_DOCKER_PORT`** so an exported
variable means what it says; `DOCKER_PORT=0` serves no admin surface at all — and naming the front end's
own port is refused by the harness, not by the script). `make system-test` starts the harness with the
feature on and checks both halves of the door: the client certificate the deployment minted is answered
`/_ping` → `OK`, and a client **without** one never gets past the handshake.

The two knobs and the two variables, in one place: `--docker-port` (or the house `RDH_DOCKER_PORT`)
turns the admin surface on and defaults **off**; the admin surface is mutual-TLS on that port and
never plain HTTP, and naming the front-end API's own port is refused at resolution — two doors onto
the same machine, so that exposing one never exposes the other. On the workspace side the harness sets
`DOCKER_HOST=unix:///run/harness-containers.sock` for every command of a container-enabled workspace,
and nothing at all when the switch is off.

### 8.2 API (the harness's own HTTPS API, for the front end)

- `PATCH /api/workspaces/{id}` gains `containers: bool` (and the allow list is its own resource).
- `PATCH /api/workspaces/{id}` carries the allow list as well (`allowed_images`), which is where the
  dialog writes it — the list is a field of the workspace document, not a resource of its own.
- `GET /api/container-images` — the store's catalogue, which is what the dialog's table and the notebook's
  Images list read. **Implemented** with `POST /api/container-images/pull` and
  `DELETE /api/container-images/{digest}`: both are judged as the **workspace** surface, so only a
  workspace the operator marked as an image administrator may use them (§7.4), and the refusal names the
  switch. The deployment-wide door is the admin port (§6.1).
- `GET /api/containers?session_id=` — the workspace's containers, live — with
  `POST /api/containers/{id}/{stop|kill}`, `DELETE /api/containers/{id}` (its volumes only with
  `?volumes=1`) and `GET /api/containers/{id}/logs`, the four a read-and-manage notebook tab needs.
  **No create route**: a container is created by the agent's tool or by a `docker` command inside the
  sandbox, and both go through the same manager — a second creation path in the front end would be a
  second place for the policy to be asked differently. Every one of these is judged with the session's
  workspace, so the tab can do exactly what the workspace may do.
- **Exec** (the Docker API's own two-step handshake, which the workspace socket and the admin port both
  serve): `POST /containers/{id}/exec` creates an instance, `POST /exec/{id}/start` runs it (upgrading the
  connection and streaming, as a `docker` client requires), `GET /exec/{id}/json` reports
  `Running`/`ExitCode`, and `POST /exec/{id}/resize?h=&w=` changes a terminal's size. The policy is asked
  at **both** steps, with the workspace view kept from the create — so a workspace disowned in between is
  refused rather than obeyed.
- `GET /api/container-admin` — how to connect a `docker` client to the deployment: the port, the CA to
  trust, the client pair to present, and the line that sets the context up. `{"enabled": false}` when
  the deployment serves no admin port, rather than a line that could not connect.
- `GET /api/workspaces/{id}/container-socket` — the socket path, the `DOCKER_HOST` a command inside
  the sandbox reaches it by, and whether it is being served (`{"enabled": false}` with the reason when
  the workspace's switch is off): the "here is how you connect a docker client" affordance, in both
  halves.

### 8.3 Front end

*(Implemented in the workspace settings dialog: a **Containers** switch, an **Image administrator**
switch shown only while containers are on, and an **Images tab** listing the store's catalogue as a
**scrollable table** — one row per stored image, ticked or unticked, with its name, tags, digest, size and
platform. The operator asked for exactly that shape: *"a table that list all the images that are already
present and stored in our database of images, the only thing the user need to do is to check/uncheck the
image that is allowed in that workspace, the list is scrollable and the image list is a separated tab"*.
A tick is recorded as the image's **digest** (immutable, and what "this image" means); a rule the table
cannot express is kept as a row of its own rather than dropped; and the switches and the list are sent
only while containers are on, so turning the feature off does not lose the operator's work. The table
reads the harness's own API — `GET /api/container-images`, backed by an `ImageStore` the deployment
holds at `<db>/container-images` — so what is offered is what the store actually contains. The dialog
also carries the two **connection** lines §6.1 asks for: the workspace's own socket and the
`DOCKER_HOST` a command inside its sandbox uses (in the Settings tab, while containers are on), and the
`docker context create …` line for the deployment's admin port with the real port and paths (in the
Images tab) — or, when the deployment serves no admin port, the sentence that says so instead of a line
that could not connect.)*


- **Workspace settings** gains a *Containers* switch next to Desktop/GPU/VMs, and — when on — the
  **image allow list** (add by reference or digest, remove, with the digest shown), the same shape
  the VM feature uses for recipes.
- **The notebook** gains a *Containers* tab beside *Virtual machines* — **and only for a workspace whose
  `containers` switch is on** (the operator: *"containers tab should not appear at all if containers are
  disabled for the workspace"*): a tab whose every action would be refused is worse than no tab, and the
  answer is the operator's own setting, read from the workspace record the page already holds. It is
  **implemented** as two lists of its own, in the shape the machines' tab uses — inner sub-tabs, a toolbar of icon actions **outside** the
  scrolling body, and a list that is the only thing that grows — the session's workspace containers (a
  state dot, the name, the age, then the command and the address it holds on the workspace's network) and
  the harness's image store (the name, its size, then the digest and the platform). The actions belong to
  the **selected** row: Stop and Remove are the two the operator asked for
  (*"the containers are on a scrollable list, outside the list at the top button to stop and remove the
  selected container of the workspace"*), with the log and a refresh beside them, and the prompt names
  what it is about to act on. Two grants shape the **Images** half, because they are the workspace's and
  not the tab's: the **pull box and the Remove button appear only for an image administrator** (the
  operator: *"a button to remove images at the front and inputs to pull images at the front should not
  appear for workspace that are not allowed to pull images or remove them"*) — a workspace without the
  switch gets the sentence that says where the power lives — and an image the workspace is **not allowed
  to run** is listed but dimmed, struck through, unselectable and marked *"not allowed in this
  workspace"*, since the store is the deployment's while the allow list is the workspace's. Both answers
  come from the backend with the listing (`image_admin` and the digests the allow list resolves to), so
  the tab cannot disagree with the policy. It is polled while it is
  on screen, because a container the agent started has to appear without a reload, and it is scoped to
  the session, so the backend judges it as that workspace: a switch that is off and a pull without the
  image-administrator switch are each answered with their own sentence rather than an empty list. Port
  mappings are not shown because nothing maps ports yet (§13.8); the agent's tools remain the way a
  container is *created*.
- **Registries** are a settings-modal surface (like MCP servers): name, URL, `${VAR}` credentials —
  **implemented** as a tab of the deployment's settings modal, over `GET/POST /api/registries` and
  `DELETE /api/registries/{name}`. The list is `<db>/container-images/registries.yml`, beside the
  catalogue it belongs to, and it is read **per pull** rather than cached, so an entry edited here is in
  force for the next pull rather than the next restart. The credentials are the harness's usual
  `${VAR}` **references** to variables of its own process (the providers' `api_key`, a workspace
  variable): the file holds the reference and the listing hands the page back the reference, never the
  value. A registry is matched by **host** — the one the requests actually go to, so one entry for
  `docker.io` covers `registry-1.docker.io` — and a file that cannot be read is a line in the log rather
  than a failed pull: the pull continues anonymously and a private registry answers its own refusal.

### 8.4 Tools for the agent

**Implemented** in `harness-docker-tools`, calling the same policy function in process — and **reachable
by the model** since the deployment registers them and filters them per workspace (the engine applies
the workspace's switches to the list the request carries, so a switch turned on while a session is live
takes effect on its next round). Mirroring the machines' tools (`vm_start`, `vm_status`, `vm_console_*`): `container_images`,
`container_list`, `container_create`, `container_start`, `container_exec`, `container_stop`,
`container_logs`, `container_status`, `container_remove` — `container_list`, `container_stop` and
`container_remove` covering **every** container of the workspace, not just the session's (§6.3) —
`container_exec` taking the command **and** `env` (`NAME=value` pairs that win over the container's own),
`container_create` taking `remove` (Docker's `--rm`: the container goes when its command ends, its volumes
stay) — each
refusing anything outside the workspace, each disappearing when the
workspace's `containers` switch is off (the registry already has this pattern: `--vm` gating), and each
reaching the policy **in process**: a tool call needs no socket, and a sandboxed `docker` command
needs nothing but `DOCKER_HOST` (§6.1).

**An image administrator's session gets four more**, and only it does (§7.4): `image_list` (the whole
store, not the filtered view), `image_pull`, `image_remove` and `image_build` (which runs the **same
engine** `POST /build` runs, in process, from the Dockerfile text the tool was given — that text is the
whole context — after the same policy check, so the tool needs no authority of its own and gains a verb
without gaining a decision). They are a **separate set**, registered by the
deployment only when the session's workspace is an image administrator — not a tool that exists and then
refuses, because a tool that exists only to fail is worse than a tool that is not there. Their handlers
judge the same policy the socket does, so a set registered wrongly is still refused.

**Both sets are registered in the deployment-wide registry and withdrawn per workspace.** The app calls
`add_container_tools()` beside `add_vm_tools()`, and every session's tool list — the one the model is
offered, applied both where the engine is built and on each turn's request — is filtered by the
workspace's own switches: no `containers` means none of the nine, and no `image_admin` means none of the
four. A tool that exists only to fail is worse than a tool that is not there, and registering them once
is what lets an operator turn a switch on while a session is live and have the tool appear on the next
round (the registry is re-read every turn). The resolver is the **hub**: a tool call reads the same
workspace record the dialog writes, so a switch and a tool list cannot disagree.

---

## 9. The lifecycle, end to end

This is the shared vocabulary: *image*, *container*, *volume*, *bundle*, *peer* and *store* mean
exactly what they mean below, and nothing survives in a way that is not listed here.

### 9.1 One-time, at deployment

1. The install script reports what the host offers (user namespaces, cgroup v2, `tun`, unprivileged
   overlayfs) and, on 24.04, installs the AppArmor profile granting `userns,` to our namespace
   helper — the check `install-system-deps.sh` already runs for `harness-sandbox-exec` (§3.6).
2. The harness starts, empties `<db>/runtime` (its existing rule: "cleared once at start-up"), and
   **probes** the container host: namespaces usable, overlay mode, cgroup delegation, runtime present,
   admin port bindable. One log line, the Landlock-ABI habit.
3. Nothing else. No daemon starts, no service is enabled, nothing is set up on the host.

### 9.2 An image: pulled once, used by many

1. **Pull** (admin port only): `docker pull alpine:3.20` → our registry client resolves the platform,
   downloads the config and every layer, writes each blob to
   `<db>/container-images/blobs/sha256/<hex>`, and verifies it against the digest of its bytes
   *before* renaming it into place. The catalogue document is written **last**, atomically. An
   interrupted pull leaves blobs (harmless, and reused by the next attempt, because their names are
   their contents) and never a half-image.
2. **It is then an image, not a container**: no process, no address on the network, no entry in the
   runtime folder. It stays until the operator deletes it — across harness restarts, across workspace
   changes, across everything that kills containers.
3. **Visibility**: the store is global, but a workspace sees an image only if its allow list names it
   (by digest, or by a reference whose rule resolved to one). Pulling is not granting; the allow list
   is (§7.4).
4. **Import, export and build** (§6.6, all three done): an archive from another machine's daemon becomes
   an image in the same store, an image here becomes an archive any `docker load` reads, and a
   **Dockerfile** becomes an image — the legacy `POST /build` with the harness's own engine (the whole
   file, multi-stage included: `FROM`/`RUN`/`COPY`/`ADD`, `COPY --from=<stage|image>` and the metadata
   instructions, the build container's overlay upper committed as one layer; `--target` is the one build
   flag it refuses). All three keep the same verification, the same catalogue
   document and the same allow list. The policy: an image administrator may build, an ordinary workspace
   is refused (§7.4), and the agent's `image_build` goes through the same decision and the same engine.
   **Push** is the same protocol in reverse and is implemented too: every blob is `HEAD`ed, uploaded only
when the registry lacks it, and the manifest goes last — the step that makes the image exist under the
tag — so P5 is complete.
5. **Delete** (`docker rmi`): the document goes first, then every blob no remaining document lists.
   Deleting an image an allow list names leaves the rule in place and refuses the next create with a
   sentence; a running container keeps running (its rootfs is already mounted).

### 9.3 A container: created, run, gone

Everything the harness writes for one container lives in
`<db>/runtime/containers/<workspace>/<container>/` and is deleted on remove, or at the latest by the
next start-up sweep.

1. **Request.** `POST /containers/create` on the workspace socket, or a `container_create` tool call.
   The policy layer resolves the reference to a digest, checks the allow list, checks every mount
   against the workspace root, and refuses the escaping fields (§7.3) with a sentence rather than a
   bare `403`.
2. **Designation** — what we build before anything runs:
   - a **bundle**: the OCI `config.json` generated from the image's config plus our additions;
   - a **rootfs**: overlay, lower = the image's layer blobs (shared, read-only), upper/work = this
     container's own directory — so nothing a container writes touches the image or another container;
   - **volumes**: a named volume is created under `<ws>/.harness/containers/volumes/<name>/` on demand
     (the one place a container writes that outlives it), and a bind source must be inside the
     workspace;
   - a **peer**: a network namespace we create, a tap handed back over `SCM_RIGHTS`, an address leased
     by `harness-vm-network`, a `ctr-<name>` name in the workspace's DNS view, and any port mapping
     reserved in the shared table (a collision with a machine is a refusal, §13.8);
   - a **log sink**: stdout/stderr captured to the container's directory and **capped** at 64 MiB
     (`harness_docker_containers::LOG_CAP`), which is what `docker logs` reads — and what `docker logs -f`
     **follows** (the same reader `attach` uses, sent as a streaming body, ending when the container does).
     The cap is not decoration: it is what makes a container unable to fill the host's disk. The output is
     read by the harness and written to the log up to the cap, with one line in the log saying the rest was
     dropped and a warning to the operator; past it the bytes are still **read and discarded**, so a
     container is never blocked on a full pipe. Measured without it: a container in a write loop (a `while`
     whose `sleep` was missing from its image) wrote **130 GB** in eight hours, and three leaked copies of it
     took the operator's disk from 18 GB free to 100% full.
   The container is now *created*: state, rootfs, address, and **no process**.
3. **Start.** The helper creates the user namespace (identity-mapped to the operator, §7.2), the mount
   and PID namespaces and the cgroup, starts the runtime inside them, and the runtime `pivot_root`s
   into the rootfs and execs the image's entrypoint as root *of its own namespace*. The harness holds a
   **pidfd**, so the container's own exit code is what gets reported — and so a `stop` can never signal
   whatever the number has become since (`ProcessRuntime` opens the pidfd at the spawn and signals and
   waits through it).
4. **Running.** The peer answers on the relay, `ctr-<name>` resolves inside the workspace, logs stream,
   `exec`/`attach`/`logs -f` answer if the operator allows them (§13.2), `stats` reads the cgroup, and `inspect`
   tells the truth about limits that are only advisory (§7.7).
5. **Stop.** `docker stop`, a workspace switch turned off, or the harness's own shutdown sends SIGTERM
   (`STOPSIGNAL` when the image named one — see §6.6), waits the grace period, then SIGKILL — and
   because PID 1 is inside a PID namespace, "kill the
   container" means "kill everything it left behind", exactly as a sandboxed command does. The exit
   code and timestamps are recorded, `docker ps -a` still shows it, and the **peer is released**: the
   address returns to the workspace's pool and the port mapping is freed.
6. **Remove.** `docker rm` (or the start-up sweep) deletes the bundle, the overlay upper/work, the
   config and the logs. Volumes are **not** deleted implicitly: `docker rm -v` removes the named ones
   the container declared, and nothing ever promotes the upper dir into a volume.

### 9.4 Restart and shutdown: nothing survives

Requirement 4 taken literally, in both directions:

- **At shutdown** (a clean stop, a restart, or a crash — the last completed by the next start): stop
  accepting creates, SIGTERM the containers, wait the grace period, SIGKILL the rest, release every
  peer and port mapping, close the admin port and every workspace socket, then delete
  `<db>/runtime/containers` entirely. **Images and volumes are untouched** — they are not in the
  runtime folder, which is the point of the three-lifetime split (§4).
- **At start-up** the same sweep runs *before the first request is served*, so a harness killed with
  `-9` leaves no orphan container, no stale tap and no socket file behind. The front end says what
  happened, as a line rather than ghosts: "3 containers from the previous run were cleaned up".
- **There is deliberately no** "restart this container afterwards", no pause that survives a restart,
  and no compose-like declaration that re-creates containers — open question §13.7 is answered by
  requirement 4 (the containers are ephemeral by design), and the machines' *recipes* idea does not
  carry over to containers.

### 9.5 Scope: what belongs to what

| Thing | Belongs to | Dies with |
|---|---|---|
| Image, its blobs, the catalogue | the deployment (the store) | an explicit delete |
| A workspace's allow list | the workspace | the workspace, or the switch being turned off (which also stops its containers) |
| Container, bundle, overlay, logs, peer | the workspace, tagged with the creating session | the stop/remove, or the shutdown and start-up sweep |
| A named volume | the workspace (inside `<ws>/.harness/containers/volumes/`) | the workspace, or an explicit volume delete — **never** implicitly with the container |
| The workspace socket | the workspace | the harness, or the switch being turned off |

### 9.6 Refusals and messages

| Situation | What happens |
|---|---|
| Harness restart | every container is gone (the sweep below and the start-up one); images and volumes are untouched; the front end says so on the next load rather than showing ghosts |
| Container `--rm` (`remove: true`; the API's `HostConfig.AutoRemove`) | the container removes **itself** when its command ends, so a one-shot run leaves no stopped container behind — its named volumes stay, and the image is untouched |
| Workspace switch turned off | running containers are stopped and removed; the images stay in the store; the allow list is kept |
| Workspace deleted | its volumes are deleted with it; images stay (they are global) |
| Image deleted while a container is allowed to use it | refusal at the next create; running containers keep running (their rootfs is mounted) |
| Registry unreachable at pull | a sentence naming the registry and the HTTP status, not a timeout trace |
| Digest mismatch on a pulled blob | the blob is discarded, nothing is committed, the sentence names the digest |
| `docker run` of an image not on the allow list | refusal naming the image and the workspace |
| `--privileged`, `--network=host`, a device | refusal naming the field and what *is* available |
| `-v /etc:/x` on a workspace socket | refusal naming the path and the workspace: a container sees paths inside its own workspace (`-v ./project:/project`) and its named volumes; the **operator's port** may bind anywhere, whichever workspace the request belongs to |
| The admin port without a client certificate | refusal: the admin surface is mutual-TLS, and the sentence names the certificate the operator needs (§6.1) |
| `DOCKER_HOST` in a workspace whose switch is off | the socket is not bound and the variable is not set; a tool call reports the workspace's switch |
| A container needs more memory than the delegated cgroup allows | it runs, and `inspect` says the limit is not enforced (never a silent lie) |
| A container killed by the OOM killer | the exit code and the kill are in `inspect`, and the sentence names the limit if it was advisory |
| a plain `docker build` (BuildKit) | `/_ping` says `Builder-Version: 2`, so the client's own BuildKit client opens `/grpc`; the harness proxies it and `/session` to the workspace's rootless `buildkitd` and the built image lands in the store (§6.6, `specs/buildkit-support.md` §4). With `--no-buildkit`, `/_ping` says `Builder-Version: 1` — which is what makes buildx pick the `docker-container` driver — and the routes answer `501` saying to turn BuildKit back on |
| a build that asks for host networking (`docker build --network=host`, `RUN --network=host`) | **served by the workspace's sandbox network**: the daemon grants the `network.host` entitlement, and "host" is `buildkitd`'s own RootlessKit slirp namespace — the operator's host loopback is unreachable from such a step (measured) |
| a buildx builder **container** (`buildx_buildkit_…`) | refused at the pull, the inspect and the create with one sentence naming the builder buildx was booting and how to remove it (`docker buildx rm <name>`, or `docker context rm <context>` when it is the context's own builder, whose driver follows `Builder-Version`) — that privileged container is never run (§6.6) |
| `/build` on the admin port or an image administrator's socket | **builds**, in the legacy builder's stream; a failing instruction is a sentence naming its line, a failing `RUN` adds its exit code, and what the engine does not implement is refused by name (§6.6) |
| `/build` on an ordinary workspace's socket | the image-administrator sentence, before the engine is consulted (§7.4) |
| `/build` with a base image that is not in the store | a sentence saying to `docker pull` it: a build never pulls behind the operator's back |
| `/build` whose context has a `.dockerignore` with patterns | refused naming the file and its first pattern, rather than quietly building without it |
| `/build` with `--target` | refused by name: a file may hold several stages (§6.6) and every one of them is built, but selecting a stage that is not the last as the product is the one thing this engine does not do yet (§11.1) |
| `docker load`, `docker search`, `docker image prune` | a **named route** each: `load` is **implemented** (§6.6 — the archive doors), while `search` and `prune` are capabilities this build still lacks and answer a sentence naming what to do instead; an ordinary workspace's socket gets the switch's sentence first |
| `docker save` (`GET /images/get?names=…`, and the older `GET /images/{name}/get`) | **implemented**: the image as an archive every `docker load` reads — allowed for an image the workspace may run, and for anything on the operator's port or an image administrator's socket |
| An archive whose layer was tampered with | refused naming both digests, and the blob it wrote is taken back out of the store |
| An archive entry naming a path outside it | refused naming the entry, before anything is written |
| An archive holding an image for another platform | refused naming the platform and this host, as a pull is |

---

## 10. Testing and verification

**Unit**
- The image store: blob naming by digest, a corrupt blob refused, refs and GC, a re-pull costing
  nothing.
- The reference→digest resolution of allow-list rules, including a moved tag being reported.
- The policy layer: a table of requests (method, path, body) × (workspace, allowed images) →
  allowed/refused, with every refusal's sentence asserted — this is where §6.3 and §7 live.
- The OCI spec generator: entrypoint/cmd/env/workdir/user from an image config, the netns path, the
  dropped capabilities, the volume mounts.

**Integration (no browser, no real registry)**
- A real container from a synthetic two-layer image, started by the manager, running
  `sh -c 'echo ok'`, its logs readable, its exit status propagated.
- A container on `harness-vm-network`: it pings the gateway, resolves `vm-<name>`, and a machine's
  conduit sees its frames — the shape of `tests/vm_network.rs` for commands, for containers.
- Isolation: a container of workspace A cannot resolve or reach a container of workspace B, and B's
  socket cannot list A's containers.
- **Three peers, one workspace**: the container pings a machine, the machine pings the container, and
  a **sandboxed command** `curl`s the container's leased address directly — no port mapping, no host
  loopback (§5) — while all three are refused from a workspace that is not theirs.
- **Exec**: `docker exec` from a sandboxed command inside the container's namespaces, and the
  `container_exec` tool call returning the process's stdout and its exit code.
- **The workspace is the scope, not the session** (§6.3): a second session of the same workspace (and
  a tool call) lists, execs into, stops and removes a container the first session created.
- Volumes: a bind outside the workspace refused; a named volume written by the container readable by
  the workspace's file tools as the operator (§7.2).
- **The two sweeps**: a container created, then a simulated shutdown — nothing left in
  `<db>/runtime/containers`, the peer released, the socket gone; the same asserted for a start-up
  sweep over a runtime tree planted before the manager starts, which is how a `kill -9` is reproduced.
- **The surfaces' boundaries**: the admin port refuses a client without a certificate; the workspace
  socket refuses `POST /images/create`; a tool call and the socket answer identically for the same
  request (one policy function, asserted twice).

**Live (a real `docker` CLI, a real registry)**
- The compatibility matrix of §6.5 driven by the actual `docker` binary against the **admin port**
  (a `docker context` with the client certificate):
  `docker pull alpine`, `docker run --rm alpine echo hi`, `docker ps`, `docker logs`, `docker diff`,
  `docker rmi`,
  then the same verbs against a **workspace** socket, including the refusals (`docker pull`
  → a sentence; `docker run` of a non-allowed image → a sentence).
- A `docker` client **inside a sandboxed command** of a container-enabled workspace, over the bound
  socket, with `DOCKER_HOST` from the managed environment — the end-to-end shape of requirement 8.
- The operator's own `dockerfiles/guestfs.Dockerfile`, built end to end through the admin port with
  `--container-uid-range 65536` (`Successfully tagged docker.io/library/guestfs:1`), then run:
  `docker run --rm guestfs:1 id` answers `uid=1000(local) gid=1000(local) groups=1000(local)`. The same
  pass checks the **harness's own log**, not only the client's exit code: no `could not remove the build
  container`, and no bundle left in `<db>/runtime/containers` afterwards (§11.1).
- The machines and the containers seeing each other on one network, in one probe.

Recorded as one row in `docs/regression-coverage.md` per landed piece, per the house rule, with the
live probe scripts left in `temp/`.

---

## 11. Phasing

| Phase | Contents | Depends on |
|---|---|---|
| **P0 — the store** | `harness-docker-images`: `container-images` blobs + catalogue documents; pull from a registry (admin); list/inspect/tag/rmi; the allow list and its API; no container runs yet | — |
| **P1 — one container** | `harness-docker-containers` + its runtime module: create/start/stop/logs/rm; the runtime-directory layout; volumes confined to the workspace; the fixed userns per container | P0 |
| **P2 — the network** | `harness-docker-network`: one peer per container on `harness-vm-network`, DNS, port mappings, per-workspace isolation | P1 |
| **P3 — the surfaces** | `harness-docker-admin`: the admin Docker API on its own mutual-TLS port, the workspace socket with `DOCKER_HOST` in the managed environment and the §6.3 policy (including `exec`), the shutdown/start-up sweeps, the `docker` CLI compatibility matrix | P1, P2 |
| **P4 — the feature in the product** | the `containers` switch, the image allow list, the Containers tab, `harness-docker-tools`, the registries settings modal | P3 |
| **P5 — build, and the archive doors** | `harness-docker-images::archive` (done): `docker save`/`docker load` in both shapes, the policy for each door and the sweep that clears a killed import. `harness-docker-build` (done): the parser, the **legacy** `POST /build` engine — multi-stage (`FROM … AS`, `COPY --from=<stage|index|image>`, intermediates untagged), `scratch`, `--chown`, remote `ADD <url>`, `ONBUILD`, `HEALTHCHECK`, a content-addressed **cache** (`--no-cache`/`--cache-from`, `build prune`) and `MAINTAINER` — and the `image_build` tool over it. **BuildKit's own client is served too** (done): one rootless `buildkitd` per workspace, `/grpc` and `/session` proxied to it, `Builder-Version: 2`, and the exporter's `moby`→`image` rewrite with the result imported from the daemon's content store, so a plain `docker build -f … .` needs no flags (`specs/buildkit-support.md` §4–§5). **`push`** is done too (the registry client's upload half: `HEAD` each blob, chunked `PATCH` of what is missing, the manifest last). **P5 is complete**; every instruction of Docker's own set is served, and the single flag it still refuses — `--target` — is recorded in §11.1 as the one open build item | P3 |
| **P6 — the conveniences** | `cp`, `search`, idmapped volumes. **The prunes are done** (`image`, `container`, `volume`, and the honest empties for `build`/`networks`), and **`search` stays refused by name on purpose**: it is a registry catalogue browse, and this deployment's images are the operator's allow list. **`/volumes/*` is done** (list, create, inspect, remove, with `force`), **`stats` is done** both one-shot and as the **streamed** sample a second (each carrying `precpu_stats` so a client can show a rate), **`events` is done** as a live per-workspace stream **with Docker's `type`/`event`/`container` filters** (replay stays impossible and says so), and **`attach` is done** for what it is needed for — a plain `docker run` reads the container's own output over the upgrade until the container ends, **`docker run -i`/`-it` is served too** (a pty for a terminal container, a pipe for `-i` without `-t`, the master/pipe held by the manager so `docker logs` keeps working, and the client's bytes pumped into it), with **`logs --follow`** served by the same reader as a streaming body and **`wait`** acknowledging before it answers so the CLI can register it before the start | P4 |

Each phase is independently useful and independently testable: P0 and P1 can land with the admin
surface only, and nothing about requirements 6–10 is compromised by stopping there.

### 11.1 What is still open

Everything the requirements asked for is served; what remains is the list below, in the order it is worth
doing, and each item is a slice with the same discipline as the ones behind it (gated with the workspace
tests and `make system-test`, documented in `specs/`, `docs/testing.md` and `docs/regression-coverage.md`,
committed and pushed on `development`).

| Item | What it needs | Size |
|---|---|---|
| *(done)* **A second container's start no longer stalls the hub** | Found while verifying the mappings live, and fixed in the same round: the reaper's `waitid` held the pidfd table's lock across a blocking wait, so a second container's `spawn` waited for the first container's whole lifetime. The fd is cloned and the lock dropped before the wait; the port mappings are now proven live end-to-end | done |
| *(done)* **Workspace-scoped port mappings (§13.8)** | Served: `-p`/`-P`/`ExposedPorts` parsed, the `(protocol, port)` reservation in the workspace's own table (a duplicate refused naming the holder; another workspace's same number independent), published on the workspace gateway and rewritten statelessly by the relay, `-P` at each declared port's own number, reported in `/containers/{id}/port`, `docker ps`'s `Ports` and `inspect`'s `NetworkSettings.Ports`, released on stop and remove, with a **host IP** and **UDP** refused by name | done |
| *(done)* **`docker cp`** (`/containers/{id}/archive`, GET/PUT/HEAD) | Served for a **running** container (the helper joins the container's own namespaces and works from its root, so an absolute symlink in an image still names something inside the container) and for a **stopped** one (a one-shot helper mounts the overlay the same way a start does, without a network peer or the image's process). `GET` answers a tar named by the basename with Docker's `X-Docker-Container-Path-Stat` header, `HEAD` answers that stat alone, and `PUT` unpacks a tar **inside** the container with the tar crate's own "no `..`" proof; a path that climbs out is refused and the host's files are never named. Both directions are capped (64 MiB) with a sentence, never a filled disk. **Four real bugs fell out of building it and checking it with the real CLI**, all fixed: (1) `stop` signalled the **helper parent**, leaving the container's PID 1 (and its overlay) alive after the record said it stopped — the record now carries the container's own init pid and signals that; (2) a **restart** read the previous run's `started` marker and `init.pid`, so a start could report "running" before the new helper had unshared and `stop` could signal a pid that was no longer the container — both files are cleared before the spawn; (3) the helper's archive wrote to `stdout` without flushing, and `_exit` discarded the `LineWriter`'s buffer, so `docker cp` out of a container failed on a path stat that never arrived; (4) a **restart of any networked container** was refused with *"no reservation … is outstanding"*, because a stop releases the address (§5) and the start attached with it again — a start now re-leases and rewrites the plan the helper reads (the address, its prefix and the MAC live there), and `release`d leases are what `attach` checks | done |
| *(done)* **`dockerfiles/guestfs.Dockerfile` builds with no workaround (§7.2, the operator's requirement)** | **Done, and re-verified end to end.** The range reaches the helper and works: the operator's name is read before the user namespace exists (looked up after the unshare it answered `nobody`, which has no `/etc/subuid` block, so the range could never be mapped), a range wider than the operator's blocks is **refused** rather than silently narrowed, and a container that asks for a non-root user is **honoured when the range covers it** and refused by name when it does not — which is exactly what `useradd -u 1000`, `chown $USER:$USER` and the final `USER $USER` in that Dockerfile need. The build path is the same manager, so a build container gets the range too. What that took: the maps are written by a **parent** (`newuidmap` refuses to map the calling process itself) and the child waits for both before exec; each upper layer is **streamed out of the container's user namespace** (a mode-0700 directory a mapped uid owns is not host-readable); the ranged build **bypasses the step cache**, whose host-side snapshot cannot read those trees; a `USER` **name** resolves against the **image's** `/etc/passwd`/`/etc/group` only, with the host's supplementary groups cleared; and cleanup opens the overlay's `upper` and `work` to **every** permission class, because a directory created by a container user can carry the operator's own *gid* and POSIX then applies the **group** class (the bug that left a bundle behind and broke the next start-up sweep). The host's **`uidmap`** package is installed. **Acceptance measured, twice:** the unchanged Dockerfile built through the harness's admin port with `--container-uid-range 65536` (`Successfully tagged docker.io/library/guestfs:1`), `docker run --rm guestfs:1 id` reported `uid=1000(local) gid=1000(local) groups=1000(local)`, and the build left **no bundle** and **no** `could not remove` line in the harness's own log — no hand-editing, no `--user 0`, no `APT::Sandbox::User` line and no root daemon |
| *(bug fix — found by reading the harness's own log after the acceptance build, not just `docker build`'s exit code)* **a ranged build's container could not be removed, and the next start-up sweep failed with it** | The build said `Successfully built` and the image ran, so the defect hid behind a success: the harness log said *"could not remove the build container: cannot remove '…': Permission denied (os error 13)"*, the bundle stayed on disk, and the **next** harness start could not sweep it either. One permission class was the whole cause: the cleanup helper — which runs as namespace root inside the mapped user namespace, because only that identity may `chmod` a subuid-owned inode — opened only the **`other`** bits of each directory. But a container's gid `0` is mapped to the **operator's own gid**, so apt's directories arrive as `100099:1000`: a subuid owns them while the operator's gid is their **group**, and POSIX applies the class that matches instead of falling through to `other`. The operator was therefore still denied on exactly the mode-0700 `partial` directories the helper had "opened". It now grants owner, group **and** other (`mode \| 0o777`) on every directory of the overlay's `upper` **and** its `work`, and the acceptance build leaves nothing behind. Regression: the live `a_build_layer_is_streamed_inside_its_uid_namespace_and_can_be_removed` runs its container as `1000:0` — the shape that produces `<subuid>:<the operator's gid>` — asserts those host ids and mode 0700, and then deletes the bundle through the **production** removal path; it is **red without the fix** with the production message verbatim, and the unit test asserts all three classes on `upper`, a nested directory and `work` | done |
| **(open)** **`--target <stage>`** | The only build feature of Docker's this engine does not read, and the only open item in this document: `--target` builds a stage that is not the last, and the engine refuses it **by name** rather than building the wrong stage. Everything it needs already exists — stages are built and committed independently and the last one is merely the one that gets the tags — so the work is selecting which stage is the product and tagging that, plus the sentence when the name matches no stage. Nothing else in §6.6 is missing | open |
| *(done)* **remote `ADD <url>`** | Served with Docker's rules, each of them the engine's own sentence when broken: the bytes are written **as they arrive** and *never* unpacked (a gzip body stays a gzip file), the file is `600`, its `mtime` comes from the server's `Last-Modified`, the name is the URL's last non-empty path segment (`ADD http://host/name /dest/` names the file `name`) — a URL whose path names nothing (`http://host`, `http://host/`) is refused rather than invented — and when the destination does not end in `/` the destination *is* the file's name. `--chown` applies exactly as it does to a local copy. Only `http`/`https` are fetched: `ftp://`, `git://` and `file://` are not URLs this build reaches for (a `file://` would read the operator's own disk). The client is a **blocking** reqwest (the same TLS stack the registry client uses), which is what the synchronous build path needs; a **1 GiB** ceiling is a sentence naming the number, checked against the announced length before anything is written and enforced while streaming, and a refused fetch removes the file it had begun — nothing half-written is ever committed. `COPY <url>` is refused naming `ADD`, because Docker's `COPY` has no URL form either | done |
| *(done)* **`ONBUILD`** | Stored in `Config.OnBuild` (so a registry, `docker save` and `docker load` carry it) and **fired** when the image is a build's base: before the child's first instruction, in order, with the child's context for a `COPY`/`ADD` trigger, and **not** inherited by the image the child build produces. The inner instruction is parsed when the trigger is stored — a trigger nobody could run is refused by the build that writes it — and `ONBUILD FROM`/`MAINTAINER`/`ONBUILD` are refused by name. A trigger commits no layer and is recorded in the history as an **empty layer**, so `docker history`'s sizes stay paired with the real layers. `docker commit --change` stores one through the same check | done |
| *(done)* **`HEALTHCHECK`** | A **real runner** in the container manager: the check (from the image, or the client's `--health-cmd`/`--no-healthcheck`) is stored in the record, an interval thread runs it **inside the container** with `--timeout` killing a hung check, and every result is written back to the record — which is what `docker ps`'s `(healthy)`/`(unhealthy)` and `inspect`'s `State.Health` (status, streak, last five runs) read, with a `health_status: healthy\|unhealthy` event on a change. `--start-period` is a grace time, and `--start-interval` is refused by name | done |
| *(done)* **multi-stage** (`FROM … AS`, `COPY --from=`) | Per-stage state in the builder: a file may hold several `FROM`s, each with its own base, filesystem and configuration; `FROM <stage>` builds on a finished stage's image (inheriting what it configured), and `COPY --from=<stage\|index\|image>` reads a stage's tree — with the context's own destination rules, a glob only in the last path component, and refusals by name for an unfinished stage (including the stage the instruction is in) and a name defined **later**. The last stage is the product and the only one tagged; every other finished stage is an **untagged** image in the store, its tree unpacked once for a later `COPY --from` | done |
| *(done)* **a build cache** | Content-addressed per-step keys (the parent key + the instruction's text + what a `COPY`/`ADD` reads: context bytes, or the identity of the image a `COPY --from` names the source of), a store-local cache shared by every build of the deployment, and **deltas** (a tar of what a step wrote plus a whiteout per deleted path) replayed into the stage's overlay on a hit — with `Using cache` in the progress and, for a whole stage whose chain matches, a single layer replayed while its metadata instructions still apply. `--no-cache` neither reads nor writes the index; `--cache-from=<image>` seeds from the stage annotations a built image carries (so an image from another machine can seed this one) and says so when there are none; `docker build prune` drops the entries and reclaims the blobs nothing names | done |
| *(done)* **a streamed `stats`** and **`events` filters** | `GET /containers/{id}/stats` with `stream=true` — the CLI's own default — is one sample a second on the one connection, each carrying the sample before it as `precpu_stats` so a client can compute a **CPU rate**, ending when the container does; `one-shot=true`/`stream=false` is one sample. `/events` applies the client's `filters` — `type` (only `container` exists, and another type yields nothing rather than an error), `event` (Docker's action names, `health_status` matching its states) and `container` (name, id, or id prefix) — and honours `--until` as the stream's deadline. Replay stays impossible **and says so**: a `--since` in the past is refused with a sentence naming why, rather than answering an empty stream that would look like a quiet deployment | done |
| *(done)* **`MAINTAINER`** | Stored as the OCI configuration's own `author` — the single thing Docker's deprecated field has ever done — so a registry, a `docker save` and a `docker load` carry it; the image summary reports it, `ONBUILD MAINTAINER` stays refused (a child build does not run a `MAINTAINER`), and an empty one is a sentence. With it, **every instruction of Docker's own set is served** | done |

**Deliberately not planned**, so that "not implemented" is not mistaken for "forgotten":

- **`docker search`** — a registry catalogue browse, refused by name on purpose: this deployment's images
  are the operator's allow list, and browsing a public catalogue is context the agent does not need
  (§6.2, §11 P6).
- **GPU containers** — closed by the operator's decision: a container takes no devices (§13.4).
- **The container shield** — closed by the operator's decision: a workspace sees exactly what it may act
  on, all or nothing (§13.14).
- **idmapped volumes** — mentioned in P6 as a hardening idea; not planned unless the operator asks.

### 11.2 What the Docker API surface still does not answer

Not planned slices like §11.1's (that list is closed), but the honest residue of the surface: each row was
measured by driving the real `docker` CLI against the admin port, so "not implemented" is a known list
rather than a surprise. Every one of them answers `501` **with a sentence naming the endpoint**.

(`docker diff` was on this list until it was fixed: the handler existed but was routed at
`/containers/{id}/diff` while the CLI asks `/containers/{id}/changes`. It is now served at the client's own
path, with the runtime's mount targets and the no-change case reported correctly — §6.3.)

| Verb | Today | Why, and what it would take |
|---|---|---|
| `docker pause` / `unpause` | **501** | A freeze needs the container's processes stopped (a signal to the namespace's init and a `Paused` status). `docker commit`'s `pause` query is accepted and **ignored** for the same reason, and the code says so |
| `docker rename` | **501** | The name is the container's DNS name on the workspace's network (`ctr-<name>`), the key of its bundle and of its record: renaming means re-announcing it on the relay |
| `docker update` | **501** | Limits are fixed at create — they live in the OCI document and in the cgroup the helper built — so changing them on a live container means rewriting both |
| `docker export` | **501** | A flat tar of a container's rootfs. The image doors (`save`/`load`) are served (§6.2); the container door is not |
| `docker system df` | **501** | The numbers all exist (`GET /info`, `GET /images/json`, the volume list); the endpoint that aggregates them is not routed |
| `docker login` | **501** | Registries and their credentials are the **operator's** file (`<db>/container-images/registries.yml`, §8.1), never a client's session: a pull cannot be re-pointed from a workspace |

**Deliberate sentences**, not gaps — each is a refusal by design and is documented where it bites, listed
once here so the difference from the table above is unmistakable: `docker search` (§11 P6); a **host IP** or
a **UDP** port in a binding (§13.8); a `HEALTHCHECK
--start-interval`; a volume `driver` that is not `local`; volume-list and `ps`-argument filters; a registry
the operator did not declare (§8.1); a buildx **builder container** (the `moby/buildkit:buildx-stable-1`
pull, its inspect and its create — §6.6); a build for another platform; and a
`COPY` that climbs out of the context.

---

## 12. What this costs

Honest sizes, counted in the things we would write rather than in weeks (this repository's unit is a
tested slice, not a sprint):

- **Image store + registry client + pull/push**: the largest *straightforward* piece; no invention,
  but real surface (manifest lists, auth, digest verification, retries, GC). Roughly the size of
  `harness-mcp`'s integration half.
- **Container lifecycle + OCI spec + runtime integration**: medium; `libcontainer` does the kernel
  work, and our part is the spec and the state machine (the machines' `manager.rs` is the template).
- **The Docker API subset**: medium for the verbs, large for **build**; the hijack for
  `run -it`/`exec` is the detail that decides whether a real client is happy.
- **Network integration**: small, because it is the fourth caller of an API that already has three
  (machines, commands, the desktop).
- **Policy layer**: small in code, large in care — it is the security boundary.
- **Product surface (switch, allow list, tab, tools)**: small, and mostly a copy of the VM feature's
  shape.

---

## 13. Open questions for the operator

1. ~~**Build from the workspace socket?**~~ **Answered by the implementation, and it is the switch that
   answers it**: build is a *store* act, so on the workspace surface it needs the workspace's **image
   administrator** switch (§7.4). An ordinary workspace that tries is refused before the engine is
   consulted — *"a workspace cannot build images; an image is built on the admin surface and then
   allowed for the workspace"* — and an image administrator's workspace may build on its own socket and
   through `image_build`, into the same shared store. The operator's own door needs no switch. What
   stays open is only the engine's shape, below.
2. **`exec` — answered, and allowed** (the operator asked for it): `docker exec` works on the
   workspace socket, and `container_exec` is the tool call for it. The argument is that it is strictly
   *weaker* than what the workspace may already do — start its own container from an allowed image and
   run the same command — and the process it starts lives inside that container's namespaces, i.e.
   inside the workspace's confinement; the create-side escape hatches (capabilities, devices, host
   namespaces, outside mounts) are refused for `exec` exactly as for `create` (§7.3), so it grants no
   authority the workspace did not have. `logs` is allowed. **`attach` is allowed too**, with the same
   argument: it is `logs` over a live connection, and what it shows is the output of a container the
   workspace started itself. **Writing to its stdin is allowed for a container created with `-i`/`-t`**
   (the §11.2 row is closed): the helper gives the container a **pty** when its OCI process is a terminal
   and a plain **pipe** for `-i` without `-t`, reports the far end back beside the tap, and the manager
   holds it for the container's lifetime, reads a terminal's master into `<bundle>/log` (so `docker logs`
   keeps working for a tty container) and pumps an attached client's bytes in. A container created
   **without** stdin has nowhere for those bytes to go, and asking anyway is a sentence naming the create
   flag. The one thing that remains a refusal by name is a **stream without the connection upgrade** the
   client performs (an ordinary request cannot be held open for as long as a container runs). A container
   created with a terminal gets the bytes as they are and one without gets Docker's multiplexed framing —
   the same decision `docker logs` makes here, and the one the client reads.
3. ~~**Which runtime dependency is acceptable?**~~ **Answered by the implementation: none — the back end
   is our own helper binary**, `harness-container-exec`, which the manager drives through the `Runtime`
   trait (`ProcessRuntime`): `setns` into the container's namespaces, the operator's uid mapped to `0`
   inside its own user namespace, and the command `exec`'d with no new privileges (§8.1). Nothing is
   vendored and nothing has to be installed on the host — the same habit as building our own QEMU
   instead of depending on the distribution's. The trait keeps the other two answers (a vendored
   `libcontainer`, a probed `crun`) available as one implementation behind it, which is the only reason
   this stays worth asking.
4. ~~**GPU containers.**~~ **Closed by the operator's decision (not needed for now)**: a container takes
   **no** devices. The workspace's `gpu` switch and its class ceiling keep governing **commands and
   machines**, exactly as they did before containers existed, and `Devices`/`--gpus` stay on §7.3's
   never-allowed list with no exception. This is a decision and not a gap: the question would be reopened
   only by the operator asking for it again, and the answer would then be "gate it exactly like the
   machines" (the shape the question already recommended).
5. ~~**Default allow list when the switch is turned on.**~~ **Answered by the implementation, and the
   safe way**: the fields are `#[serde(default)]`, so an absent `containers` is **off** and an absent
   `allowed_images` is **nothing allowed** — a document written before the feature reads as "this
   workspace may run nothing", never as a default set somebody else chose. What may run is ticked by the
   operator in the dialog's Images table (§7.4).
6. ~~**Registry credentials in the database.**~~ **Answered by the implementation**: `${VAR}`
   references, expanded from the harness **process's** environment when a pull runs, so no secret is ever
   stored. They live in `<db>/container-images/registries.yml` (§8.1) — one entry per registry with
   `username`/`password` — and an entry naming neither asks for nothing, which still gets an anonymous
   pull its token through the standard `Bearer` challenge.
7. ~~**Container survival versus the runtime folder.**~~ **Answered by the operator**: containers are
   gone when the harness is restarted — everything is cleaned at start-up *and* at shutdown (§9.4).
   There is no restart-from-image verb and no compose-like declaration; the machines' *recipes* idea
   does not carry over.
8. ~~**Port mappings and the machines' colliding.**~~ **Answered by the operator, and the answer removes
   the collision question**: *"port binding are suppose[d] to be only inside the workspace network, two
   different [workspaces] can bind the same port because workspace[s] are isolated from each other,
   binding [the] same port at the workspace should be detected and errored."* So there is **no host
   publishing for containers at all** — the machines' host ports stay the machines' — and a container's
   mapping is a **workspace-scoped reservation**: a port number plus protocol is unique **within one
   workspace** (a second container asking for it is refused, naming the holder), while the same number in
   another workspace is a different binding because the networks are isolated. **What this build does
   today** is refuse the request by name rather than drop it: `HostConfig.PortBindings`/`ExposedPorts`
   used to be dropped by serde, so `docker run -p 8080:80` created a container that published nothing,
   said nothing and exited 0 — the silent success this API's contract forbids. The workspace-scoped table
   and the relay's rule for it are **implemented**, in the shape chosen for them: the mapping is published
   on the **workspace gateway** — the address every peer already sends DNS and off-subnet traffic to — and
   the relay rewrites the two directions from one shared table, which no packet-level connection tracking
   is needed for. A flow to `<gateway>:<published>` becomes a flow to the holder at the port it listens
   on; a packet from the holder on that port becomes a packet from the gateway, so the client keeps the
   address it dialled. `-P` publishes what the image declares at each port's own number. **TCP only**: a
   UDP datagram can be fragmented and a fragment carries no port to translate, so a UDP mapping is refused
   by name rather than half-served. A **host IP** in a binding is refused by name too: there is no host
   port to name. The interim refusal is gone.
9. ~~**Where a pull gets its images from.**~~ **Answered by the implementation**: the default is Docker
   Hub, and a reference is completed the way the Docker client completes it (`alpine` →
   `docker.io/library/alpine`), with the registry's host taken from the reference itself, so a mirror is
   named by the reference. The registry list is now a **gate** as well as a credential store (§8.1): an
   **empty** `registries.yml` gates nothing — a deployment that pulls only public images declares nothing,
   and a default of "Docker Hub and no other" would have broken working deployments — while a **non-empty**
   one declares which registries this deployment talks to, and anything else is refused **before a socket is
   opened**, naming the host and the file that would allow it. That is the air-gapped answer: declare one
   registry, or declare none and reach whatever resolves. The gate sits in `RegistryClient::pull`/`push`,
   so every door (the tool, the admin API, the front end's page) has it, and a **push** is the same mirror
   image.
10. ~~**The front end's Containers tab.**~~ **Answered by the implementation**: read-only plus two verbs
    — the state, the log of the selected container, and Stop/Remove in a toolbar **outside** the
    scrolling list, acting on the selection (§8.3). There is no create form on purpose: a container is
    created by a tool call or by a `docker` command, which is where its image, command and environment
    are decided. The store's half lives in the workspace dialog as the allow-list table (§7.4), with its
    verbs offered only to an image administrator.
11. ~~**The catalogue's engine.**~~ **Answered by the implementation**: YAML documents per image
    (`<db>/container-images/images/sha256/<hex>.yaml`), written and read by the store itself — the
    harness's own style, hand-inspectable, no second persistence format. The blobs are files either way,
    so this stays reversible.
12. ~~**How the admin port authenticates.**~~ **Answered by the implementation**: mutual TLS with a
    client certificate minted from the harness's own CA (§6.1) — the certificate *is* the
    authorization, nothing is stored and nothing is rotated, and a connection that cannot present one
    never completes a handshake. A bundle for another machine is `make client-cert`, and a bearer token
    is **not** implemented.
13. **Is the `docker` CLI a deployment prerequisite?** Our tool calls need nothing installed, but an
    agent that prefers `docker ps`/`docker run` in its shell needs the CLI *inside the sandbox*
    (`docker.io` from the archive, or a static binary placed in the deployment). Install it as part of
    the feature's documented setup, or declare the tools the only supported path?
14. ~~**May the operator shield a container from the agent?**~~ **Answered by the operator: no shield —
    a workspace sees exactly what it may act on.** *"Workspace should not know about other
    containers/images [it] do[es] not have access to, it makes the agent confuse[d] trying [to] do things
    [it] cannot do, also making the context window with useless information."* So there is no
    visible-but-uncontrollable container: the rule is **all or nothing**, at every door, and it is the rule
    the implementation already follows — a workspace's listing is its own containers and no others
    (another workspace's container is *not found*, never "forbidden"), its image list is the images its
    allow list names and nothing else (not even the fact that others exist), and the tools enter the same
    policy. What this closes is the idea of a *shield flag*: adding one would create exactly the
    confusion above. A container whose image has since left the allow list stays stoppable and removable
    (it is the workspace's own), and only a fresh `exec` into it is refused.
15. ~~**How much Dockerfile?**~~ **Answered, and the set is complete but for one flag.** The engine reads
    Docker's own instruction set — `FROM` (a store image, or `scratch`), `RUN` (shell and exec forms, with
    `WORKDIR` and the accumulated `ENV`/`ARG`), `COPY`/`ADD` (local paths and remote URLs), `ENV`, `ARG`,
    `WORKDIR`, `USER`, `CMD`, `ENTRYPOINT`, `EXPOSE`, `LABEL`, `VOLUME`, `SHELL`, `STOPSIGNAL`, `ONBUILD`,
    `HEALTHCHECK` and `MAINTAINER` — plus `.dockerignore`, multi-stage (`FROM … AS`,
    `COPY --from=<stage|index|image>`), `--chown`, and a content-addressed build **cache** (§6.6). A word
    that is not an instruction is refused **by name and line**, which is the property that matters: a step
    silently dropped builds the wrong image. One flag is left — `--target`, a stage that is not the last —
    and it is §11.1's only open item. `RUN` reaches the network through the container's own (the
    workspace's, §5), and `ARG`-driven secrets must not end up in a layer: the reason the set grew one
    instruction at a time.
