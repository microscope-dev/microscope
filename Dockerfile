# syntax=docker/dockerfile:1.7

FROM docker.io/library/rust:1.99.0-trixie@sha256:81015672d6939b0265f09adf96d5de125482bb1330106076956b0518e74edc90 AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        clang \
        cmake \
        libbpf-dev \
        linux-libc-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates/
COPY sdk/rust-probes/Cargo.toml sdk/rust-probes/
COPY sdk/rust-probes/src sdk/rust-probes/src/
COPY views views/
COPY web/src/visualize/frame.js web/src/visualize/worker.js web/src/visualize/
COPY src src/

# Workspace Cargo.toml enables `cargo-features = ["profile-rustflags"]`.
ENV RUSTC_BOOTSTRAP=1 \
    MICROSCOPE_BPF_CLANG=/usr/bin/clang \
    MICROSCOPE_BPF_INCLUDE=/usr/include:/usr/include/x86_64-linux-gnu

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin microscope \
    && install -m 0755 target/release/microscope /usr/local/bin/microscope \
    && strip /usr/local/bin/microscope

# Pre-create the agent state dir with mode 0700 (required by Store::open) and config dir.
RUN install -d -m 0700 /rootfs/var/lib/microscope/agent \
    && install -d -m 0755 /rootfs/etc/microscope

FROM gcr.io/distroless/cc-debian13:latest@sha256:2ff50a5ca32d33e00b1889977ea63e1baec14ae20cc6e0d4eb7559cf788934a0

LABEL org.opencontainers.image.source="https://github.com/microscope-dev/microscope" \
      org.opencontainers.image.url="https://microscope.dev" \
      org.opencontainers.image.description="Microscope Linux observability agent and debugger" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

COPY --from=builder /rootfs/ /
COPY --from=builder /usr/local/bin/microscope /usr/local/bin/microscope

STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/microscope"]
CMD ["agent", "run"]
