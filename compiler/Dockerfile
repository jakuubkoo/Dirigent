# Linux build environment for Dirigent: the system packages `scripts/install.sh --print-deps` lists, and the Rust
# toolchain from rust-toolchain.toml with its components (compile.sh passes its version as RUST_VERSION).
#
#   compiler/compile.sh        builds this image, then the app in it
FROM ubuntu:24.04

ARG RUST_VERSION
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update -q \
    && apt-get install -yq --no-install-recommends \
        ca-certificates curl git \
        build-essential clang lld cmake pkg-config \
        libfontconfig-dev libfreetype-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
        libx11-xcb-dev libxcb1-dev libvulkan1 mesa-vulkan-drivers libzstd-dev libssl-dev libasound2-dev \
    && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/opt/cargo \
    PATH=/opt/cargo/bin:$PATH

# The crate caches are volumes: a new volume copies the empty, writable registry and git directories made here, so
# the build (run as your user) can fill it.
RUN test -n "$RUST_VERSION" || { echo "RUST_VERSION is not set (run compiler/compile.sh)" >&2; exit 1; } \
    && curl -sSf https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "$RUST_VERSION" -c rustfmt,clippy \
    && chmod -R a+rwX /opt/rustup /opt/cargo \
    && mkdir -p /opt/cargo/registry /opt/cargo/git \
    && chmod 1777 /opt/cargo/registry /opt/cargo/git

WORKDIR /src
