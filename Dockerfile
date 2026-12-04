# syntax=docker/dockerfile:1
# Builds ambient-cpu without a Rust toolchain on the host. Use the Makefile (`make`), or:
#   docker build --target artifact --output type=local,dest=dist .   -> dist/ambient-cpu
#   docker build --target test .                                     -> runs cargo test
# Needs BuildKit (default since Docker 23; podman/buildah support --output too).

ARG RUST_VERSION=1.100

# Debian bookworm (glibc 2.36) on purpose: the binary then needs glibc >= 2.35 on the host
# (Ubuntu 22.04+, Debian 12+, Fedora 36+). Newer bases raise that floor.
FROM rust:${RUST_VERSION}-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# e.g. --no-default-features for the dependency-free build without the tray icon
ARG CARGO_FLAGS=""
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked ${CARGO_FLAGS} \
 && cp target/release/ambient-cpu /ambient-cpu

FROM build AS test
ARG CARGO_FLAGS=""
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo test --release --locked ${CARGO_FLAGS}

# Only the binary, for --output
FROM scratch AS artifact
COPY --from=build /ambient-cpu /ambient-cpu
