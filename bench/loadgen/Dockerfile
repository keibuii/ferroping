FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY . .
RUN cargo build --release && cp target/release/ferroping-loadgen /loadgen

FROM alpine:3
COPY --from=build /loadgen /usr/local/bin/ferroping-loadgen
ENTRYPOINT ["ferroping-loadgen"]
