# Feature spec — Full access (a workspace that runs as the operator)

**Status:** **proposal.** Nothing here is implemented; every claim about today's behaviour is measured
against the code as it is (`harness-sandbox-exec`, `harness-bash-tools`, `harness-core`,
`harness-httpd`).
**Decision:** a workspace gains a **`full_access`** switch — `"disabled"` (the default) or `"enabled"` —
configured from the workspace settings dialog as a **combobox**. `Disabled` is today's harness, byte for
byte. `Enabled` runs that workspace's sessions **as the operator's own user on the host**: no wrapper, no
Landlock, no namespaces, the host's network, the host's desktop, the host's environment; and the surfaces
that only exist *because* the sandbox exists — machines, containers, the virtual screen — are off,
together with every tool call that reaches them, the notebook tabs that show them, and the conversation
header's desktop button (replaced by a `Danger - full access mode` label, §5.2).
**Platform:** Linux, like the sandbox it disables.
**Owner surface:** `harness-database` (the field), `harness-httpd` (the API, the switch's semantics and
the side effects), `harness-core` (the per-workspace tool filter and the runtime wiring),
`harness-bash-tools` (the command path: one-shot, background and persistent), `harness-sandbox` (the
"no sandbox" shape), `frontend` (`WorkspaceSettingsModal.jsx`, the combobox and the badge).
**Related:** `specs/new-feature-fs-redirection.md` (the sandbox this turns off),
`specs/qemu-vms-specs.md` (machines), `specs/feature-sandboxed-containers.md` (containers),
`specs/harness-display.md` (the screen), `specs/works-gpu-access-specs.md` (the switch pattern this
follows).
**Answer to "how difficult":** **small to medium.** The switch is a workspace field with the same
plumbing the desktop/VM/container switches already have; the command path already funnels through one
function (`wrap_command_with`), so "no sandbox" is one branch; and the surfaces to disable are already
gated per workspace by `filter_workspace_tool_definitions`. The care is all in *not disturbing the
sandboxed path* and in saying loudly, everywhere, what an enabled workspace means.

---

## 0. The decision

### 0.1 What full access is

One sentence: **the agent is the operator.** A command in a full-access workspace runs with the
operator's uid, the operator's environment, the operator's network and the operator's desktop, and no
harness code stands between it and the machine. Nothing is *added* to make that true — things are
**removed**: the wrapper, the ruleset, the namespaces, the private `/dev` and `/proc`, the empty home,
the sanitized environment, the tap, the session screen, and the debug/VM/container surfaces that were
only meaningful inside the sandbox.

It is for the work that genuinely needs the operator's own machine: a toolchain that lives in their
home, their `ssh-agent`, `docker` against the real daemon, a package manager, a GUI program on the real
display — the things the sandbox deliberately takes away and the reason an operator would ask for this.

### 0.2 What it is not

* **Not a middle ground.** There is no "some namespaces off": every layer of the sandbox comes off
  together, because a partially-unconfined command is a new sandbox to design, document and test — and
  the operator asked for two ends, not a dial. (See §9 for the rejected alternatives.)
* **Not a per-command or per-session flag.** It is a property of the **workspace**, like `desktop`,
  `vm` and `containers`: the operator decides what that workspace *is*, and the answer must not depend
  on which turn is running or which button the model pressed.
* **Not the default, and it can never become one.** Absent means disabled, for new workspaces and for
  files written before the field existed.

### 0.3 The rule in one line

> A sandboxed workspace is the harness's machine; a full-access workspace is the operator's.

---

## 1. The switch

### 1.1 The field

`Workspace` (`internal_libs/harness-database/src/lib.rs`) gains:

```yaml
full_access: disabled        # or `enabled`; absent reads as `disabled`
```

* **Stored as the two words**, not a boolean, because the dialog is a combobox with two *values* and the
  operator reads them in the file — the same shape `visibility` (`listing`/`archived`) and
  `desktop_geometry` already use. A boolean is accepted on the wire for symmetry with the other
  switches (`true` → `enabled`, `false` → `disabled`), and the record always stores the word: one
  spelling on disk, two accepted from a caller.
* **Absent means `disabled`**, with no "upgrade must not take something away" argument to weigh (unlike
  `desktop`): no workspace has ever been unconfined, so reading an old file as disabled is exactly what
  it had.
