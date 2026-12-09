# handyman-harness — top-level commands.
#
# Cargo's default home is used when it is writable; a sandbox that mounts it read-only
# falls back to a project-local folder under temp/ (see AGENTS.md). Override either
# variable in the environment or on the command line.

CARGO_HOME ?= $(shell if [ -w "$$HOME/.cargo" ]; then echo "$$HOME/.cargo"; else echo "$(CURDIR)/temp/cargo"; fi)
RUSTC ?= rustc
export CARGO_HOME RUSTC

# The same rule for npm's cache: use the default when it is writable, otherwise a
# project-local one under temp/.
NPM_CACHE ?= $(shell if [ -w "$$HOME/.npm" ]; then echo "$$HOME/.npm"; else echo "$(CURDIR)/temp/npm-cache"; fi)

# Default port and address for `make run`: 8383 on 127.0.0.1. `?=` lets either be
# overridden from the environment or the command line (`make run PORT=8123`,
# `HOST=0.0.0.0 make run`), which is what a second harness beside a running one
# needs — at the price AGENTS.md names under *ambient PORT collision*: an exported
# $PORT meant for some other tool is now inherited by `make run`. The test suites
# read neither (`scripts/system-test.sh` uses SYSTEM_TEST_PORT).
PORT ?= 8383
HOST ?= 127.0.0.1

# The **container admin port** (`specs/feature-sandboxed-containers.md` §6.1): the operator's own Docker
# API, on a port of its own — never the front-end's, which the harness itself refuses at resolution,
# because exposing one must never expose the other. `make run` serves it over mutual TLS with a client
# certificate the harness mints into `<database-dir>/docker-admin` on first start; `GET
# /api/container-admin` prints the `docker context create` line built from the deployment's real paths.
# **0** serves no admin surface at all, which is what a deployment that does not want full container
# control on a port should set.
#
# `?=` rather than `:=`, and it defers to `RDH_DOCKER_PORT`: unlike `$PORT` there is no ambient variable
# of this name to collide with, and the harness's own variable is what an operator who exports one would
# have set — so `make run` obeys the environment, `make run DOCKER_PORT=9999` overrides on the command
# line, and the flag the recipe passes (which wins over the environment in `harness-config`) always says
# the same thing the operator meant.
DOCKER_PORT ?= $(or $(RDH_DOCKER_PORT),2376)

# Where `make client-cert` reads the deployment's CA from, and the address the bundle's instructions
# point a `docker` client at. `DATABASE_DIR` follows `RDH_DATABASE_DIR` the way the harness does;
# `ADMIN_HOST` is `:=` for the same reason `PORT` is — an ambient variable named `HOST` would otherwise
# silently end up in a certificate bundle's instructions — and is overridden on the command line
# (`make client-cert OUT=~/bundle ADMIN_HOST=harness.example`).
DATABASE_DIR ?= $(or $(RDH_DATABASE_DIR),temp/harness-db)
ADMIN_HOST := 127.0.0.1
# The name the minted certificate is for, and how long it lives (days; the helper's own default is a
# year). `FORCE=1` replaces a pair already in the folder.
CLIENT_NAME ?= operator

# --- the release tarball ------------------------------------------------------------------------
# `make generate-dist` builds the tarball an operator unpacks into `~/handyman-harness`
# (`packaging/README.md` is what they read first): the server with the front end inside it, the QEMU
# the machines run on, the pinned BuildKit release, the runtime installer and the launcher. Nothing on
# the target compiles, so everything is built **here**, in release mode, and staged.
#
# `DIST_VERSION` names the tarball; it defaults to the workspace version in `Cargo.toml` (the release
# tags are `v0.1.NN`, and `make generate-dist DIST_VERSION=0.1.66` names one that way). The QEMU the
# tarball carries is built by `make build-qemu` into `QEMU_DIR`, from the pinned source tarball the
# script verifies — `QEMU_TARGETS=x86_64-softmmu,aarch64-softmmu` trims the architecture list (all of
# them by default, which is what makes every recipe's board available), and `QEMU_WORKDIR` keeps the
# scratch (the script's own `~/.cache/qemu-harness-build` is reused across checkouts when it is unset).
DIST_VERSION ?= $(or $(shell git describe --tags --abbrev=0 2>/dev/null | sed 's/^v//'),$(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1))
DIST_ARCH ?= $(shell uname -m | sed 's/^x86_64$$/amd64/; s/^aarch64$$/arm64/')
QEMU_DIR ?= target/qemu
QEMU_WORKDIR ?=
QEMU_TARGETS ?=
QEMU_JOBS ?=
BUILDKIT_DIR ?= target/buildkit
DIST_DIR ?= target/dist

.PHONY: help deps system-deps system-deps-check sandbox-network sandbox-network-check build-frontend build build-release build-qemu generate-dist dist-check install-kvm install-kvm-check run client-cert test harness-system-test system-test clean

