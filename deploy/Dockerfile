# syntax=docker/dockerfile:1
# Image for selfchat-gif-relay (x86-64 and ARM64).
# Build from the repository root: docker build --ssh default -f deploy/Dockerfile .
# selfchat-proto comes from selfchat/proto, private for now, so the build
# borrows your SSH agent (--ssh default) to fetch it. Nothing of the key
# stays in the image. The GIF service keys never go in the image: they
# come from the environment when it runs (see docker-compose.yml).

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
# GitHub's published SSH host key, and https rewritten to SSH for selfchat/proto.
RUN mkdir -p -m 0700 /root/.ssh \
 && echo 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' > /root/.ssh/known_hosts \
 && git config --global url."git@github.com:selfchat/proto".insteadOf "https://github.com/selfchat/proto"
RUN --mount=type=ssh cargo build --release -p selfchat-gif-relay --locked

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
