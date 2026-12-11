# syntax=docker/dockerfile:1.7

# Packages the Nix-built static-PIE musl binary produced by `just build-static release`.
ARG MICROSCOPE_BIN=target/x86_64-unknown-linux-musl/release/microscope

FROM docker.io/library/busybox:1.37.0-musl AS rootfs
ARG MICROSCOPE_BIN
COPY ${MICROSCOPE_BIN} /rootfs/usr/local/bin/microscope
RUN chmod 0755 /rootfs/usr/local/bin/microscope \
    && install -d -m 0700 /rootfs/var/lib/microscope/agent \
    && install -d -m 0755 /rootfs/etc/microscope

FROM gcr.io/distroless/static-debian13:latest

LABEL org.opencontainers.image.source="https://github.com/microscope-dev/microscope" \
      org.opencontainers.image.url="https://microscope.dev" \
      org.opencontainers.image.description="Microscope Linux observability agent and debugger" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

COPY --from=rootfs /rootfs/ /

STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/microscope"]
CMD ["agent", "run"]