help:
	@echo "handyman-harness commands:"
	@echo "  make deps           install frontend dependencies"
	@echo "  make system-deps    install the host packages the workspace links and the VM/screen/container features run"
	@echo "  make system-deps-check  report what is present and what is missing (no root, changes nothing)"
	@echo "  make sandbox-network    set up /dev/net/tun and user namespaces for a command's own network"
	@echo "  make sandbox-network-check  report those two host capabilities (no root, changes nothing)"
	@echo "  make build-frontend build the frontend into frontend/build"
	@echo "  make build          build the Rust workspace"
	@echo "  make build-qemu     build the bundled QEMU into $(QEMU_DIR) (no root; see the target's comment)"
	@echo "  make generate-dist  build the release tarball ($(DIST_DIR)/handyman-harness-$(DIST_VERSION)-$(DIST_ARCH).tar.gz)"
	@echo "  make dist-check     extract that tarball and prove it runs (TARBALL=<path>; see the target's comment)"
	@echo "  make install-kvm    grant this user /dev/kvm (needs root: it is a device, a group and a udev rule)"
	@echo "  make install-kvm-check  report whether this host can run KVM (no root, changes nothing)"
	@echo "  make run            run the server (https://127.0.0.1:$(PORT), docker admin port $(DOCKER_PORT); TLS pair required)"
	@echo "  make client-cert    export a docker client certificate bundle (OUT=<folder>; see the target's comment)"
	@echo "  make test           run the Rust and frontend unit tests"
	@echo "  make harness-system-test run the Rust end-to-end system test"
	@echo "  make system-test    build everything and run the end-to-end HTTPS test"
	@echo "  make clean          remove the frontend build output"

# The host packages: the native libraries the `-sys` crates link (fontconfig, freetype, xkbcommon),
# a compiler and cmake for the C in the TLS provider, QEMU and swtpm for the machines, uidmap for a
# container's uid range, rootlesskit/slirp4netns and the pinned BuildKit release for a workspace's
# builder, and the fonts and keymap database the session's screen needs.
# `install-system-deps.sh` maps them per distro and
# says which crate wants each one; its `--check` is the same report without touching the system.
system-deps:
	./install-system-deps.sh

system-deps-check:
	./install-system-deps.sh --check

# The host side of a command's own network (`specs/qemu-vms-specs.md` §4.11): the tap device and the
# user namespaces `harness-sandbox-exec` needs. `install-system-deps.sh` runs this too; the targets
# are here for the host that is already set up otherwise. `scripts/sandbox-network.sh --help` has
# --check/--dry-run/--revert.
sandbox-network:
	./scripts/sandbox-network.sh

sandbox-network-check:
	./scripts/sandbox-network.sh --check

# Frontend dependencies.
deps:
	cd frontend && npm install --no-fund --no-audit --cache $(NPM_CACHE)

build-frontend: deps
	cd frontend && npm run build

build:
	cargo build

run: build-frontend
	@# The server is TLS-only: make it a pair to serve with, once, unless one is there already
	@# (`handyman-cert` refuses to replace an existing key, which is why this is a conditional).
	@test -f temp/harness-db/tls/cert.pem || cargo run --quiet --bin handyman-cert
	cargo run --bin handyman-harness -- --ip $(HOST) --port $(PORT) --docker-port $(DOCKER_PORT)

# A **docker client bundle** for the container admin port (`specs/feature-sandboxed-containers.md`
# §6.1): the operator's `docker` client authenticates with a certificate this deployment's CA signed,
# and there is no other way in — so a machine that has never seen this checkout needs the certificate,
# the CA that verifies the *server*, and the commands that put them together. `OUT` is the folder to
# write into and is required; everything else has a default.
#
#   make client-cert OUT=~/harness-client                    # mint 'operator', and how to use it
#   make client-cert OUT=/srv/docker-cert CLIENT_NAME=laptop ADMIN_HOST=harness.example
#   make client-cert OUT=~/harness-client FORCE=1            # replace what is already there
#
# The CA is read from `$(DATABASE_DIR)/tls` (`make run`'s default layout). A client certificate is
# minted *from* the CA that signs the server's certificate — never by inventing a second authority —
# so the deployment has to have made one: start it once, or point `DATABASE_DIR` at its directory.
# `~` is the shell's to expand at the start of a word and not inside quotes, and `OUT=~/…` is what an
# operator will type, so it is expanded here (the recipe quotes what it passes on).
client-cert:
	@test -n "$(OUT)" || { echo "usage: make client-cert OUT=<folder> [CLIENT_NAME=<name>] [DAYS=<n>] [ADMIN_HOST=<host>] [FORCE=1]"; exit 2; }
	@test -f "$(DATABASE_DIR)/tls/ca.pem" || { \
		echo "no certificate authority at $(DATABASE_DIR)/tls/ca.pem: a client certificate is signed by"; \
		echo "the deployment's own CA, so start the harness once ('make run' mints one), or pass"; \
		echo "DATABASE_DIR=<the deployment's database directory>."; \
		exit 2; }
	cargo run --quiet --bin handyman-cert -- --client "$(CLIENT_NAME)" --out-dir "$(subst ~,$(HOME),$(OUT))" \
		--ca-dir "$(DATABASE_DIR)/tls" --admin-host "$(ADMIN_HOST)" --admin-port "$(DOCKER_PORT)" \
		$(if $(DAYS),--client-days "$(DAYS)",) $(if $(FORCE),--force,)

