# handyman-harness

> **Vibe coded, end to end.** This project was built entirely from prompts by an AI
> agent — mostly on local models, including `qwen-flash-next 125B A6B`, `qwen3.8 27B`
> and others. No developer's hand touched the source code. The software is heavily
> tested and will be maintained and modernized as better local models become
> available.

A **self-hosted agent workspace** that runs on your machine. Point it at any
OpenAI-compatible model, and the agent gets a real computer to work with: a sandboxed
shell, files, virtual machines, a virtual desktop, containers, background jobs, goals,
skills and MCP tools — all through a local React UI served over HTTPS.

There is no cloud control plane and no telemetry. The server is the deployment; the
browser is only a client. Data stays in the deployment's database directory, and the UI
assets are fully local (no CDN).

![handyman-harness running with a live session, the file tree and the machine/skills panels](docs/preview.png)

*A running deployment: a session in the centre, the workspace file tree on the right, and
the Files / Virtual machines / Skills panels.*

## What you get

- **A private agent workspace** — multiple workspaces and sessions, an event-sourced
  transcript, streaming replies, token/context metering, automatic context compaction,
  and turns that keep running when the browser page is closed.
- **A real shell and real files, safely** — one-shot and persistent shells, background
  jobs, `read`/`write`/`edit`/`glob`/`grep`, and image/vision preparation, all bounded by
  the workspace's path policy, the sandbox's empty home and Landlock.
- **Voice input** — hold the microphone button beside Send, and the harness forwards the
  recording to the whisper.cpp server configured in **Settings → Transcriber**, putting
  the text in the composer without storing the audio. The feature can be disabled there.
- **Virtual machines** — QEMU machines with a media library, installers, disks, recipes,
  a console (scrollback and rendered terminal), a screen, GPU access, and their own
  network with DHCP, DNS and NTP. No TAP and no host interface are involved.
- **A virtual desktop** — an in-process X server with an RFB/noVNC viewer, plus the
  agent's screen tools: capture, pointer, mouse and keyboard.
- **Containers** — a rootless Docker API per workspace, an image store, registry
  credentials, BuildKit builds, and an optional mutual-TLS admin port for your own
  `docker` client.
- **Long-running work** — autonomous goals, a task list, background jobs, skills,
  an MCP bridge for external tool servers, `web_fetch`, and human-in-the-loop questions.
- **A local UI** — eight themes, multi-session navigation, file/image viewers and
  desktop/console panes. The React build is embedded in the server; nothing is loaded
  from a CDN.

## How it runs

```text
browser ── HTTPS ──> handyman-harness (embedded UI + agent loop)
                              │
                              ├── OpenAI-compatible model provider
                              └── local tools in the session's workspace
```

The server is **TLS-only** and binds `127.0.0.1` by default. The agent talks to an
OpenAI-compatible endpoint — a local model server, or a remote provider you configure.
Every tool call runs locally inside the session's workspace, under that workspace's
policy. An optional **full-access** mode is available for workspaces that must run as
your own user; see [SECURITY.md](SECURITY.md).

## System requirements

The supported environment is **Ubuntu 22.04 LTS or Ubuntu 24.04 LTS on x86_64**. This
deployment runs **Ubuntu 22.04.5 LTS**, and CI runs **Ubuntu 24.04 LTS** — use one of
those for the tested path. The installer also recognizes apt, dnf and pacman hosts, but
other distributions are not validated. The sandbox relies on Linux namespaces and
Landlock, so there is **no Windows or macOS target**.

| | |
|---|---|
| OS / architecture | Ubuntu 22.04 LTS or 24.04 LTS, **x86_64** |
| Virtualization | `/dev/kvm` for x86_64 machines; other guest architectures use TCG |
| Memory | 8 GB or more recommended; VM and container workloads need more |
| Disk | allow at least 10 GB free for the build and bundled tools; VM/container images are extra |
| Rust | **1.88+** (edition 2024) |
| Node.js | **18+** with `npm` |
| Host packages | C compiler, `cmake`, `pkg-config`, the fontconfig / freetype2 / libxkbcommon development packages, QEMU, `swtpm`, `uidmap`, fonts and the X keyboard database — the installer handles these |

