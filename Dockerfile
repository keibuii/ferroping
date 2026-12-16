# Build ferroping from source into a tiny static image.
#   docker build -t ferroping .
#   docker run -p 7464:7464 -v ferroping-data:/data -e FERROPING_ADMIN_PASSWORD=change-me ferroping

# Base images are pinned by digest (the multi-arch index, so amd64 and arm64 both work).
# Dependabot's docker ecosystem proposes bumps. The Rust version is pinned: the release
# workflow's binaries job builds with the same one (RUSTUP_TOOLCHAIN there), so keep the two
# in step when bumping. rust-toolchain.toml says `stable` for local work; Cargo.toml's
# rust-version (the MSRV) is only checked by CI's msrv job.
FROM rust:1.100.1-alpine3.22@sha256:419cec9d3164c20ff947f01dc63ac3f0c826d8dadb04946099353b05526ebfb5 AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
# Cache dependencies: build once with an empty main before copying the real source.
COPY Cargo.toml Cargo.lock ./
# No `|| true`: a broken dependency build must fail here, not be hidden until later.
# CARGO_BUILD_WARNINGS=allow: the empty main uses no dependency, so Cargo would call every
# one of them unused. Only for this step; the real build below still shows its warnings.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo fetch --locked \
    && CARGO_BUILD_WARNINGS=allow cargo build --release --locked
COPY . .
ENV SQLX_OFFLINE=true
RUN touch src/main.rs src/lib.rs && cargo build --release --locked \
    && mkdir -p /out/data && cp target/release/ferroping /out/ferroping

FROM scratch
# reqwest verifies TLS with the OS certificate store; scratch has none, so ship one.
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /out/ferroping /ferroping
COPY --from=build --chown=65532:65532 /out/data /data
USER 65532:65532
ENV FERROPING_LISTEN=0.0.0.0:7464 \
    FERROPING_DATA_DIR=/data \
    FERROPING_LOG_FORMAT=json \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
VOLUME /data
EXPOSE 7464
# The image has no shell or curl, so the binary probes itself (see `ferroping healthcheck`).
# The start period covers a long migration (0002 rewrites every ping row): failures
# during it do not count, so Docker does not mark the container unhealthy.
HEALTHCHECK --start-period=10m --interval=30s --timeout=5s CMD ["/ferroping","healthcheck"]
ENTRYPOINT ["/ferroping"]
