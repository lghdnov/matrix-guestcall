# syntax=docker/dockerfile:1

FROM node:22-bookworm-slim AS frontend
WORKDIR /build/frontend
ENV COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN corepack enable
COPY frontend/package.json frontend/pnpm-lock.yaml frontend/pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile
COPY frontend/ ./
RUN pnpm build

FROM rust:1.88-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY vendor ./vendor
COPY src ./src
COPY migrations ./migrations
RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /app --shell /usr/sbin/nologin guestcall \
    && mkdir -p /app/frontend/dist /data \
    && chown -R guestcall:guestcall /app /data
WORKDIR /app
COPY --from=build --chown=guestcall:guestcall /build/target/release/guestcall /usr/local/bin/guestcall
COPY --from=frontend --chown=guestcall:guestcall /build/frontend/dist/ /app/frontend/dist/
ENV GUESTCALL_STATIC_DIR=/app/frontend/dist
USER guestcall
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/guestcall"]
