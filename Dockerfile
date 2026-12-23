# Dockerfile for automated MCP directory inspection (e.g., Glama) and optional containerized stdio MCP usage.
# End users can run the prebuilt native binary directly via `npx -y rust-pptx mcp` or GitHub Releases.

# ---- build stage ----
FROM rust:1-slim-bookworm AS builder
WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked --bin rust-pptx

# ---- runtime stage ----
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        fonts-liberation \
        fonts-dejavu-core \
        fonts-noto-core \
        fonts-noto-cjk \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --shell /usr/sbin/nologin mcp

COPY --from=builder /build/target/release/rust-pptx /usr/local/bin/rust-pptx

USER mcp
WORKDIR /home/mcp

# The built-in MCP server communicates over JSON-RPC 2.0 stdio.
ENTRYPOINT ["rust-pptx", "mcp"]
