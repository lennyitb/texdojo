# TeX dojo server image. It holds only the server (no TeX, no fonts): the
# server builds the compile image itself, on the Docker host, from your fonts.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p texdojo-server -p texdojo-cli

FROM debian:bookworm-slim
# git + ssh push the optional backup mirror; ca-certificates for https remotes.
RUN apt-get update \
 && apt-get install -y --no-install-recommends git openssh-client ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/texdojo-server /usr/local/bin/texdojo-server
COPY --from=build /src/target/release/texdojo /usr/local/bin/texdojo
ENV TEXDOJO_LISTEN=0.0.0.0:8080 \
    TEXDOJO_DATA_DIR=/srv/texdojo/data \
    TEXDOJO_FONTS_DIR=/srv/texdojo/fonts
EXPOSE 8080 2222
ENTRYPOINT ["/usr/local/bin/texdojo-server"]