* An unreadable value is **refused by name** (`"enabled"`, `"disabled"`) rather than guessed — a typo
  that silently disabled the sandbox is the one failure mode this feature cannot have; a typo that
  silently *enabled* it is worse.

### 1.2 The two values

| value | meaning |
|---|---|
| `disabled` (default) | Today's harness, unchanged: the wrapper, the workspace network, the session screen, the switches of `specs/works-gpu-access-specs.md`, `specs/qemu-vms-specs.md` and `specs/feature-sandboxed-containers.md` all behave exactly as they do now |
| `enabled` | Every command of every session in this workspace runs as the operator on the host; machines, containers, the virtual screen, and every tool call that reaches them are off (§2, §3) |

### 1.3 The contradictions, and how they are handled

`full_access: enabled` and `desktop` / `gpu` / `vm` / `containers` / `image_admin` **cannot both be
meaningful** — a virtual screen, a sandboxed machine, a sandboxed container and a bound GPU class all
exist inside the sandbox that full access removes. Two rules, both explicit:

1. **Enabling full access forces the others off for that workspace**: every session's effective
   `desktop`, `gpu`, `vm`, `containers` and `image_admin` read as `false` while `full_access` is
   `enabled`, whatever the stored values say. The tool filter, the desktop start, the machine tools and
   the container socket all read the *effective* value (§7), so there is exactly one place to get this
   wrong.
2. **A PATCH that would turn one of them on is refused** (409) with a sentence naming the conflict —
   `"'proj' has full access: a workspace that runs as you cannot also have machines (or containers, or a
   screen, or GPU classes) — turn full access off first"`. The stored values are **not** rewritten:
   turning full access off brings back the configuration the operator had, which is what "off" should
   mean.

   The alternative — silently clearing the other switches — hides a setting the operator chose, and the
   alternative — silently ignoring the contradiction — offers a switch that does nothing. A refusal is
   the only one of the three that cannot be misunderstood.

### 1.4 The reserved admin workspace

`full_access` is **refused** on the reserved `harness-admin` workspace (the operator's `docker` door,
`specs/feature-sandboxed-containers.md` §6.1). It is not a session's workspace: it exists so the
operator's own `docker` client has somewhere to act, and its containers must keep working exactly as
they do now. The workspace API answers the refusal with that reason.

---

## 2. What `enabled` changes, layer by layer

Every row below is a thing the sandbox does today that a full-access command does not get. The seam is
the function that reads the switch.

