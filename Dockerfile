# Build stage. The image's own stable toolchain is used; rust-toolchain.toml
# is left out of the build context so rustup does not download another one.
FROM rust:1-slim-bookworm AS build
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY skills ./skills

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p mcp-server-steam \
 && cp target/release/mcp-server-steam /mcp-server-steam \
 && mkdir /data

# Runtime stage: glibc, CA certificates and an unprivileged user, no shell.
FROM gcr.io/distroless/cc-debian12:nonroot

LABEL org.opencontainers.image.title="mcp-server-steam" \
      org.opencontainers.image.description="Steam advisor MCP server: play history, buy advice and recommendations steered by long-term preferences." \
      org.opencontainers.image.source="https://github.com/dsp/mcp-server-steam" \
      org.opencontainers.image.licenses="MIT"

COPY --from=build /mcp-server-steam /usr/local/bin/mcp-server-steam
# Saved preferences and the cache live here; mount a volume to keep them.
COPY --from=build --chown=nonroot:nonroot /data /data
ENV STEAM_MCP_DATA_DIR=/data
VOLUME /data

# Used only by `http`; publish it with `-p 127.0.0.1:8080:8080` and pass
# `http --listen 0.0.0.0:8080`. The default command speaks MCP over stdio.
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/mcp-server-steam"]
