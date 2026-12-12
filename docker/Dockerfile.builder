# Builder for audiopi: Buildroot, and the Rust toolchain for aird. Native on the host's
# architecture (arm64 on Apple silicon): Buildroot builds its own C toolchain, aird links
# with rust-lld, nothing here runs under emulation.
FROM debian:stable-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
        bash bc binutils bison bzip2 ca-certificates cpio curl diffutils file flex g++ gcc \
        git gzip libncurses-dev libssl-dev make patch perl python3 rsync sed tar unzip \
        wget xz-utils \
    && rm -rf /var/lib/apt/lists/*

# Rust: the toolchain in /opt, the Pi 1's target (ARMv6 hard-float, static musl).
ARG RUST_VERSION=1.100.1
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" --target arm-unknown-linux-musleabihf \
    && rustup component add clippy rustfmt

# Buildroot runs as root in the container: host-tar and friends refuse to configure as root
# without this.
ENV FORCE_UNSAFE_CONFIGURE=1

WORKDIR /work
