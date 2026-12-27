# The Rust version is NOT pinned by this tag — it comes from
# rust-toolchain.toml, which rustup in this image reads. The tag only
# bootstraps rustup, so it deliberately floats on the latest 1.x.
FROM rust:1-slim-bookworm AS builder
WORKDIR /workspace

# Install the pinned toolchain before copying the source, so the download
# is cached in its own layer and is not invalidated by code changes.
COPY rust-toolchain.toml .
RUN rustup toolchain install

RUN apt-get update && apt-get install -y pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*

COPY . .

RUN cargo build --locked --release

# Runtime stage
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*

# Run as a non-root user so a compromised container cannot write host-mapped
# paths as root, and so wallet / cookie files created at runtime are not owned
# by uid 0.
RUN groupadd --system --gid 1000 coinshift \
    && useradd --system --uid 1000 --gid coinshift --home-dir /var/lib/coinshift \
       --shell /usr/sbin/nologin coinshift \
    && mkdir -p /var/lib/coinshift \
    && chown -R coinshift:coinshift /var/lib/coinshift

COPY --from=builder /workspace/target/release/coinshift_app /bin/coinshift_app
COPY --from=builder /workspace/target/release/coinshift_app_cli /bin/coinshift_app_cli

# Verify we placed the binary in the right place,
# and that it's executable.
RUN coinshift_app --help

USER coinshift
WORKDIR /var/lib/coinshift
ENV HOME=/var/lib/coinshift

ENTRYPOINT ["coinshift_app"]
