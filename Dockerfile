# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends clang python3 \
  && rustup target add wasm32-unknown-unknown && rustup component add llvm-tools
# The terminal core, Ghostty's, is written in Zig.
RUN set -eu; version=0.17.0; arch=$(uname -m); \
  case "$arch" in \
    x86_64) sum=1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026 ;; \
    aarch64) sum=9e8d11661d4ae3bd57702a3832781e23ad151dde5798e16a5ccd503f65234ff8 ;; \
    *) echo "no Zig for $arch" >&2; exit 1 ;; \
  esac; \
  curl -fsSL -o /tmp/zig.tar.xz "https://ziglang.org/download/$version/zig-$arch-linux-$version.tar.xz"; \
  echo "$sum  /tmp/zig.tar.xz" | sha256sum -c -; \
  mkdir /opt/zig; tar -xJf /tmp/zig.tar.xz -C /opt/zig --strip-components=1; \
  rm /tmp/zig.tar.xz; ln -s /opt/zig/zig /usr/local/bin/zig; zig version
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/usr/local/cargo/git \
  --mount=type=cache,target=/src/target \
  script/build-web \
  && cargo build --locked --release -p services-server \
  && cp target/release/kubeslop-server /kubeslop-server

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /kubeslop-server /kubeslop-server
COPY --from=build /src/dist /web
ENV KUBESLOP_WEB=/web KUBESLOP_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/kubeslop-server"]
