# Dockerfile for automated MCP directory inspection (e.g., Glama) and optional containerized stdio MCP usage.
# End users can run the prebuilt native binary directly via `npx -y rust-pptx mcp` or GitHub Releases.

# ---- build stage ----
FROM rust:1-slim-bookworm@sha256:47145dcd375f5f2a29b245a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder
WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked --bin rust-pptx

# ---- runtime stage ----
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime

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
