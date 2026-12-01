# SPDX-License-Identifier: AGPL-3.0-only
# The gateway, for Linux on x86-64 and ARM64. From the repository root, with
# the submodules checked out (see README):
#
#   docker build -f deploy/Dockerfile -t ps-gateway .
#   docker buildx build --platform linux/amd64,linux/arm64 -f deploy/Dockerfile -t ps-gateway .
#
# Run it on the host's network: discovering and waking the console are LAN
# broadcasts, and clients reach it on the host's LAN and Tailscale addresses.
# deploy/docker-compose.yml does that.

FROM rust:1.93-trixie AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends clang libclang-dev pkg-config libssl-dev libopus-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p ps-gateway \
    && install -D target/release/ps-gateway /out/ps-gateway

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends libssl3t64 libopus0 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home-dir /var/lib/ps-gateway --create-home ps-gateway
COPY --from=build /out/ps-gateway /usr/local/bin/ps-gateway
# Pairings (secret: whoever has them can play on the console) and the
# gateway's ID. Mount a volume here. A config file, if any, goes in
# /etc/ps-gateway.conf.
ENV STATE_DIRECTORY=/var/lib/ps-gateway RUST_LOG=info
VOLUME /var/lib/ps-gateway
USER ps-gateway
EXPOSE 9420/tcp 9420/udp
ENTRYPOINT ["ps-gateway"]
CMD ["run"]
