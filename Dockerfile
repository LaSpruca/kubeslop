# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends clang python3 \
  && rustup target add wasm32-unknown-unknown && rustup component add llvm-tools
# The terminal core, Ghostty's, is written in Zig.
COPY script/install-zig /usr/local/bin/install-zig
RUN install-zig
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
