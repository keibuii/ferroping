# Build ferroping from source into a tiny static image.
#   docker build -t ferroping .
#   docker run -p 8000:8000 -v ferroping-data:/data -e FERROPING_ADMIN_PASSWORD=change-me ferroping

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
# Cache dependencies: build once with an empty main before copying the real source.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked || true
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
ENV FERROPING_LISTEN=0.0.0.0:8000 \
    FERROPING_DATA_DIR=/data \
    FERROPING_LOG_FORMAT=json \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
VOLUME /data
EXPOSE 8000
# The image has no shell or curl, so the binary probes itself (see `ferroping healthcheck`).
HEALTHCHECK --interval=30s --timeout=5s CMD ["/ferroping","healthcheck"]
ENTRYPOINT ["/ferroping"]