Check the host before installing:

```sh
. /etc/os-release && echo "$PRETTY_NAME"   # expect Ubuntu 22.04.x or 24.04.x LTS
uname -m                                   # expect x86_64
test -r /dev/kvm && test -w /dev/kvm && echo "KVM ready"
```

The installer handles the distribution packages and the host setup for the sandbox
network:

```sh
./install-system-deps.sh --check   # report what is missing; changes nothing
./install-system-deps.sh           # install for apt, dnf or pacman
```

`--minimal` skips the VM, container and display groups.
`scripts/sandbox-network.sh --check` reports whether this host can provide
`/dev/net/tun` and unprivileged user namespaces; the installer runs it where it can. See
[docs/running.md](docs/running.md#prerequisites) for the package-by-package detail.

## Build and run from source

The frontend is embedded into the server at compile time, so build it first:

```sh
make build-frontend     # installs the npm dependencies and writes frontend/build
make build              # compile the Rust workspace
make run                # https://127.0.0.1:8383
```

`make run` mints the TLS pair on the first run and starts the server on
`https://127.0.0.1:8383`. Your browser will warn until you trust the deployment's CA
(`temp/harness-db/tls/ca.pem`); that is expected on a fresh install. The full flag and
configuration reference is in [docs/running.md](docs/running.md).

### First run

Open `https://127.0.0.1:8383`, trust the CA once, and configure a provider and model in
the UI's **Settings → Providers / Models** (or in `models-settings.yml` in the database
directory). API keys and registry credentials are written as `${ENV_VAR}` references,
not as literals. The default database and configuration live under `temp/`:

- `temp/harness-db/` — sessions, workspaces, model settings, TLS pair
- `temp/config.yml` — optional server config (read-only; written by you)

Everything resolves as **command-line flag → `RDH_*` environment variable →
`config.yml` → default**. `handyman-harness --help` lists the flags.

### Run the binary directly

The harness refuses to start without a certificate, so mint one once:

```sh
cargo run --bin handyman-cert
cargo run --bin handyman-harness -- --ip 127.0.0.1 --port 8080
```

## Install from a release tarball

The release tarball is self-contained: it ships the server, the built frontend, QEMU,
BuildKit and their license texts, and needs no Rust or npm on the target machine.

```sh
tar xzf handyman-harness-<version>-<arch>.tar.gz -C ~
~/handyman-harness/bin/install-system-deps.sh   # no sudo to run; it uses sudo where needed
handyman                                        # https://127.0.0.1:8385
```

The deployed folder can be moved or renamed as a unit; `database/` inside it is the
deployment's state. Upgrades replace the programs and leave `database/` alone. See
[packaging/README.md](packaging/README.md) for the layout, the installer's runtime mode,
the container admin port and the upgrade path.

## Documentation

| Document | What is there |
|---|---|
| [docs/overview.md](docs/overview.md) | Feature-to-crate map, startup/tool registration, repository layout |
| [docs/running.md](docs/running.md) | Full build, configuration, flags, deployment, TLS and upgrades |
| [docs/architecture.md](docs/architecture.md) | How the workspace, orchestrator, server and frontend fit together |
| [docs/testing.md](docs/testing.md) | Rust, frontend and end-to-end test commands |
| [docs/regression-coverage.md](docs/regression-coverage.md) | The committed-test map and browser-only residuals |
| [docs/README.md](docs/README.md) | Documentation index |

## Security

This harness runs model-generated commands and offers an optional full-access mode.
Read [SECURITY.md](SECURITY.md) before exposing it to untrusted input or to another
machine.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build, test, and pull-request guidance.

## Third-party licenses

The project is MIT. The release tarball also carries **QEMU** (GPL-2.0-only),
**BuildKit** (Apache-2.0), and the vendored **yserver** core (MIT). Their license texts
ship in the tarball's `LICENSES/` directory; the same files are kept in
[licenses/](licenses/), with the inventory in
[licenses/README.md](licenses/README.md). Rust and npm dependencies are pinned in
`Cargo.lock` and `frontend/package-lock.json` and carry their own licenses.

## License

MIT. See [LICENSE](LICENSE) for the full text.
