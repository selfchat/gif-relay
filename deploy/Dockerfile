# syntax=docker/dockerfile:1
# Image for selfchat-gif-relay (x86-64 and ARM64).
# Build from the repository root: docker build -f deploy/Dockerfile .
# selfchat-proto comes from the public selfchat/proto over https. The GIF service
# keys never go in the image: they come from the environment when it runs (see docker-compose.yml).

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p selfchat-gif-relay --locked

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --home /var/lib/selfchat-gif-relay --create-home selfchat
COPY --from=build /src/target/release/selfchat-gif-relay /usr/local/bin/selfchat-gif-relay
USER selfchat
# Its key, which its address comes from: keep this volume to keep the address.
ENV SELFCHAT_DATA_DIR=/var/lib/selfchat-gif-relay
VOLUME /var/lib/selfchat-gif-relay
ENTRYPOINT ["selfchat-gif-relay"]
CMD ["run"]
