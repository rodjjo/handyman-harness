# BuildKit support — what it takes to serve `docker build`'s default builder

**Status:** **B0–B3 implemented, and option 1 (the Docker API's BuildKit path) implemented** (the
attestation-aware OCI *index* import excepted, and recorded below). §6.6 of
[`feature-sandboxed-containers.md`](feature-sandboxed-containers.md) decided *against* BuildKit for
measured reasons; this spec is the inventory of what would have to be built, configured and
authorised to revisit that decision, and what can be done without revisiting it.

What is live today, as §5 describes: `harness-docker-build::buildkit` supervises **one rootless
`buildkitd` per workspace** (RootlessKit + private `slirp4netns`), `POST /api/workspaces/{id}/buildkit`
starts it for a workspace with the `containers` and `image_admin` switches and answers the
`unix://…/buildkitd.sock` endpoint with the `docker buildx create --driver remote …` line,
`install-system-deps.sh` installs `rootlesskit`, `slirp4netns` and the checksum-verified pinned BuildKit
release, and a Buildx remote build of a Dockerfile with `COPY` and `RUN` was verified end to end
(§5.4). **The store bridge is implemented too** (§5.5): the launcher runs a read-only registry over the
workspace's allowed images beside the daemon and blocks the upstream registries, so `FROM` resolves
from `ImageStore` and an image the store does not hold **fails** instead of being pulled — verified with
a publicly pullable `alpine:3.20` that the bridged daemon refuses. **BuildKit is the deployment's
default build path**: `--buildkit`/`--no-buildkit` (`RDH_BUILDKIT`, `buildkit:`) is on unless turned
off, the Containers tab's Images sub-tab has the start/stop/prune buttons for an image administrator,
and `POST /api/workspaces/{id}/buildkit/prune` is the daemon's cache prune (`buildctl prune`).