| layer | today (sandboxed) | with full access | seam |
|---|---|---|---|
| the wrapper | `harness-sandbox-exec` is the program that is spawned, with `--workspace`, `--read`, `--isolate`, the session directories, the device grants, the display guard and the program after `--` | **no wrapper**: the program is spawned directly (`Command::new(program)`) | `wrap_command_with` (`harness-sandbox/src/exec.rs`), called only by `harness-bash-tools` |
| Landlock | a ruleset is applied before `exec`: the workspace writable, the policy's read roots, the blocks | **none is applied** — there is no Landlock-enabled process on the path | `harness-sandbox/src/landlock.rs`, reached only through the wrapper |
| namespaces | user, mount, PID, network, UTS and IPC namespaces; a fresh `/dev` and `/proc`; a private `/tmp` and `/dev/shm`; `/run` hidden; an empty home | **none**: the command is in the host's namespaces, shares its `/dev`, `/proc`, `/run`, `/tmp` and home | the wrapper's `--isolate`/`--unshare-net` |
| the network | a tap inside the command's netns, an address on the workspace's `10.177.0.0/16`, the relay as gateway, DNS and NAT | **the host's network stack**: the host's interfaces, routes, resolver and loopback; the workspace relay is not involved | `BashRuntime::with_vm_network` / `VmNetGuard` (`harness-bash-tools/src/lib.rs`) |
| the environment | `build_shell_env_from`: `SYSTEM_*`, the session's `DISPLAY`/`XAUTHORITY`, the workspace's own variables, no operator variable | the **harness process's own environment**, verbatim, plus the workspace's variables and the `SYSTEM_*` reporting | `build_shell_env_from` (`harness-bash-tools/src/lib.rs`) |
| the desktop | the session's own X server (`harness-display`) is started and the command is aimed at it; the display guard keeps `connect()` on that screen; the conversation header carries the **Desktop** button | **no session screen**: `DISPLAY`/`XAUTHORITY` are whatever the harness process has, i.e. the operator's own desktop — and the header button is **replaced by the danger label** (§5.2) | the display resolver and `with_display`, `ConversationPanel.jsx` |
| GPU | the class mechanism binds `/dev/dri/renderD*`, `/dev/nvidia*`, `/dev/kfd` into the private `/dev` (`specs/works-gpu-access-specs.md`) | the host's `/dev` is simply there; the `gpu` switch is ignored | `with_gpu_classes` / `gpu::candidate_devices` |
| machines, images, recipes | `vm_start` etc. run a QEMU on the workspace network; the catalog tools list what exists; the notebook draws a **Virtual machines** tab | **off**: no `vm_*` tool is offered, the VM API routes refuse (§4), and **the tab is not drawn at all** (§5.2) | `harness_qemu::VM_TOOL_NAMES`, `filter_workspace_tool_definitions`, `Notebook.jsx` |
| containers | `container_*` reach the workspace's Docker socket; `image_*` reach the store; the notebook draws a **Containers** tab | **off**: no container tool is offered, no socket is built, the container routes refuse, and **the tab is not drawn at all** (§5.2) | `harness_docker_tools::TOOL_NAMES`/`IMAGE_TOOL_NAMES`, `with_container_socket`, `Notebook.jsx` |
| the file tools | in-process `PathPolicy` checks: the built-in home rule, the operator's blocks, the allow list | the **sandbox-derived** policy is lifted; the operator's own `path-restrictions.yml` entries stay in force (§2.8) | `harness-filesystem-tools`, `policy_snapshot` |
| the boot check | `vmnet::check_workspace_network()` refuses to start a host that cannot make a tap, because every command joins the workspace network | unchanged (§2.11) | `harness-core::create`, `harness-bash-tools::vmnet` |

### 2.1 The command path

`BashRuntime` and `PtyRuntime` already carry a per-call `SandboxProfile`; with the switch on, the profile
is not built and not wrapped. Concretely:

* one-shot `bash`: `run_in_subshell_with` spawns the program directly, with the host environment and the
  workspace as the working directory;
* background jobs (`harness-jobs`): the **same** — the job is the same process tree, so it must not be a
  second implementation (this is the mistake the background-job network fix already made once, and the
  reason this spec states it as a rule);
* the persistent shell (`bash_session`): the **same** — it is one long-lived command, not a third
  modality.

The consequence to write down: a full-access command can read and write **anything the operator can**,
including every other workspace's files and the harness's own database (`<db>/tls/key.pem`, the session
transcripts, the provider keys). It can also reach the harness's own API on `127.0.0.1`. That is not a
bug in the switch; it is what "runs as the operator" means, and §6 says it in the operator's words.

### 2.2 The network

No tap, no lease, no `10.177.0.0/16`, no relay, no `vm-<name>` name resolution for commands. The
workspace network still exists as a deployment feature for containers and machines — which a full-access
workspace does not have (§1.3) — so nothing about the relay's own spec changes. Two consequences worth
stating:

* a full-access command reaches the host's LAN and services, which is the point;
* it does **not** reach another workspace's peers by name or address — those exist only inside the relay,
  and it is no longer on that wire.

### 2.3 The environment

`build_shell_env_from`'s sanitizing exists because a command's environment is a capability: `HOME`,
`DISPLAY`, `SSH_AUTH_SOCK`, `DOCKER_HOST`, `AWS_*` and friends. Full access hands the operator's own
environment over deliberately. What is **kept**:

* the harness's `SYSTEM_*` values, which are its own reporting (session, workspace, engine) and are
  reserved names the workspace's variables may not shadow;
* the workspace's own variables (`Workspace::env`), exactly as today, with `DOCKER_HOST` still set from
  the harness and never from an ambient variable — a workspace variable is the operator's decision, an
  ambient one is not.

### 2.4 The desktop

The session's screen is not started for a full-access workspace: there is nothing to be in front of,
because the commands are on the real desktop. The screen tools (`screen_capture`, `vm_pointer`,
`vm_mouse`, `vm_keyboard`) are filtered out, `/api/desktop` answers a refusal, and the desktop's
side-effects — the session's `runtime/{tmp,shm}` — are not created for it. In the conversation header
the **Desktop button is replaced by the danger label** (§5.2): the operator must not be offered a
control for a screen that does not exist, and the place it used to occupy is exactly where the mode
belongs.

