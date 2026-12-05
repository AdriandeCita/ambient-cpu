# `make` builds dist/ambient-cpu in Docker: no Rust toolchain needed on the host.
#
#   make                          build dist/ambient-cpu (Docker)
#   make test                     run cargo test (Docker)
#   make native                   same build with a local Rust toolchain, no Docker
#   make CARGO_FLAGS=--no-default-features    without the tray icon (no crate dependencies)
#   make DOCKER=podman            use podman instead of docker
#   make install                  binary to ~/.local/bin, systemd user unit to ~/.config/systemd/user
#   make uninstall                stop and remove both

DOCKER      ?= docker
DIST        ?= dist
CARGO_FLAGS ?=
PREFIX      ?= $(HOME)/.local
BINDIR      ?= $(PREFIX)/bin
UNITDIR     ?= $(or $(XDG_CONFIG_HOME),$(HOME)/.config)/systemd/user

.PHONY: all build test native install uninstall clean help

all: build

build:
	DOCKER_BUILDKIT=1 $(DOCKER) build --target artifact --build-arg CARGO_FLAGS="$(CARGO_FLAGS)" \
		--output type=local,dest=$(DIST) .
	@echo "built $(DIST)/ambient-cpu"

test:
	DOCKER_BUILDKIT=1 $(DOCKER) build --target test --build-arg CARGO_FLAGS="$(CARGO_FLAGS)" .

native:
	cargo build --release --locked $(CARGO_FLAGS)
	mkdir -p $(DIST) && cp target/release/ambient-cpu $(DIST)/
	@echo "built $(DIST)/ambient-cpu"

# Builds first only if there is no binary yet: run `make` (or `make native`) after changes.
$(DIST)/ambient-cpu:
	$(MAKE) build

install: $(DIST)/ambient-cpu
	install -Dm755 $(DIST)/ambient-cpu $(BINDIR)/ambient-cpu
	mkdir -p $(UNITDIR)
	sed 's|^ExecStart=%h/.local/bin/ambient-cpu|ExecStart=$(BINDIR)/ambient-cpu|' \
		systemd/ambient-cpu.service > $(UNITDIR)/ambient-cpu.service
	-systemctl --user daemon-reload
	-systemctl --user try-restart ambient-cpu.service
	@echo "installed $(BINDIR)/ambient-cpu and $(UNITDIR)/ambient-cpu.service"
	@echo "start it now and at every login: systemctl --user enable --now ambient-cpu"

uninstall:
	-systemctl --user disable --now ambient-cpu.service
	rm -f $(BINDIR)/ambient-cpu $(UNITDIR)/ambient-cpu.service
	-systemctl --user daemon-reload

clean:
	rm -rf $(DIST) target

help:
	@sed -n '1,11p' Makefile
