# syntax=docker/dockerfile:1.7

FROM node:26-slim AS web-builder
WORKDIR /app
RUN npm install -g pnpm@12.30.1 --no-audit --no-fund
COPY pnpm-workspace.yaml pnpm-lock.yaml ./
# Preserve workspace-relative paths for optional UI, QuickJS and contract packages.
RUN --mount=type=bind,target=/source \
    cd /source && find apps/web apps/admin-web apps/desktop packages plugins -name package.json \
        -exec cp --parents -t /app/ '{}' +
RUN ELECTRON_SKIP_BINARY_DOWNLOAD=1 pnpm install --frozen-lockfile
COPY apps/web apps/web
COPY packages packages
COPY plugins plugins
RUN pnpm --filter @agistack/web build

FROM rust:1.100.1-trixie AS rust-builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY apps/host apps/host
COPY apps/plugin-host apps/plugin-host
COPY apps/plugin-cli apps/plugin-cli
COPY apps/execd apps/execd
COPY apps/browser-mcp apps/browser-mcp
COPY apps/cua-mcp apps/cua-mcp
COPY apps/cua-helper apps/cua-helper
COPY apps/lsp-mcp apps/lsp-mcp
COPY apps/opensky-ui apps/opensky-ui
COPY apps/guest-adapters apps/guest-adapters
COPY apps/operator apps/operator
COPY apps/admin-api apps/admin-api
COPY tests tests
COPY plugins plugins
COPY schemas schemas
COPY profiles profiles
# Keep installed v2 archives and their rollback slots usable during rollout.
# Set HOST_MIGRATION_FEATURES to the empty string after adapter retirement.
ARG HOST_MIGRATION_FEATURES=agistack-host/legacy-services,agistack-host/legacy-bot-agent-bridge
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --locked --release -p agistack-host -p agistack-plugin-host -p agistack-execd --features "$HOST_MIGRATION_FEATURES" \
    && mkdir -p /out \
    && cp /app/target/release/agistack-host /app/target/release/agistack-plugin-host /app/target/release/agistack-execd /out/

FROM debian:trixie-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates bubblewrap git curl tini \
    libreoffice-writer libreoffice-impress fonts-noto-cjk fonts-liberation util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 10001 agistack \
    && useradd -m -u 10001 -g 10001 agistack \
    && mkdir -p /var/lib/agistack/data /var/lib/agistack/workspace \
    && chown -R 10001:10001 /var/lib/agistack
WORKDIR /srv/agistack
COPY --from=rust-builder /out/agistack-host /usr/local/bin/agistack-host
COPY --from=rust-builder /out/agistack-plugin-host /usr/local/bin/agistack-plugin-host
COPY --from=rust-builder /out/agistack-execd /usr/local/bin/agistack-execd
COPY --from=web-builder /app/apps/web/dist /srv/agistack/web-dist
RUN chown -R root:root /srv/agistack/web-dist && chmod -R a+rX,go-w /srv/agistack/web-dist
USER 10001:10001
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8000/health"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/agistack-host"]
CMD ["--profile", "cloud", "--bind", "0.0.0.0:8000", "--web-dist", "/srv/agistack/web-dist", "--data-dir", "/var/lib/agistack/data", "--workspace", "/var/lib/agistack/workspace"]
