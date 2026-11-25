# syntax=docker/dockerfile:1
# fc-egress: the enforcing gateway for the isolated browser/sandbox network (ADR 0004).
# Build from the repository root:  docker build -f deploy/egress.Dockerfile -t ferrocrawl-egress .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY xtask ./xtask
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p fc-egress --bin fc-egress \
    && cp target/release/fc-egress /fc-egress

FROM debian:bookworm-slim
# Changes weekly (justfile), so a cached layer never keeps packages longer.
ARG PACKAGES_WEEK=unset
RUN : "$PACKAGES_WEEK" && apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home egress
COPY --from=build /fc-egress /usr/local/bin/fc-egress
USER 10001
ENTRYPOINT ["/usr/local/bin/fc-egress"]
