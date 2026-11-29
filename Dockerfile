# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
# On a small builder (a 2 GiB VM) limit the parallel rustc jobs: --build-arg CARGO_BUILD_JOBS=2
ARG CARGO_BUILD_JOBS
# Dependencies in a layer of their own: rebuilt only when Cargo.toml or Cargo.lock change
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
 && cargo build --release --locked \
 && rm -rf src
COPY . .
# newer than the stub, whatever mtimes COPY gave them
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --no-create-home irisqo
COPY --from=build /src/target/release/irisqo /usr/local/bin/irisqo
# last: a new version keeps the layers above cached
ARG VERSION
LABEL org.opencontainers.image.version=$VERSION
USER irisqo
EXPOSE 8102
ENTRYPOINT ["irisqo"]