`DISPLAY` is inherited from the harness process. An operator who runs the harness from their graphical
session therefore gives the agent their desktop, which is exactly what this mode is for and exactly what
§6 must say out loud.

### 2.5 GPU

Nothing to grant: the host's `/dev` is the host's `/dev`. The `gpu` switch is ignored (the settings
dialog shows it disabled with that note rather than pretending it matters), and the `/api/gpu` status
answers that the workspace has full access, which is a bigger answer than any class list.

### 2.6 Machines, images, recipes

* Every machine tool is gone — all sixteen of `VM_TOOL_NAMES` (`specs/qemu-vms-specs.md` §7): the four
  display tools (`vm_screenshot`, `vm_pointer`, `vm_mouse`, `vm_keyboard`), the three console tools
  (`vm_console_read`, `vm_console_write`, `vm_console_send`), the six machine ones (`vm_list`,
  `vm_status`, `vm_start`, `vm_stop`, `vm_create`, `vm_disk_create`) **and** the three catalog tools
  (`vm_image_list`, `vm_recipe_list`, `vm_recipe_show`) — the catalog included, because a list that
  exists to build a machine has nothing to build here.
* `/api/vms*`, `/api/vm-images*`, `/api/vm-recipes*` answer **409** with the sentence from §1.3 for a
  full-access workspace (`403` is wrong: this is a conflict with a setting, not a missing credential).
* Definitions already on disk are **left alone** (the workspace's file is not rewritten): they simply
  cannot start. Turning full access off brings them back.
* The notebook's **Virtual machines tab is not drawn at all** (§5.2) — the same "not offered" rule the
  containers tab already follows, rather than a tab whose every action would be refused.
* Enabling full access **stops** that workspace's running machines, through the same path the workspace
  teardown uses, and the confirmation (§5.3) says so.

### 2.7 Containers

* `container_*` (nine) and `image_*` (four) are filtered out; `image_admin` is forced false.
* The session's container socket is not built: `with_container_socket` is given a resolver that returns
  `None` for this workspace, so `DOCKER_HOST` is not set on a command (and the ambient `DOCKER_HOST`,
  which is never passed to a command today, stays outside).
* The container API routes and the BuildKit build path refuse the same way as the VM routes, and the
  workspace's BuildKit daemon is stopped when the switch is enabled (the side-effect path
  `configure_workspace` already uses when `containers`/`image_admin` turn off).
* The notebook's **Containers tab is not drawn at all** (§5.2).

### 2.8 Landlock, the virtual filesystem, and the file tools

For **commands**, Landlock is not applied at all — it is applied by the wrapper, and there is no wrapper.
That removes, together: the workspace-as-the-only-writable-place rule, the read-only picture of the host,
the hidden homes, the private `/tmp` and `/dev/shm`, the hidden `/run`, and the display guard.

The **file tools** (`read`, `write`, `edit`, `glob`, `grep`, `read_image`, `str_replace_editor`) are a
different mechanism: they run in-process and consult `PathPolicy` themselves; Landlock was never their
enforcement. They are not disabled by this switch — an agent that cannot read a file with `read` but can
with `bash` is worse than one that can do both — so for a full-access workspace:

* the **sandbox-derived** parts of the policy are lifted: `private_homes` reads as `false` (the homes
  rule exists because a *sandboxed* command must not see a person's documents), and the operator's
  `allow_list_only` is left as written;
* the operator's own `path-restrictions.yml` **stays in force** for the file tools: it is an explicit
  rule the operator wrote, not a property of the sandbox, and silently ignoring a file called
  *path restrictions* would be the worst kind of surprise. An operator who wants no restriction at all
  empties that file — and an operator who needs a boundary they can trust does not enable full access
  (a `bash` call walks around the file tools' policy in one step).
* **read-before-write stays**: it is the agent's own discipline (an edit must follow a read so the model
  is not editing blind), not a boundary, and full access does not make blind edits a good idea.

### 2.9 Namespaces and PIDs

None: the command is in the host's PID namespace, so it appears in `ps`, can see the harness's own
processes, and can signal any process the operator may signal (`kill`, `pkill` — including the harness
itself). The spec states it because "no PID namespace" is not only about `/proc`: it is also the end of
the isolation guarantee that a command cannot reach the harness's process tree.

### 2.10 Both modalities, one rule

One-shot command, background job and persistent shell all get the same treatment, from the same read of
the switch. The tests in §8 pin all three, because the failure this rule prevents — a second code path
that quietly keeps the sandbox (or quietly drops it) — has already happened once in this codebase.

### 2.11 The boot check stays

`vmnet::check_workspace_network()` (the fail-fast tick added when the workspace network became the only
mode) **keeps running**: a harness that can be asked to run a **sandboxed** command must be able to
provide the network, and a new workspace is sandboxed by default. A host without a tap therefore still
refuses to start, even if every workspace it currently has is full access.

That is deliberate and it is a limitation: a deployment that wants *full-access workspaces only* on a
host with no `/dev/net/tun` cannot start. Making that work needs a deployment-level ceiling
(`--sandbox on|off`, the shape `--gpu-classes none` already has) so the boot check knows the sandbox can
never be needed — listed in §9 as a follow-up rather than smuggled into this change.

### 2.12 The tool list, and the prompt

The mode reaches the **request**, not only the runtime. A full-access workspace is offered none of the
screen, machine, container or image tools (`§2.4`–`§2.7`), and the system prompt's tool section is built
for the tools the session is *offered*: a line naming a tool the request does not carry is an instruction
to call something that is not there. (The same rule already applied to a workspace whose
`desktop`/`vm`/`containers`/`image_admin` switches are off — the mode is one more reason to apply it.)

The prompt also **names the mode**. One paragraph, placed straight after the operator's own prompt and
**not switchable off by it** (it is a fact about the session, not a preference), says that the workspace
runs as the operator, what is no longer fenced — a path outside the workspace is not refused, a
destructive command is not stopped, a mistyped path is a real path, the processes are the operator's —
and the caution that follows: check a path before writing to it, prefer the narrowest command that
answers the question, keep changes inside the session workspace unless asked otherwise, and never delete
or overwrite anything that has not been read. It is the same fact the operator reads as
`Danger - full access mode` in the conversation header (`§5.2`).

---

## 3. What does not change

* **The sandboxed path, entirely.** With the switch `disabled` — every workspace today, and every
  workspace that does not name the field — the wrapper, the argv, the network join, the session screen,
  the GPU binds and the containers behave **byte for byte** as they do now. The spec requires a test that
  compares the built argv for a sandboxed workspace with the argv before this change (§8), because "we
  did not touch the sandbox" must be a fact the gate checks, not a promise.
* **The per-deployment pieces**: the relay and its isolation, the QEMU manager, the image store, the
  container manager and its BuildKit, the TLS pair, the boot checks. A full-access workspace has them
  switched off for itself; nothing about them changes for anybody else.
* **The tools that were never sandboxed**: skills, MCP servers, `web_search`/`web_fetch`, the todo/goal
  tools, the job tools, the harness's own file tools (except as §2.8 says), and the collaboration
  surfaces. This switch is about the sandbox, not about the tool registry.
* **The operator's other switches**: `desktop`, `gpu`, `vm`, `containers`, `image_admin` and
  `allowed_images` keep their storage, their API and their meaning; full access simply wins while it is
  on, and gives them back when it is off.
* **The rest of the notebook and the header**: the Files and Skills tabs, the session title and path,
  the connection state and the composer are all exactly as they are — the only surfaces that disappear
  are the two the sandbox owned and the one button that opened its screen.

---

## 4. The API

| route | change |
|---|---|
| `GET /api/workspaces` | each workspace carries `full_access` (`"disabled"`/`"enabled"`), like the other switches |
| `PATCH /api/workspaces/{id}` | accepts `full_access: "enabled" \| "disabled" \| true \| false`; refuses an unknown word by name; refuses (409) turning `desktop`/`gpu`/`vm`/`containers`/`image_admin` **on** while full access is enabled, and refuses full access on the reserved admin workspace |
| `GET /api/session?…` (the snapshot the conversation uses) | carries `full_access` for the session's workspace, so the badge needs no second read (`containersEnabledForSession` is the pattern already in the front end) |
| `/api/desktop*`, `/api/vms*`, `/api/vm-images*`, `/api/vm-recipes*`, `/api/containers*`, `/api/images*` | answer the §1.3 refusal sentence for a full-access workspace (409), rather than half-working |
| `/api/gpu` | reports `full_access` and no classes; the class list is not consulted |

`configure_workspace` (`harness-httpd/src/hub.rs`) already takes ten positional arguments; the spec asks
for **one settings struct** in its place as part of this change, because an eleventh positional
`Option<bool>` is how the next person passes `vm` where `containers` was meant.

---

## 5. The front end

### 5.1 The combobox

In the workspace settings dialog (`WorkspaceSettingsModal.jsx` → `WorkspaceGeneralSettings.jsx`), beside
the desktop/GPU/VM/container switches:

```
Full access   [ Disabled ▾ ]     the agent runs as you, on this machine: no sandbox, no virtual
                                 screen, no machines and no containers
```

* two options, exactly the two stored values: **Disabled** (the default, and what every existing
  workspace shows) and **Enabled**;
* it is a **combobox** rather than a checkbox because the field is a word with two values, and because a
  third value ("ask me later", a deployment ceiling, a subset of layers) must be addable without
  redesigning the control;
* while `Enabled`, the other switches of the dialog render **disabled**, with the note that full access
  supersedes them, and the effective state is what the API reports.

### 5.2 The surfaces that are not drawn, and the label that replaces one of them

A full-access workspace has no machines, no containers and no virtual screen (§1.3), and the front end
must not *offer* what cannot happen — a control whose every action is refused is worse than no control
(the rule the containers tab already follows: *"containers tab should not appear at all if containers are
disabled for the workspace"*). Three consequences, all read from the same `full_access` value the
sidebar already holds:

| surface | today | with full access |
|---|---|---|
| the notebook's **Virtual machines** tab (`Notebook.jsx`, the `vms` entry of `TABS`) | always drawn; a workspace without the `vm` switch gets the panel's own "not available" explanation | **not drawn** — the tab is filtered out, like the containers one |
| the notebook's **Containers** tab (`Notebook.jsx`, `needsContainers`) | drawn when the workspace's `containers` switch is on | **not drawn**: the gate must read the workspace's **effective** switch, and full access makes it false (`containersEnabledForSession` reads the stored value today — it is the helper that changes) |
| the conversation header's **Desktop** button (`ConversationPanel.jsx`) | a small button that starts or opens this session's screen, with its state in the tooltip | **replaced by a non-interactive label** reading, exactly: `Danger - full access mode` |

The replacement label is the point of this section:

* **exactly that string**, `Danger - full access mode`, defined once in the front end
  (`DANGER_FULL_ACCESS_LABEL`) and pinned by a test — the operator asked for the words, and a label that
  drifts is a label nobody recognizes;
* it occupies the **same place in the header** the Desktop button did (before the connection state), so
  the eye that looked for the screen finds the mode instead;
* it is **not a button**: no `onClick`, no `aria-label` pretending to be a control, no `DesktopModal` is
  mounted for that workspace (`startDesktop`/`loadDesktop` are not called either — the label must not be
  a control in disguise);
* it carries the danger/warning styling of the panel (the same tone as a destructive action), and its
  `title` says the one-line version of §6: *"this workspace runs commands as you, on this machine: no
  sandbox, no virtual screen, no machines, no containers"*;
* the **other notebook tabs are untouched** — Files and Skills stay, because they are the session's own
  work and had nothing to do with the sandbox.

It is a label rather than a badge because of where it sits: the header is where the operator looks before
typing, and *"Danger - full access mode"* is what they must read there. The sidebar chip below is the
workspace-level answer to the same question.

### 5.3 The badge

An enabled workspace is marked in the workspace list as well, with a short "Full access" chip (the same
shape as the container/VM affordances), because the sidebar is where an operator scans for the workspace
they are about to open. The conversation-level marker is the header label of §5.2; together they are what
remains after the confirmation is answered once.

### 5.4 The confirmation

Enabling asks for confirmation through the existing `ConfirmDialog`, in the operator's own words:

> **Give 'proj' full access?**
> Its sessions will run commands as you, on this machine: your files, your keys, your network, your
> desktop. Machines, containers and the virtual screen are turned off for this workspace, and any of
> them that is running now will be stopped. Other workspaces' files and the harness's own database
> become readable to it.

Turning it **off** needs no confirmation (it only removes access), and the label and the chip disappear with it.

---

## 6. Guarantees that are lost

For a full-access workspace, and only for it, these statements stop being true — the operator-facing
list, to be reproduced in `docs/running.md`:

| guarantee the docs make today | with full access |
|---|---|
| "No user's home is readable — not the operator's, not anybody's" | the operator's home is the command's home |
| "the workspace is the only writable place" | the whole filesystem the operator can write |
| "a command cannot reach the host's network or its services" | the host's network is the command's network, loopback included |
| "the agent draws on the session's screen, never the operator's" | the agent draws on the operator's screen |
| "another workspace's peers are unreachable" | they were never on the host's network; other workspaces' **files** are reachable |
| "the harness's database and its TLS key are outside the sandbox" | `<db>/tls/key.pem`, the transcripts and the provider keys are readable |
| "a command cannot signal the harness" | it shares the PID namespace and can signal anything the operator can, the harness included |

None of these is an oversight: each is the direct consequence of running as the operator. They are
listed here so the documentation, the confirmation and the badge say the same thing.

---

## 7. Code seams

One read of the switch per layer, and the effective values computed in one place:

| what | where | what it does |
|---|---|---|
| the field | `harness-database::Workspace` | stores `full_access`; absent = disabled |
| effective switches | `harness-httpd::hub::configure_workspace` (or the settings struct replacing it) | `full_access: enabled` ⇒ `desktop = false`, `gpu = false`, `vm = false`, `containers = false`, `image_admin = false`, and the side effects of each turning off |
| the tool filter | `harness-core::filter_workspace_tool_definitions` | already takes `(desktop, vm, containers, image_admin)`: the effective values are what it must be handed, so no tool family needs a new branch |
| the runtime | `harness-core::add_bash_tools` | the bash runtime for a full-access workspace is built **without** `with_vm_network`, `with_display`, `with_session_runtime` and `with_container_socket`, and `with_gpu_classes` is not consulted |
| the tool families | `harness-core::add_vm_tools` / `add_container_tools` + the filter | unchanged registration (deployment-wide, when the manager exists) — the **filter** is what withholds them, so no family needs a new branch of its own |
| the command | `harness-bash-tools::run_in_subshell_with` / `PtyRuntime` / the job path | `full_access` ⇒ spawn the program directly, `build_shell_env_from` replaced by the ambient environment, no `VmNetGuard`, no wrapper |
| the profile | `harness-sandbox::exec::wrap_command_with` | unchanged: full access is the **absence** of a call, not a new flag — a `SandboxProfile` that means "no sandbox" is a profile somebody will pass by mistake |
| the boot check | `harness-bash-tools::vmnet::check_workspace_network` | unchanged (§2.11) |

The one place this must **not** be implemented is a new wrapper flag (`--no-sandbox`): the wrapper's whole
value is that it has no mode in which it does less, and a full-access command does not need the wrapper
at all.

---

## 8. Tests

* **The sandbox is untouched** (`harness-bash-tools`): a sandboxed workspace's built argv is identical to
  the argv this build produced before the change (a golden-argv test), and the network/wrapper/profile
  tests of `harness-bash-tools` pass unchanged.
* **The command path** (`harness-bash-tools`): a full-access command's argv has no wrapper; it inherits an
  ambient marker variable the sanitizer would have dropped; its `DISPLAY` is the harness's; and
  `readlink /proc/self/ns/pid` matches the harness process's namespace (no PID namespace).
* **One rule, three modalities** (`harness-bash-tools`): one-shot, background job and persistent shell all
  run unwrapped — the test asserts on all three, because the regression this guards against is a second
  path.
* **The surfaces** (`harness-core`): for a full-access workspace the offer-list contains none of
  `SCREEN_TOOL_NAMES`, `VM_TOOL_NAMES` (sixteen, catalog included), `harness_docker_tools::TOOL_NAMES`
  (nine) or `IMAGE_TOOL_NAMES` (four), and contains the file/skill/web/goal/job tools.
* **The API** (`harness-httpd`): `PATCH` accepts `"enabled"`/`"disabled"`/`true`/`false`, refuses
  `"yes"` by name, refuses enabling `containers` while full access is on (409, with the sentence),
  refuses full access on `harness-admin`, reports the field in `GET /api/workspaces`, and refuses the
  desktop/VM/container routes.
* **The file tools** (`harness-filesystem-tools`): with full access the built-in home rule is lifted and
  the operator's `path-restrictions.yml` block still refuses; read-before-write still applies.
* **The front end — the switch** (`frontend/tests/WorkspaceSettingsModal.test.jsx`): the combobox
  defaults to *Disabled*, *Enabled* sends `full_access: "enabled"` (and nothing else), the other switches
  render disabled, the confirmation is asked for and can be cancelled, and the sidebar chip appears for a
  full-access workspace.
* **The front end — the surfaces** (`frontend/tests/ConversationTabs.test.jsx`, where the notebook's tab
  list is already pinned, and `frontend/tests/App.test.jsx`): a full-access session's notebook draws **no `Virtual machines` tab and
  no `Containers` tab** while Files and Skills stay; and the conversation header has **no `Desktop`
  button** — `getByRole('button', { name: /Desktop/ })` finds nothing — and shows a non-interactive
  label whose text is exactly `Danger - full access mode`, with no `DesktopModal` mounted and no
  `startDesktop` call. The pair is asserted both ways: a sandboxed session of the same shape still draws
  all three, so a filter that hid them for everybody cannot pass.
* **Live, and the pair that proves it** (`harness-bash-tools/tests/`): two workspaces, one sandboxed and
  one full access, run the same command that reads a file outside the workspace — the sandboxed one is
  refused, the full-access one reads it; and the full-access one's `ps` shows the host's processes.
* **Gate**: `cargo test --workspace --all-targets`, `make system-test`, and a
  `docs/regression-coverage.md` row for the mode.

---

## 9. Decisions and rejected alternatives

* **Why one switch instead of a flag per layer** (`--bash-network host`, `--sandbox-isolate off`, …): the
  codebase *had* those escape hatches and they were removed on purpose (the workspace network became the
  only mode, with no fallback). Full access is one deliberate end state, not a set of dials — and every
  dial is a new combination to test and document.
* **Why not per-command / per-session**: the operator decides what a workspace is. A model that can ask
  for full access, or a button on a single turn, would make the boundary depend on the thing being
  bounded.
* **Why the file tools keep the operator's own restrictions** (§2.8): they are the operator's explicit
  rule rather than the sandbox's default; the switch removes the sandbox, not the operator's decisions.
  A future value of the combobox ("full access, no path restrictions") can express the other choice.
* **Why enabling stops the workspace's machines, containers and screen**: they cannot be *in* a
  full-access workspace by §1.3, and leaving them running while their tools vanish is a resource leak
  nobody can see. The confirmation says it happens.
* **Why the boot check stays** (§2.11): a new workspace is sandboxed, so the harness must be able to
  provide the network. The follow-up that removes this limitation for a full-access-only deployment is a
  deployment ceiling (`--sandbox on|off`), deliberately **not** part of this change: it changes the
  deployment's boot behaviour, and this change is about a workspace.
* **Rejected: a "confirm per command" mode.** It reads as safety and is not: the agent would simply send
  the same command twice.
* **Rejected: hiding the switch behind a deployment flag.** The front end's combobox is the operator's
  own control, as `desktop`/`vm`/`containers` are; a hidden gate would make the control a lie. (The
  ceiling in the point above is a *different* thing: it would be for hosts that cannot sandbox at all.)

---

## 10. Rollout and documentation

1. `harness-database`: the field, absent = disabled (no migration).
2. `harness-httpd`: the API field, the refusals, the effective-switch computation, the side effects.
3. `harness-core`: hand the effective values to the tool filter and build the runtime without the
   sandbox's resolvers.
4. `harness-bash-tools`: the direct-spawn path (one-shot, background, persistent) and the ambient
   environment.
5. `frontend`: the combobox, the disabled switches, the confirmation, the badge.
6. Docs: `docs/running.md` gains the mode and §6's table; `docs/regression-coverage.md` records it;
   `specs/new-feature-fs-redirection.md` gains a pointer ("this spec's guarantees do not hold for a
   full-access workspace; see `specs/full-access-specs.md`"), which is the one place a reader of the
   sandbox spec is most likely to be surprised.