Two things that were open are now closed. **Option 1** (the Docker API's own `/grpc` path, §4) is
**implemented**: `/_ping` answers `Builder-Version: 2`, `POST /grpc` proxies the client's HTTP/2
connection to the workspace's rootless `buildkitd`, and `POST /session` bridges the client's own
session server to the daemon's `Control.Session` stream — so a plain `docker build -f … .` with **no
flags and no builder to create** reaches the real BuildKit. The one place the proxy is not a pure
byte pump is the exporter name: buildx's `docker` driver rewrites the exporter to `moby`, which upstream
BuildKit does not have, so the solve is rewritten to `image` and the harness imports the result from the
daemon's content store itself (§4.6). What stays deliberately open is the **attestation-aware OCI
*index*** output import (§5.5/§5.6): a build with provenance/SBOM attestations produces an index and the
host manifest (not the attestation manifests) is what is imported. The other path a plain `docker build`
takes when the daemon cannot answer — buildx's `docker-container` driver, which pulls its own
`moby/buildkit:buildx-stable-1` image and boots a privileged builder container through the Docker API —
is still refused at the **pull**, the builder-container **inspect** and the **create** with the same
sentence, so the client gets the way forward instead of a bare *"no container 'buildx_buildkit_…' is in
this workspace"*.

**Owner surface:** `harness-docker-build` (the engine), `harness-docker-admin` (the Docker API and its
two surfaces), `harness-docker-containers` (the runtime, namespaces, uid range), `harness-docker-images`
(the store, the registry client, the archive doors), `harness-docker-network` (the relay a container is
born on), `harness-docker-tools` (the `image_build` tool), `install-system-deps.sh` (what the host must
have).

**Related:** `specs/feature-sandboxed-containers.md` §3.1 (no daemon), §3.6 (host packages), §5 (the
container's network), §6.6 (the build decision and the client measurement), §7.2 (the uid range),
§7.3 (what is never allowed); `docs/running.md` (the legacy-build instructions); `docs/architecture.md`
(the image store and the manager).

---

## 1. The ask

`docker build` and `docker buildx build` default to **BuildKit** since Docker Engine 23. This
deployment originally served only the **legacy** builder: clients had to be told `DOCKER_BUILDKIT=0`,
and a BuildKit session was refused with a sentence that said so (§6.6). That was a compatibility hole
an operator hit the first time they built anything by hand — and §4 is that hole, closed.

"Add BuildKit support" can mean three different things, and they cost three very different amounts:

1. **Serve the Docker API's BuildKit path** so plain `docker build` works with no flags — this is
   dockerd's shape: an embedded BuildKit daemon behind `/grpc`, plus the container lifecycle buildx
   drives through the Docker API.
2. **Run a real BuildKit daemon and meet it where it is** — `buildctl` and
   `docker buildx create --driver remote` pointed at a rootless `buildkitd` this project provisions.
   No BuildKit protocol work in Rust; the work is packaging, confinement, the store bridge and policy.
3. **Implement the BuildKit-only Dockerfile features in the native engine** (`--target`,
   `RUN --mount=…`, heredocs, build secrets), which is what most users actually miss, without any
   daemon at all.

This document scopes all three. **(2) was built first** and **(3) alongside it**; **(1)** — recorded here
as a policy change rather than a feature — turned out to need no policy change at all once (2) existed,
and is now implemented too (§4): the client's own connection is proxied to the workspace's rootless
daemon, so flag-free `docker build` works without any privileged container.

---

## 2. What exists today (measured, not assumed)

### 2.1 The native engine

- `harness-docker-build` parses Dockerfiles (`dockerfile.rs`: continuations joined verbatim, comments,
  parser directives, both `ENV`/`ARG` forms, per-instruction quoting) and executes them
  (`build.rs`): `FROM` looks the base image up **in the store** (a build never pulls), a container is
  created lazily at the first instruction that needs a filesystem, `RUN` is an `exec` through
  `harness-container-exec` with the same namespaces and confinement as any other join, `COPY`/`ADD`
  write into the overlay upper, the commit tars that upper into one layer with whiteouts and opaque
  markers. There is a content-addressed step cache, multi-stage builds, `COPY --from`, `--chown`,
  remote `ADD`, `ONBUILD`, `HEALTHCHECK` and `MAINTAINER`.
- The single instruction-level gap is recorded in the parent spec: **`--target`**. The engine builds
  multi-stage files whole (`FROM … AS`, `COPY --from`, intermediates untagged); `--target` would stop
  after one named stage, and `POST /build` refuses it today with a sentence saying exactly that.
- The engine is reached two ways: `POST /build` (`harness-docker-admin/src/api/build.rs`) and the
  agent's `image_build` tool (`harness-docker-tools`), which calls the same function in process.

### 2.2 The Docker API surface today

- `/_ping` answers `API-Version: 1.43`, `Docker-Experimental: false`, and **`Builder-Version: 2`** when
  BuildKit is on (the default) — so a plain `docker build` takes the BuildKit path. With
  `--no-buildkit` it answers **`1`**, honestly: the legacy builder, and the BuildKit routes say why.
- `/build` parses the legacy query (`dockerfile`, `t=`, `buildargs`, `q`, `target`, `platform`,
  `pull`, `cachefrom`, `nocache`), refuses what the engine cannot honour (`--target`, another
  platform, `--pull`), spools the context tar into `<store>/incoming/`, and answers the classic JSON
  progress stream. The **BuildKit** `/build?version=2` shape is *not* served: buildx v0.33 does not use
  it, and `docker build` reaches BuildKit through `/grpc` instead (§4).
- `POST /grpc` — the BuildKit control connection — and `POST /session` — the client's own session
  server — are **proxied** to the workspace's rootless `buildkitd` after the same policy check as
  `/build` (`api/build.rs`, `api/buildkit_proxy.rs`, `api/buildkit_session.rs`). With BuildKit turned
  off both answer `501` with a sentence saying to turn it back on — and because `/_ping` then answers
  `Builder-Version: 1`, buildx never takes this path anyway: it falls back to the `docker-container`
  driver, which §4.3 refuses by name without downloading anything.
- Both listeners already serve HTTP/1.1 **and** HTTP/2 **with upgrades**
  (`hyper_util::server::conn::auto::Builder::…serve_connection_with_upgrades` in
  `harness-docker-admin/src/serve.rs`; the workspace socket goes through `axum::serve`, which uses
  the same builder). So the *transport* an h2c session needs exists; the protocol does not.

### 2.3 The client's behaviour, as measured in §6.6

| client | what it sent (header-logging TLS probe, `docker` 29.4.0) |
|---|---|
| `docker version` | `HEAD /_ping`, `GET /v1.43/version` — **both** carry `x-harness-workspace` |
| `DOCKER_BUILDKIT=0 docker build` | `POST /v1.43/build?…`, `Content-Type: application/x-tar`, **with** the header |
| `docker build` / `docker buildx build` | a second `HEAD /_ping` from `Go-http-client/1.1` **without** the header, then `POST /grpc` with `Upgrade: h2c`, then `GET /v1.43/containers/buildx_buildkit_<context>/json` |

The header is measured here because it cannot reach this path — buildx's own client never forwards one —
which is why the deployment stopped reading it: the operator's port always acts in its reserved admin
workspace, and a workspace is reached through its own socket (`feature-sandboxed-containers.md` §6.1).
BuildKit's routes are unaffected: they never carried the header anyway.

Two consequences are recorded there and still hold: **BuildKit's client cannot carry the workspace
header**, and on a workspace socket every workspace looks alike. The resolution is the one the rest of
the API already uses: a socket belongs to exactly one workspace, and on the operator's port a client
that names none gets the deployment's reserved **admin workspace** (`harness-admin`, §6.1) — so a plain
`docker build` on the admin port builds in the admin workspace, and one on a workspace socket builds in
that workspace. No per-build token is needed, and the workspace rule is never guessed.

### 2.4 What this deployment will and will not run

`HostConfig.Privileged` is **refused by name** ("a container in a workspace sandbox runs unprivileged,
with only the capabilities its own user namespace grants"), and the container spec/plan has no devices,
capabilities, security options or host mounts: a container gets a userns, mount/PID/UTS/IPC/net
namespaces of its own, a **fresh `/dev`** and `/proc`, workspace-confined volumes, the workspace's
**tap/relay network**, and — by default now — the operator's whole `/etc/subuid` block as uids
`1..=65536` (§7.2). That model is the biggest constraint on every option below.

---

## 3. What BuildKit actually is

Worth stating plainly, because "support BuildKit" is sometimes read as "parse a few more Dockerfile
lines". BuildKit is:

| piece | what it does | who writes it |
|---|---|---|
| **`buildkitd`** | the daemon: a gRPC API, the LLB solver, the content store, the worker | Go, upstream |
| **LLB** | the protobuf build graph (`solver/pb/ops.proto`) the solver executes | Go, upstream |
| **workers** | OCI (runc/crun) or containerd; rootless variants of each | Go, upstream |
| **snapshotters** | `overlayfs` (kernel ≥ 5.11), `fuse-overlayfs`, `native` | Go, upstream |
| **frontends** | convert a build definition to LLB. `dockerfile.v0` is built in; `gateway.v0` runs **any image** as the frontend — which is what `# syntax=docker/dockerfile:1` selects (`docker/dockerfile`) | Go, upstream, pulled as an image |
| **session** | the channel back to the client for the build context (`filesync`), registry `auth`, `secrets`, `ssh` — the `--local context=.` mechanism | Go, upstream |
| **outputs/caches** | `type=image`, `type=oci`, `type=docker`, `type=local`; cache import/export (`inline`, `registry`, `local`, …) | Go, upstream |

The client half is `buildctl` (gRPC to `buildkitd`), and buildx wraps it. Upstream's own portability
statement is worth quoting up front: *"The `buildkitd` daemon requires the following components to be
installed: runc or crun"*, and for rootless *"RootlessKit needs to be installed"*.

**Conclusion of this section:** there is no "small BuildKit". Option (1) is a daemon-protocol project;
option (2) is an integration project; option (3) is feature work on code we own. The rest of this
document treats them separately.

---

## 4. Option 1 — the Docker API's BuildKit path (dockerd's shape) — **implemented**

This is what makes plain `docker build` keep working with no flags, and it is the only option that
needs **no client-side change**. It was originally recorded as a policy change and not recommended
(§4.5); what follows is what it takes, and — in each subsection — what was actually built. What was
*not* needed is the thing §4.3 feared: no privileged builder container, no builder-container lifecycle
at all, because the daemon is the workspace's own rootless `buildkitd` (§5) and the Docker API only has
to carry the client's connection to it.

### 4.1 `/grpc` — the session transport

Measured with `docker` 29.4.0 and buildx v0.33: buildx's BuildKit client opens `POST /grpc` with
`Upgrade: h2c` and every call — the driver's `ListWorkers` probe, the `Solve` that carries the build and
its frontend inputs, the `Status` stream, `Info`, `DiskUsage`, `Prune` — travels inside that one
connection, as one HTTP/2 request per gRPC method. That is why `/grpc` is the whole control plane, and
why proxying it byte for byte is enough: there is no second `/build?version=2` call to serve (§4.2).

**Built:** `POST /grpc` answers the hijack (`101`) and
hands the hijacked stream to `api/buildkit_proxy.rs`, which performs an HTTP/2 handshake on both sides
— `hyper::client::conn::http2` to the daemon's Unix socket, `hyper::server::conn::http2` to the client
— and forwards every BuildKit gRPC call (`ListWorkers`, `Info`, `Solve`, `Status`, `DiskUsage`,
`Prune`, …). No gRPC service is reimplemented in Rust: the daemon *is* the implementation, and the
proxy is a byte-level forwarder with exactly one rewrite (§4.6).

The client's own session server is `POST /session` (`api/buildkit_session.rs`): the harness opens the
daemon's `Control.Session` bidirectional stream (tonic), forwards the `X-Docker-Expose-Session-*`
headers as gRPC metadata, and pumps the raw `BytesMessage` payload both ways — so `filesync` (the build
context), `auth`, `secrets` and `ssh` are the client's and the daemon's own code, not ours. The
workspace is the one the request resolves to (§2.3): the socket's own, or the admin workspace. In the
measured builds the client **inlined** its context in the `Solve` request and never opened `/session`,
which is why a `COPY` works with that route untouched; the bridge is there for the clients and flags
that do expose services, and because a session that cannot be opened must not be the reason a plain
build fails.

### 4.2 The build itself

`/build` in BuildKit mode carries a *different* query (`version=2`, `frontend`, `session`, `platform`,
`secrets`, `ssh`, `cachefrom`, `cacheto`, `outputs`, `provenance`, …) and the answer is the BuildKit
**status protobuf**, not the legacy JSON stream. None of this had to be written: buildx v0.33 does not
use it, and the LLB is produced inside the build by the Dockerfile frontend image, so nothing
Dockerfile-shaped is parsed by the API. `Solve`/`Status`/`Cancel` are served by the proxied daemon over
`/grpc`.

### 4.3 The builder's container lifecycle — **not needed**

buildx drives the Docker API to run BuildKit itself: it inspects `buildx_buildkit_<name>0`, creates
and starts it, and reaches the daemon inside it through the API. That is what a client falls back to
when the daemon it is talking to does not answer `/grpc`, and buildx's builder wants the very things
§2.4 refuses — a privileged (or `seccomp`/`apparmor`-unconfined) container, device access for
`fuse-overlayfs`, and a writable BuildKit state directory.

**That path is deliberately still refused**, at all three steps (the `moby/buildkit:buildx-stable-1`
pull, the builder-container inspect, and the create), and **the refusal names the builder** buildx was
booting: the container name carries it (`buildx_buildkit_<builder>0`), so the operator is told
`docker buildx rm <name>` — or `docker context rm <context>`, which is the only way to remove a
context's own builder — and that a plain `docker build` needs no
builder on this API. It is not needed for flag-free `docker build`: with `/grpc` and `/session`
served, buildx never falls back, so the privileged container §2.4 withholds is never asked for. The
refusal is what keeps the fallback from being a silent, obscure failure when BuildKit *is* off or its
daemon cannot start.

**Measured — the fallback is chosen from `Builder-Version`, not from a cached preference.** A docker
context pointed at a daemon answering `Builder-Version: 1` gets the `docker-container` driver, and the
*very same context* switches to the `docker` driver (this API's BuildKit path, no builder) as soon as
that daemon answers `2`; nothing is stored on the client, so `docker buildx ls` shows the change
immediately. That is why the operator's first question — *"why is it trying to boot a builder?"* — is
answered by `/_ping` rather than by anything about the builder: `--no-buildkit` (or an older binary) is
the whole cause.

### 4.4 `Builder-Version`

`/_ping` answers `builder-version: 2` when a BuildKit supervisor is enabled, and `1` when the
deployment turned BuildKit off (`--no-buildkit`). This header is where the client learns it may take
the BuildKit path, so it is the switch that must agree with §4.1: it is set from the same
`buildkit_enabled` bit the `/grpc` route consults, and with BuildKit off the route answers `501` with
the sentence saying to turn it back on. buildx reads this header to **choose its driver** (§4.3), which
is the mechanism that makes `1` a graceful degradation rather than a protocol failure: the client never
opens `/grpc` at all, it falls back to the builder container, and that fallback is refused with the
builder's own name in the sentence.

### 4.5 The blocker, resolved

§4.3 collides with `specs/feature-sandboxed-containers.md` §7.3 ("what is never allowed …
`--privileged`, added capabilities, host devices") and with §3.1 (no daemon). The resolution is to
**not run a builder container at all**: the daemon is the workspace's own rootless `buildkitd` under
RootlessKit (§5), which is already the deployment's default build path, and the Docker API carries the
client's connection to it. Option 1 therefore adds no privilege the rest of the design withholds — what
it adds is the transport (§4.1) and the exporter translation (§4.6).

### 4.6 The one rewrite: `moby` is not an exporter

Buildx's **docker driver** knows the daemon it is talking to is Moby (`IsMobyDriver()`), and rewrites
the exporter of `SolveRequest` from `docker`/`image` to a **`moby`** exporter, expecting the *daemon* to
interpret it (dockerd maps it back to `image`). Upstream `buildkitd` has no such exporter and answers
`exporter "moby" could not be found`, so a pure byte pump is not enough.

The proxy rewrites only that one field, at the protobuf **wire level**: the `SolveRequest` message is
read field by field, and its field 13 (`Exporters`) is re-emitted as `{kind: "image"}`. Every other
field — including the nested `pb.Definition` messages with their `map<string, OpMetadata>` — is copied
**byte for byte**, because a partial `prost` decode/re-encode silently drops what the model does not
know (it showed up as `failed to read dockerfile: open Dockerfile: no such file or directory`).

`image` export ignores `dest` and streams to the **session** of the caller, which the harness does not
run, so the result is collected from the daemon instead: after `Solve` the proxy reads
`containerimage.digest` from the `SolveResponse`, pulls the manifest, config and layers out of the
daemon's containerd content store (`Content/Read`), assembles an OCI layout and imports it through
`harness_docker_images::archive` — which is also what puts it in the workspace's `ImageStore`, so a
plain `docker build` produces an image `docker run` can use. A build with **no `-t`** is imported too
(untagged): the `name` attribute is how a tagged build names its image, so the decision to import is the
rewrite itself, not the presence of a tag. A single-platform build comes back as an **index** (buildx
adds attestation manifests by default); the host platform's manifest is selected and the
`unknown/unknown` attestation manifests are skipped.

Two measured details of the answer, both of which cost a build's error message when they are missed.
The answer must be checked for a **non-zero `grpc-status`** before anything is imported, or a failed
build is reported as a store-side complaint about a message that never arrives. And a failed `Solve` is
**trailers-only** — `grpc-status: 2` in the HEADERS frame, no body, no trailer block — so it has to be
handed back with END_STREAM still on the HEADERS: re-emitting it as an empty DATA frame makes the client
print *"server closed the stream without sending trailers"* instead of BuildKit's own
`process "/bin/sh -c …" did not complete successfully: exit code: 1`.

---

## 5. Option 2 — a real rootless `buildkitd`, met where it is (recommended)

Run upstream BuildKit **as its own unprivileged daemon** and let the operator's client talk to it
directly. No BuildKit protocol is reimplemented; the work is provisioning, confinement, the store
bridge, and saying honestly which client invocations are supported.

### 5.1 What the operator gets

Flag-free, which is now the primary path (§4): the harness answers `Builder-Version: 2`, so a plain
`docker build` speaks BuildKit to the workspace's own daemon and needs no builder at all.

```sh
docker build -f dir/somefile.Dockerfile .        # the usual `-f`, no flags, workspace's own daemon
```

With BuildKit off — or for a client that wants to be explicit — the harness also prints the endpoint and
a `buildx` line (see §5.7), and the operator pastes it:

```sh
# once: the harness prints this line, and the operator pastes it
docker buildx create --driver remote --name harness --driver-opt default-load=true \
    unix:///path/printed/by/the/harness/buildkitd.sock

# the same build through the named buildx builder; `--builder` is explicit because this form does not
# consult the Docker API's BuildKit path
docker build --builder harness -f dir/somefile.Dockerfile .
```

`default-load=true` puts the result in the harness store without `--load` on every build; without it the
result stays in the daemon's cache (Docker's own behaviour for a remote builder). `docker buildx use` and
`buildx use --global` select the builder for `docker buildx build` only — not for `docker build`, whose
flag-free form goes through the Docker API's BuildKit path (§4).

`buildx create` documents the remote driver as: *"Uses a remote instance of BuildKit daemon over an
arbitrary connection. With this driver, you manually create and manage instances of buildkit
yourself, and configure buildx to point at it."* The remote driver's client supports Unix socket
endpoints (`unix://…`) as well as TCP ([implementation](https://github.com/docker/buildx/blob/master/driver/remote/driver.go)).
A per-workspace Unix socket with a `0700` parent directory and `0600` socket needs no TCP listener,
certificate distribution or client authentication protocol: only the operator's local uid can open it.
The harness **is** the thing that manages the instance; the client brings its own frontend, session and
progress UI.

### 5.2 Where the daemon runs

Two placements, and the choice matters more than it looks:

- **Per deployment, one daemon.** Cheapest, but shares one cache and content store across workspaces.
  A rootless daemon with `network.host` also builds on the host's network. It cannot answer which
  workspace owns a build without a proxy/auth layer.
- **Per workspace, one rootless daemon (selected).** Each daemon has its own state/cache, its own
  Unix socket and its own rootlesskit user/network namespace. `--net=slirp4netns --disable-host-loopback`
  gives a build a private outbound network without a path to host loopback or another workspace. This
  is **not** the workspace tap: a BuildKit `RUN` can use the Internet through slirp, but cannot reach
  sibling containers or the workspace relay. The limitation is explicit; it is safer than silently
  giving a build the host's network.

**A build that asks for host networking gets exactly that sandbox — measured.** `--network=host`
(a `docker build --network=host`, or a `RUN --network=host`) is a host-network request, and BuildKit
refuses it outright unless the daemon grants the `network.host` *insecure entitlement*:
`granting entitlement network.host is not allowed by build daemon configuration`. The request cannot be
filtered on the way in — the Dockerfile frontend sets `NetMode=HOST` on the LLB op **inside** the
daemon, so nothing the Docker API proxy could rewrite (measured: dropping the entitlement from the
`SolveRequest` changes nothing). The daemon therefore **grants** it
(`insecure-entitlements = ["network.host"]`, written by whoever generates `buildkitd.toml`), and what
that grants is this daemon's own network namespace: the RootlessKit slirp sandbox. Verified from inside
a `--network=host` step on the live deployment: the only interface is `tap0` on the slirp subnet, the
Internet resolves and works, and the **operator's** host loopback is unreachable — both a listener bound
on `127.0.0.1:9999` and this deployment's own admin port (`10.0.2.2:2377`) answered *"Network is
unreachable"*, which is `--disable-host-loopback` doing its job. A default-network step sees the same
`tap0`, so "host" here costs nothing: it is the same namespace, and the store bridge's `FROM` resolution
happens in the daemon, whose own `/etc/hosts` block is untouched. (The one difference is per-container:
a host-mode step does not get BuildKit's injected hosts file, so its own DNS is the sandbox resolver
again rather than the bridge's `127.0.0.1` block.)

**Measured reason not to host BuildKit as a harness container.** B0 used BuildKit v0.33.0 inside a
`harness-container-exec` container. The daemon started and `COPY` worked, but a Dockerfile `RUN` failed
with `runc run failed: no cgroup mount found in mountinfo`. The overlayfs snapshotter also failed there
with `invalid argument`; `native` got as far as `RUN` and hit the missing cgroup mount. The helper's
fresh `/sys` intentionally contains no host cgroup mount, and even a test-only bind mount from inside
that user namespace was refused with `EPERM`. Solving that would require a narrowly delegated cgroup
mount in the helper's confinement contract. It is not silently added here.

**Recommendation: a rootlesskit-managed host process per workspace**, using a private slirp network,
workspace-specific state and the `unix://` endpoint in §5.1. This keeps the worker and cache per
workspace without weakening the container helper's no-host-cgroup boundary. The workspace-relay
network gap is the known trade-off; revisit a harness-container worker only if the cgroup boundary is
redesigned and tested.

### 5.3 Provisioning

- The selected host-process shape needs the upstream BuildKit release binaries (`buildkitd`,
  `buildctl`, `buildkit-runc`) plus `rootlesskit` and `slirp4netns`. `install-system-deps.sh` should
  install `rootlesskit`/`slirp4netns` per distro, download a **pinned, checksummed** BuildKit release
  into a user-owned install directory, and report all three binaries in `--check`. Do not install or
  run a daemon container image for this shape.
- RootlessKit needs exactly what §7.2 now installs by default: `newuidmap`/`newgidmap` (`uidmap`) and
  the operator's `/etc/subuid` and `/etc/subgid` blocks. Each daemon runs under the operator's uid in
  its own user namespace; the rootless worker's root is never host root.
- The release archive includes `buildkit-runc`, so use that pinned runtime alongside `buildkitd`;
  do not silently substitute a system `runc` with a different version.

### 5.4 B0 — the rootless worker spike (measured)

**Host process: pass.** With BuildKit v0.33.0's release binaries, this command ran a rootless daemon
under RootlessKit's private slirp network, using the default process sandbox and overlayfs snapshotter:

```sh
rootlesskit --net=slirp4netns --disable-host-loopback --copy-up=/etc \
  --state-dir=<scratch>/rootlesskit \
  buildkitd --root=<scratch>/root --addr=unix://<scratch>/buildkitd.sock \
    --rootless --oci-worker-rootless --oci-worker-snapshotter=overlayfs
```

`buildctl` built `FROM scratch`, copied a shell and its libraries from the context, executed
`RUN echo run-ok > /run-marker && test -s /run-marker`, and exported `type=oci`. This passed both
with `--net=host` and with the selected `slirp4netns` mode; the latter is what keeps a build away from
host loopback and workspace peers. No `--oci-worker-no-process-sandbox` was needed.

**Harness-managed container: not viable with today's helper.** Running the same daemon inside a
`harness-container-exec` user/mount/PID/network namespace started and handled `COPY`, but a `RUN`
failed with `runc run failed: no cgroup mount found in mountinfo`. The overlayfs snapshotter first
failed with `invalid argument`; the `native` snapshotter got as far as the `RUN` and exposed the
cgroup requirement. A test-only attempt to bind the host's cgroup2 mount into the helper's rootfs was
refused with `EPERM`. This is a measured limitation of the current container confinement, not a
missing BuildKit flag. Exposing delegated cgroups is a separate security design and is not smuggled
into this change.

**B0 decision:** use a RootlessKit-managed host process **per workspace**, with its own state, Unix
socket and slirp network (§5.2). It has the host cgroup mount RootlessKit/runc need, but no host
network/loopback access; it does not join the workspace's tap. `dockerfile.v0`'s built-in frontend
worked without a frontend pull for the scratch spike. `# syntax=...` and `FROM` registry resolution
are §5.5's store bridge, which now runs in the same namespaces.

### 5.5 The store bridge — **implemented**

BuildKit keeps **its own** content store and image metadata; our store is
`<db>/container-images` with content-addressed blobs and one catalogue document per image
(`ImageStore`). Both directions now exist:

- **In: `harness_docker_images::RegistryServer`**, a read-only Docker Registry HTTP API V2 view of the
  store, filtered to one workspace's allow list. It answers `GET`/`HEAD` for `/v2/`,
  `/v2/<repo>/manifests/<tag|digest>` and `/v2/<repo>/blobs/<digest>`; the manifest is rebuilt from the
  stored configuration and layers and hashed, so `Docker-Content-Digest` always describes the bytes
  served; blobs are reachable only through an allowed image **in that repository**; absent and
  disallowed are the same `404`; and the allow list is re-resolved per request.
- **The launcher, `harness-buildkit-launcher`**, runs inside the workspace's RootlessKit namespaces
  instead of `buildkitd` being RootlessKit's child. It binds the registry on that namespace's
  `127.0.0.1` (an ephemeral port, so nothing is published), writes `buildkitd.toml` with a **mirror for
  every registry the store can serve** plus `http = true` for the loopback mirror, and then supervises
  `buildkitd` (it is PID 1 in the namespace, so it forwards `SIGTERM`/`SIGINT`/`SIGHUP`).
- **A miss is decided by a switch, not by the daemon's mood.** The store is the mirror, so it is always
  the first source; what happens when it does not hold what a build asked for is
  `--buildkit-pull-through` (**on** by default), which leaves `/etc/hosts` alone and lets BuildKit fall
  through to the registries the operator configured — through the workspace's own slirp sandbox, so the
  build still cannot reach the host's loopback or a sibling. With `--no-buildkit-pull-through` the store
  is the only source, and the fail-closed block below is what makes that true.
- **Fail-closed is the launcher's `/etc/hosts` rewrite**, written only when a build may **not** pull what
  the store lacks. A mirror is a *preference* in BuildKit: its
  resolver appends the original registry after the configured mirrors in every case, so a 404 from the
  mirror still tries the upstream. The launcher therefore points every mirrored registry (and Docker
  Hub's `registry-1.docker.io`/`index.docker.io`/`auth.docker.io` aliases) at `127.0.0.1` in
  `/etc/hosts`, which makes the fallback a failed connection instead of a pull. The entry is
  **replaced, never written through**: RootlessKit's `--copy-up=/etc` leaves `/etc/hosts` a symlink to
  the operator's own file, so the launcher removes the symlink and writes a regular file, and it
  refuses to run at all unless `ROOTLESSKIT_STATE_DIR` is set and `/etc` is a tmpfs.
- **Out:** `--load` (or `--output type=oci,docker`, dest) lands the result through the existing archive
  doors (`import_archive`, `POST /images/load`), so a built image is an image like any other. For the
  Docker API's own BuildKit path (§4.6) the harness collects the export itself: it reads
  `containerimage.digest` from the `SolveResponse`, walks the daemon's containerd content store,
  assembles an OCI layout and imports it through the same archive door — so a plain `docker build`
  lands in the store too. The export comes back as an **index** (buildx adds provenance/SBOM
  attestation manifests by default); the host platform's manifest is selected and the
  `unknown/unknown` attestation manifests are skipped, which is the attestation-aware case and is
  still open (§5.6).

**Measured, not assumed.** The live test builds `FROM harness/stored:1` — an image seeded into the
store by the test itself — with a `RUN` that executes, and then builds `FROM alpine:3.20`: a real,
publicly pullable image the store does not hold. The test runs the supervisor with pull-through **off**,
which is what makes the bridged daemon **refuse** it (`docker.io/library/alpine:3.20: not found`) instead
of pulling; with the default (on) the same build fetches it and proceeds. Verified live with an **empty
store**: `docker build -f dockerfiles/guestfs.Dockerfile .` resolved `ubuntu:22.04` from upstream
(`#2 DONE 1.2s`, at a digest the store had never held) and ran its `RUN` steps.

What pull-through costs, stated plainly: the store stops being a **boundary** for base images and becomes
a **first-source mirror**, so a build's `FROM` may name anything the configured registries serve — the
per-workspace allow list then governs *running* what the store holds, not what a build may fetch. The
image a build fetched lives in that daemon's cache, not in the harness store, so `docker images` does not
list it and the operator never vetted those bytes. `--no-buildkit-pull-through` restores the boundary.

**The reserved admin workspace carries the wildcard (`*`).** Narrowing "which images may a build use"
to the operator's per-image grants is right for a workspace socket and wrong for the operator's own port,
where `docker pull X` followed by `docker build FROM X` should be the whole workflow: the reserved
workspace is given the `*` rule, which `AllowList::resolve` expands against the catalogue on every
request (its `AllowedImage::digest` is `None`), so an image pulled a moment ago is already allowed
without restarting the daemon. Measured: with the daemon already running, `docker pull busybox:1.36`
then a build `FROM busybox:1.36` succeeds; a workspace socket's explicit digest list is untouched, and
for it the store bridge still answers `not found` for anything not granted. Absent and disallowed stay
the **same 404** — the bridge does not reveal what the store holds — which is why the client's sentence
is BuildKit's own `not found` and not "allow it first".

The message the operator sees is BuildKit's own (`… not found`), because the build runs in BuildKit's
client rather than through the harness's API, so the harness cannot rewrite it; `docs/running.md`
carries the sentence that matters — pull the image and allow it for the workspace first, exactly as the
legacy engine asks.

**Still a build that pulls, in one place.** The Dockerfile frontend is built in for `dockerfile.v0`, so
an ordinary build pulls nothing at all; a `# syntax=docker/dockerfile:1` frontend image is a different
image source, and it is not in the store's mirror set unless it has been pulled into the store. The
deployment decides that by pulling the frontend like any other image.

### 5.6 Cache, outputs and everything else BuildKit brings

- **Cache** lives in the daemon. `buildctl prune`/`--keep-storage` (or a route that prunes the
  daemon's store) becomes the BuildKit counterpart of this project's `build prune`, and the
  per-workspace placement of §5.2 keeps one workspace's cache from being another's.
- **Multi-platform** works only if the worker has emulators (`binfmt`/QEMU) — a host prerequisite this
  project can check and report, not install silently.
- **Attestations/SBOM/provenance** come for free from a real BuildKit; the output import in §5.5 must
  not drop them (an OCI index with attestation manifests is more than the single-image importer may
  handle today — an explicit test item).

### 5.7 Discovery, credentials and policy

- The remote endpoint is a **workspace-local Unix socket**, not a TCP listener. It lives below that
  workspace's private BuildKit state directory (`0700`); the socket is `0600`. `buildctl` and the
  buildx remote driver use `unix:///…/buildkitd.sock`, so no CA, client key or new exposed port is
  needed. This is local-user security, not a remote multi-user service: only the operator account
  running the harness can connect.
- **Policy:** creating or revealing the endpoint is a `Build` store action. It requires the workspace's
  existing `image_admin` permission and `containers: true`; an ordinary workspace never gets a socket
  merely by guessing its path. The per-workspace process, state directory and registry filter ensure
  one workspace's BuildKit cache and images are not another's.
- **A discoverability route** is implemented as `POST /api/workspaces/{id}/buildkit` (and `DELETE` to
  stop the daemon, keeping its cache): it checks the workspace's `containers` and `image_admin`
  switches **before** starting a process, then answers
  `{enabled, endpoint, socket, buildx_create_command, buildctl_command, docker_build_command, state_dir,
  log, network}`. `docker_build_command` is the flag-free one (`docker build -f … .`), since the Docker
  API's BuildKit path (§4) is what a plain `docker build` now uses. The
  **UI button** is in the Containers tab's Images sub-tab, shown only to an image administrator: it
  starts the builder and prints the commands, stops the daemon (keeping the cache) and prunes the cache.
  The route is refused with a sentence when the deployment turned BuildKit off (`--no-buildkit`).
- The daemon process itself runs as the operator uid inside RootlessKit's user namespace and network
  namespace, not inside the harness container. It can read host files that the operator can read, so
  only trusted image administrators may use its control socket. Its build workers remain rootless and
  isolated; `--disable-host-loopback` prevents them from reaching the host's loopback services.

---

## 6. Option 3 — native feature parity (the interim, no daemon)

Most of what people ask for when they ask for BuildKit is a short list of Dockerfile features and
quality-of-life items. All of them are implementable in the engine this project already has, and each
is an independent slice:

| feature | what it needs |
|---|---|
| **`--target <stage>`** (the one refusal §11.1 of the parent spec still records) | the parser already knows stages; the engine must build only up to the named one and tag that stage's result |
| **`RUN --mount=type=cache`** | a per-workspace cache directory (like the volumes root) mounted at the requested target inside the step's container; `id`/`target`/`sharing` options |
| **`RUN --mount=type=tmpfs`** | a tmpfs mount inside the step's mount namespace (the helper already assembles `/dev/shm`, `/tmp`) |
| **`RUN --mount=type=bind`** (from the context or another stage) | the bind must resolve to a directory of the build context (`COPY --from` already walks another stage's tree) |
| **`--secret id=…` / `--mount=type=secret`** | a file mounted for one `RUN` from a value the client passed (`/build`'s `secrets` query, or a store file), never written into a layer |
| **`--ssh`** | a forwarded agent socket for one `RUN`; the helper can bind a socket into the step's namespace |
| **heredocs (`RUN <<EOF`)** | parser work only; the engine already runs shell-form `RUN` |
| **inline cache metadata** (`BUILDKIT_INLINE_CACHE=1`) | export the step cache into the built image's config so `--cache-from` can re-import it; the step cache exists already |

What this option does **not** give: the `# syntax=` lab features implemented by a Dockerfile frontend
image (new instructions the parser does not know), multi-platform builds, BuildKit's concurrent LLB
solver and its cache semantics, and attestations. Those are exactly the reasons to eventually do
option 2.

---

## 7. Work items by crate

| crate | item | options |
|---|---|---|
| `install-system-deps.sh` | `uidmap`, `rootlesskit`, `slirp4netns`; install pinned `buildkitd`/`buildctl`/`buildkit-runc` binaries with a verified checksum; `--check` reports all | 2 |
| `harness-docker-build` | `RootlessBuildKitSupervisor`: per-workspace RootlessKit/slirp process, private state/cache, Unix socket, readiness/stop/reap | 2 |
| `harness-docker-build` (launcher) | start a store-filtered, read-only registry sibling and `buildkitd` in the same RootlessKit netns; intercept stored registry hosts and prove there is no upstream fallback | 2 **(done)** |
| `harness-docker-images` | `RegistryServer`: the read-only V2 view (manifest synthesis and hashing, blobs, HEAD/GET, the workspace's visibility rule) | 2 **(done)** |
| `harness-docker-images` | import `--load` Docker archive (existing door) and OCI index/attestation-aware `type=oci` output | 2 |
| `harness-httpd` | `POST /api/workspaces/{id}/buildkit` (ensure/status) prints `buildx create --driver remote --driver-opt default-load=true unix://…` and a `docker build --builder harness-<ws> -f …` example; check `image_admin` before starting or disclosing the socket | 2 |
| `harness-docker-containers` | no cgroup/mount changes for B1: the helper-container worker failed the B0 `RUN` probe, and that boundary remains intact | 2 |
| `harness-docker-admin` | `Builder-Version: 2` when enabled, `/grpc` HTTP/2 proxy, `/session` bridge to `Control.Session`, wire-level `moby`→`image` exporter rewrite + OCI import from the daemon's content store, `moby/buildkit` pull/builder-container refusal | 1 **(done)** |
| `harness-docker-build` | `--target`, `RUN --mount`, secrets/ssh mounts, heredocs, inline cache | 3 |
| `harness-config` | `--buildkit` switch (+ env/config); off by default, with the pinned daemon version and state/cache limit | 2 |
| `docs/running.md`, `docs/architecture.md`, `specs/feature-sandboxed-containers.md` | document remote builder command, local socket policy, slirp network limitation, and implemented support | all |

---

## 8. What must be decided before any code

**Answered by B0/B1/B2, and the answers are the implementation:** the daemon is **per workspace**
(§5.2), it is a rootless host process under RootlessKit rather than a harness container (§5.4), and the
store is the daemon's first source, with `--buildkit-pull-through` (**on** by default) deciding whether a
miss falls through to the operator's configured registries or is refused by the fail-closed
`/etc/hosts` block (§5.5). What is still a decision:

1. **~~Is option 1 (plain `docker build`) in scope at all~~ — answered: it is, and it needed no
   privileged container** (§4). The builder container §4.5 feared is only what buildx does when the
   daemon does not serve BuildKit; serving it means the fallback is never taken, and the refusal now
   names the builder and the flag-free `docker build` instead of the legacy engine.
2. **The attestation-aware OCI index**: `type=oci` output with attestation manifests is more than the
   current single-image importer handles; is that in scope, or is `type=docker` the supported
   exporter?
---

## 9. Phases

| phase | what lands | acceptance |
|---|---|---|
| **B0 — spike (complete; §5.4)** | measured host-rootless BuildKit v0.33.0 with slirp + overlayfs + a real `RUN`; measured the helper-container cgroup failure | result recorded in §5.4; the product follows the host-rootless path rather than silently weakening the helper |
| **B1 — a daemon the operator can use (complete)** | pinned BuildKit binaries (`install-system-deps.sh` + `--check`), one RootlessKit/slirp daemon per workspace, local Unix socket, endpoint discovery and policy checks | `buildctl` and `docker buildx --driver remote` build a scratch Dockerfile containing COPY and RUN; socket is `0600` under a `0700` directory; no TCP listener exists; `RUN` has slirp outbound network but cannot reach the host loopback or workspace peers |
| **B2 — the store is the source of truth (complete for images)** | the `RegistryServer` over `ImageStore`, the launcher that runs it in the workspace's namespace with mirrors written from the store, and the `/etc/hosts` block that makes the upstream fallback a failed connection; output through the existing archive doors | `FROM <image in the store>` builds **with its `RUN` executed**; a publicly pullable image the store does not hold is **refused** rather than pulled (measured with `alpine:3.20`); the allow list is snapshotted at start and an edit stops the daemon; restart preserves store/cache consistency. Open: the attestation-aware OCI *index* import |
| **B3 — cache, policy and polish (complete)** | per-workspace cache prune/GC, multi-platform reporting (emulators present/absent), the UI button for the endpoint, docs | two workspaces cannot see each other's socket/cache; a workspace without `image_admin` gets the existing sentence; docs explain the slirp/workspace-network difference and how to configure the remote builder. Landed: `--buildkit`/`--no-buildkit` (default **on**), `POST /api/workspaces/{id}/buildkit/prune` (`buildctl prune`, with `?keep_storage=`), and the Containers tab's start/stop/prune buttons |
| **B4 — the native parity items** (§6) | `--target` first, then the `RUN --mount` family, secrets/ssh, heredocs | each is its own verified slice with tests, exactly like the engine's existing instructions; they work with **no** daemon and remain the answer on a host where B0 said no |
| **B5 — optional: the Docker API path** (§4) | only if the privileged-builder decision is taken | plain `docker build` works; the policy change is written down in §7.3 of the parent spec, not smuggled in |

B4 is deliberately independent of B1–B3: it is useful on its own and it is the only phase with no new
host dependency.

---

## 10. Limits to state in the UI and the docs

- A BuildKit daemon's gRPC API is powerful — upstream's own warning is that executor containers can
  call it — so it listens only on a workspace-local Unix socket (`0600`), never TCP. The parent
  directory is `0700`; the API does not reveal it to a workspace without `image_admin`.
- Rootless BuildKit's `network.host` is the RootlessKit namespace. In this selected shape that means
  **slirp4netns**, not the workspace tap: builds may use outbound Internet, but cannot reach the host's
  loopback or sibling workspace containers. This is an intentional difference from the native engine
  and must be visible in the UI/docs.
- Files a mapped container uid writes belong to the operator's **subuid** range (§7.2) — the same
  caveat the native engine already documents, and BuildKit's own cache will hold many of them.
- Two caches now exist (the engine's step cache and BuildKit's content store) and they are not
  interchangeable; `build prune` and the daemon's prune are different verbs.
- `--load` (or the `default-load=true` the printed create line carries) is how a buildx build reaches
  `docker images`; without it the result stays in the daemon's store, which is Docker's behaviour and
  must be documented rather than papered over.
- The engine's refusals (a build never pulls, `--privileged` cannot be requested, etc.) still apply to
  the Docker API path; a BuildKit build reached through option 1 would have to respect them or the
  exception has to be explicit.

---

## 11. Open questions

1. ~~Does the rootless OCI worker run inside a `harness-container-exec` container?~~ **Answered, no**
   (§5.4): it starts and copies but cannot `RUN` without a cgroup mount. The host-rootless process is
   what ships.
2. ~~Is a read-only registry over `ImageStore` acceptable as a durable surface?~~ **Answered, yes**,
   with the narrow shape in §5.5: loopback only, inside the workspace's namespace, `GET`/`HEAD` only,
   allow-list-filtered per request, and every registry it mirrors blocked upstream. An operator cannot
   point a client at it because it is never bound outside its namespace.
3. What does buildx's docker-container/docker driver actually require of a Docker API server (the
   measured `GET /containers/buildx_buildkit_<name>0/json` is the first of them)? This is the
   measurement that would decide option 1, which remains out of scope.
4. What is the smallest honest thing to print in `/_ping` while a BuildKit builder exists but the
   Docker-API BuildKit path does not answer?

---

## 12. What this document does not authorize

Nothing here changes `specs/feature-sandboxed-containers.md` §3.1, §6.6, §7.3 or the policy that
`HostConfig.Privileged`, capabilities, host devices and host network are refused. Option 1 in
particular **cannot** be built without amending §7.3, and this document does not amend it — it records
what that amendment would buy and cost. Option 1 is implemented (§4) **without** that amendment: the
BuildKit client is proxied to the workspace's own rootless `buildkitd`, so nothing here weakens §7.3,
and the only refusal left on the build path is the privileged *builder container* buildx boots when the
daemon does not advertise BuildKit at all.
