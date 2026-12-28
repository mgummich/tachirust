# syntax=docker/dockerfile:1
FROM rust:1.100-trixie AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p tachirust-server && mkdir /data

FROM gcr.io/distroless/cc-debian13:nonroot

COPY --from=builder /src/target/release/tachirust /usr/local/bin/tachirust
# New volumes copy this owner; without it the nonroot user cannot write to /data.
COPY --from=builder --chown=nonroot:nonroot /data /data

ENV TACHIRUST_BIND_ADDR="0.0.0.0:4567" \
    TACHIRUST_DATA_DIR="/data" \
    TACHIRUST_LOG_LEVEL="info"

EXPOSE 4567
VOLUME ["/data"]
USER nonroot:nonroot

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/tachirust", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/tachirust"]
