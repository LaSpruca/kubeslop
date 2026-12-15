# syntax=docker/dockerfile:1
# Builds the Linux packages anywhere Docker runs. Started by script/build-linux.
#
# The program needs at least the glibc it was built against, so this is the oldest Debian worth
# supporting. What comes out also runs on Ubuntu 24.04 and any current Fedora.
FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
  clang cmake pkg-config libfontconfig-dev libfreetype-dev libwayland-dev libx11-xcb-dev \
  libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
  appstream desktop-file-utils dpkg-dev flatpak rpm
COPY script/install-zig /usr/local/bin/install-zig
RUN install-zig
WORKDIR /src
COPY . .
ARG FORMATS TARGETARCH
# Not shared with the server's image, which builds the same crates for other features.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/usr/local/cargo/git \
  --mount=type=cache,target=/src/target,id=kubeslop-linux-$TARGETARCH \
  rm -rf target/packages && script/build-linux --here $FORMATS && cp -r target/packages /packages

FROM scratch
COPY --from=build /packages /
