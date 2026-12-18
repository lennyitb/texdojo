# TeX dojo server image. It holds only the server (no TeX, no fonts): the
# server builds the compile image itself, on the Docker host, from your fonts.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p texdojo-server -p texdojo-cli

# The agent toolchain: Node, the pinned Claude Agent SDK and agentd. Session
# containers mount a copy of it read-only when Claude runs in them.
FROM node:22-bookworm-slim AS agent
WORKDIR /opt/texdojo-agent
COPY agent/package.json agent/package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund \
 && rm -rf node_modules/@anthropic-ai/claude-agent-sdk-linux-*-musl \
 && cp "$(command -v node)" ./node
COPY agent/agentd.mjs ./
RUN (cat package-lock.json agentd.mjs && ./node --version) | sha256sum | cut -c1-16 > VERSION

FROM debian:bookworm-slim
# git + ssh push the optional backup mirror; ca-certificates for https remotes;
# aspell checks spelling for the editor and holds agents to it (src/spell).
RUN apt-get update \
 && apt-get install -y --no-install-recommends git openssh-client ca-certificates aspell aspell-en \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/texdojo-server /usr/local/bin/texdojo-server
COPY --from=build /src/target/release/texdojo /usr/local/bin/texdojo
COPY --from=agent /opt/texdojo-agent /usr/share/texdojo/agent
ENV TEXDOJO_LISTEN=0.0.0.0:8080 \
    TEXDOJO_DATA_DIR=/srv/texdojo/data \
    TEXDOJO_FONTS_DIR=/srv/texdojo/fonts
EXPOSE 8080 2222
ENTRYPOINT ["/usr/local/bin/texdojo-server"]