# Rust unit tests (cargo test) plus the frontend system tests (npm test).
test:
	cargo test
	cd frontend && npm test

# End-to-end system test for the harness libraries: a real OpenAI-compatible
# client driving a scripted fake agent over loopback HTTP, exercising the
# read_file tool end to end. This binary is standalone (it does not depend on
# harness-httpd), so it builds without the frontend.
harness-system-test:
	cargo run -p harness-system-test

# End-to-end: build the frontend, build Rust, verify the offline stack over TLS.
system-test: build-frontend build
	./scripts/system-test.sh

# --- the release tarball ------------------------------------------------------------------------

# The QEMU the release tarball ships, built from the **pinned** source tarball (version and SHA-256
# verified by the script) into `$(QEMU_DIR)` as `bin/` and `share/qemu/` side by side. That layout is
# what QEMU resolves its own data directory from — relative to its own executable, measured — so the
# bundle needs no `-L` and no build prefix that matches the machine it lands on.
#
# **No root**: the script stages its install (`meson install --destdir`) and `--out` copies the staged
# tree here, which is also how the tarball is assembled. It is the same QEMU the distribution's packages
# would provide, built for the harness's own feature set — seccomp (every machine passes `-sandbox`),
# VNC, a shared folder (`-virtfs`), a TPM (`-tpmdev emulator`) and device trees (the Raspberry Pi
# boards) — and it is the QEMU every machine runs on once the tarball is installed
# (`specs/qemu-vms-specs.md` §3.1). Leave `QEMU_WORKDIR` unset to reuse the script's own cache in
# `~/.cache/qemu-harness-build/<version>` across checkouts and rebuilds.
build-qemu:
	python3 scripts/download-build-install-qemu.py \
		--prefix /usr/local \
		--out $(QEMU_DIR) \
		$(if $(QEMU_WORKDIR),--workdir $(QEMU_WORKDIR),) \
		$(if $(QEMU_TARGETS),--targets $(QEMU_TARGETS),) \
		$(if $(QEMU_JOBS),--jobs $(QEMU_JOBS),)

# The two programs the tarball runs, in release mode, with the front end embedded.
build-release: build-frontend
	cargo build --release

# The pinned BuildKit release the tarball carries (`specs/buildkit-support.md` §5.3), fetched and
# SHA-256-verified by the same script the developer install uses, so the pin has one home.
$(BUILDKIT_DIR)/bin/buildkitd:
	./scripts/fetch-buildkit.sh --out $(BUILDKIT_DIR)

# The tarball an operator unpacks into `~/handyman-harness`: `packaging/README.md` (shipped as README) is
# what they read first. Everything is built here — the target compiles nothing and downloads no program.
generate-dist: build-release build-qemu $(BUILDKIT_DIR)/bin/buildkitd
	./scripts/generate-dist.sh --version $(DIST_VERSION) --qemu $(QEMU_DIR) \
		--buildkit $(BUILDKIT_DIR) --release-dir target/release --out-dir $(DIST_DIR)

# Prove the tarball on this machine: extract it into a disposable directory and check what a bundle can
# get wrong — the QEMU data directory that must sit beside `bin/`, a launcher that has to find its own
# tree through `~/.local/bin`, a server that refuses to start without the pair its first run mints.
# `scripts/dist-check.sh` is the whole story, and it changes nothing outside `$(DIST_DIR)`.
dist-check:
	./scripts/dist-check.sh $(if $(TARBALL),$(TARBALL),$(DIST_DIR)/handyman-harness-$(DIST_VERSION)-$(DIST_ARCH).tar.gz)

# `/dev/kvm` access for the operator: the group, a udev rule and a real KVM machine as proof. Root is
# not optional here — the device node, the group and `/etc/udev/rules.d` are root's — so this is the one
# command that asks for sudo; the script re-execs itself through it. `install-system-deps.sh` calls the
# same script, so an installed deployment gets the same grant.
install-kvm:
	./scripts/kvm-access.sh

install-kvm-check:
	./scripts/kvm-access.sh --check

clean:
	rm -rf frontend/build
