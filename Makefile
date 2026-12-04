# `make` builds dist/ambient-cpu in Docker: no Rust toolchain needed on the host.
#
#   make                          build dist/ambient-cpu (Docker)
#   make test                     run cargo test (Docker)
#   make native                   same build with a local Rust toolchain, no Docker
#   make CARGO_FLAGS=--no-default-features    without the tray icon (no crate dependencies)
#   make DOCKER=podman            use podman instead of docker

DOCKER      ?= docker
DIST        ?= dist
CARGO_FLAGS ?=

.PHONY: all build test native clean help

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

clean:
	rm -rf $(DIST) target

help:
	@sed -n '1,9p' Makefile
