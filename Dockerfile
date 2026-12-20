# ------------------------------------------------------------------------------------------

FROM node:24-slim AS base
WORKDIR /app
ENV PNPM_HOME="/pnpm"
ENV PATH="$PNPM_HOME:$PATH"
# Copy dependency-related file
COPY package.json .
COPY pnpm-lock.yaml .
COPY .npmrc .

RUN corepack enable
RUN corepack install --global pnpm@10.34.10

# ------------------------------------------------------------------------------------------

FROM base AS deps
# better-sqlite3 requires native build tools on Node 24
RUN apt-get update && apt-get install -y --no-install-recommends python3 make g++ && rm -rf /var/lib/apt/lists/*
# dist/ is prebuilt in the builder stage, so the runtime image only needs the
# server's runtime dependency closure (~40MB) — not the full prod
# node_modules (~1GB). The dependency list and its lockfile are committed at
# scripts/portable/server-deps/; regenerating verifies the committed list
# still matches what the server actually requires, and the frozen install
# keeps transitive versions reproducible.
COPY server/node ./server/node
COPY scripts/portable ./scripts/portable
COPY scripts/updater.cjs ./scripts/updater.cjs
RUN node scripts/portable/gen-server-deps.cjs . /tmp/server-deps-check \
    && diff -q --strip-trailing-cr /tmp/server-deps-check/package.json scripts/portable/server-deps/package.json \
    && mkdir server-deps \
    && cp scripts/portable/server-deps/package.json scripts/portable/server-deps/pnpm-lock.yaml server-deps/
RUN --mount=type=cache,id=pnpm,target=/pnpm/store cd server-deps && pnpm install --prod --frozen-lockfile

# ------------------------------------------------------------------------------------------

FROM deps AS builder
COPY patches ./patches
# Install including dev deps before copying source so edits don't bust node_modules cache
RUN --mount=type=cache,id=pnpm,target=/pnpm/store pnpm install --frozen-lockfile
COPY . .
ENV NODE_OPTIONS="--max-old-space-size=4096"
RUN --mount=type=cache,id=pnpm,target=/pnpm/store pnpm build

# ------------------------------------------------------------------------------------------

FROM base AS runtime
ARG TARGETARCH
ARG CLOUDFLARED_VERSION=2026.12.2
ARG CLOUDFLARED_SHA256_AMD64=758796d8fdea3c095a6899865e50a7a80b99d12d63a6e0e881ac14dcb1da51c2
ARG CLOUDFLARED_SHA256_ARM64=4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947
WORKDIR /app

# Install cloudflared for remote access tunnel support
RUN set -eu \
    && case "${TARGETARCH:-}" in \
        amd64) CLOUDFLARED_SHA256="${CLOUDFLARED_SHA256_AMD64}" ;; \
        arm64) CLOUDFLARED_SHA256="${CLOUDFLARED_SHA256_ARM64}" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH:-}" >&2; exit 1 ;; \
       esac \
    && apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && curl -fsSL "https://github.com/cloudflare/cloudflared/releases/download/${CLOUDFLARED_VERSION}/cloudflared-linux-${TARGETARCH}" \
       -o /usr/local/bin/cloudflared \
    && echo "${CLOUDFLARED_SHA256}  /usr/local/bin/cloudflared" | sha256sum -c - \
    && chmod 0755 /usr/local/bin/cloudflared \
    && apt-get purge -y curl \
    && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/*

COPY package.json .
COPY --from=deps /app/server-deps/node_modules /app/node_modules
COPY --from=builder /app/server/node ./server/node
RUN rm -f /app/server/node/*.test.ts
COPY --from=builder /app/dist ./dist

ENV NODE_ENV=production
EXPOSE 6001

CMD ["node", "server/node/server.cjs"]

# ------------------------------------------------------------------------------------------
