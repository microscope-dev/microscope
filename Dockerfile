# syntax=docker/dockerfile:1.7

# Packages the Nix-built glibc dynamic bundle produced by `just build-container release`.
ARG MICROSCOPE_BUNDLE=target/container

FROM docker.io/library/busybox:1.37.0-musl AS rootfs
RUN install -d -m 0755 /rootfs/usr/local/bin \
    && install -d -m 0755 /rootfs/usr/local/lib/microscope \
    && install -d -m 0700 /rootfs/var/lib/microscope/agent \
    && install -d -m 0755 /rootfs/etc/microscope

FROM gcr.io/distroless/static-debian13:latest

LABEL org.opencontainers.image.source="https://github.com/microscope-dev/microscope" \
      org.opencontainers.image.url="https://microscope.dev" \
      org.opencontainers.image.description="Microscope Linux observability agent and debugger" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

ARG MICROSCOPE_BUNDLE
COPY --from=rootfs /rootfs/ /
# Keep shared runtime libs (glibc, libstdc++, libduckdb.so) in their own layer so
# code-only rebuilds reuse the cached runtime layer.
COPY --chmod=0755 ${MICROSCOPE_BUNDLE}/lib/ /usr/local/lib/microscope/
COPY --chmod=0755 ${MICROSCOPE_BUNDLE}/bin/microscope /usr/local/bin/microscope

STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/microscope"]
CMD ["agent", "run"]
