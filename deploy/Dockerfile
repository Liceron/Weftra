# syntax=docker/dockerfile:1.7
# The Weftra image (server plus studio):
#   docker build -f deploy/Dockerfile -t liceron/weftra .     (defaults: PACKAGE=weftra-server BIN=weftra WEB_UI=1)
# PACKAGE  cargo package to build          BIN       binary name inside that package
# FEATURES extra cargo features (optional)   WEB_UI    1 = also build weftra/web into /app/web
ARG RUST_VERSION=1.93
ARG NODE_VERSION=22

FROM rust:${RUST_VERSION}-bookworm AS build
ARG PACKAGE=weftra-server
ARG BIN=weftra
ARG FEATURES=""
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=never
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=nexura-target-${PACKAGE} \
    test -n "${PACKAGE}" && test -n "${BIN}" \
    && cargo build --locked --release -p "${PACKAGE}" --bin "${BIN}" ${FEATURES:+--features "${FEATURES}"} \
    && install -D -m 0755 "target/release/${BIN}" "/out/${BIN}"

FROM node:${NODE_VERSION}-bookworm-slim AS web
ARG WEB_UI=1
WORKDIR /web
COPY weftra/web/ ./
RUN mkdir -p /out && if [ "${WEB_UI}" = "1" ]; then npm ci --no-audit --no-fund && npm run build && cp -r dist/. /out/; fi

FROM debian:bookworm-slim AS extras
ARG WEB_UI=1
COPY weftra/fixtures/starters/ /tmp/starters/
# The flow image (WEB_UI=1) ships the starter flows for /starter-projects; other images get nothing.
RUN mkdir -p /out/starters && if [ "${WEB_UI}" = "1" ]; then cp /tmp/starters/*.json /out/starters/; fi

FROM debian:bookworm-slim AS runtime
ARG BIN=weftra
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 nexura && useradd --system --uid 10001 --gid nexura --home /app nexura \
    && mkdir -p /app/data /app/config && chown -R nexura:nexura /app
COPY --from=build /out/ /usr/local/bin/
COPY --from=web --chown=nexura:nexura /out/ /app/web/
COPY --from=extras --chown=nexura:nexura /out/ /app/
ENV SERVICE_BIN=${BIN} RUST_LOG=info
USER nexura
WORKDIR /app
# tini forwards SIGTERM so the service drains and exits cleanly on `docker stop`.
ENTRYPOINT ["/usr/bin/tini", "--", "/bin/sh", "-c", "exec /usr/local/bin/${SERVICE_BIN} \"$@\"", "--"]
