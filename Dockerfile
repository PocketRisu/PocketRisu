# syntax=docker/dockerfile:1
# ------------------------------------------------------------------------------------------

FROM node:24-slim AS pnpm-base
WORKDIR /app
ENV PNPM_HOME="/pnpm"
ENV PATH="$PNPM_HOME/bin:$PNPM_HOME:$PATH"

COPY --from=ghcr.io/pnpm/pnpm:12.29.0 /opt/pnpm /opt/pnpm
RUN for bin in pnpm pn pnpx pnx; do ln -s "/opt/pnpm/$bin" "/usr/local/bin/$bin"; done

# ------------------------------------------------------------------------------------------

FROM pnpm-base AS build-tools
# better-sqlite3 requires native build tools on Node 24
RUN apt-get update && apt-get install -y --no-install-recommends python3 make g++ && rm -rf /var/lib/apt/lists/*

# ------------------------------------------------------------------------------------------

FROM build-tools AS deps
# dist/ is prebuilt in the builder stage, so the runtime image only needs the
# server's runtime dependency closure (~40MB) — not the full prod
# node_modules (~1GB). The dependency list and its lockfile are committed at
# scripts/portable/server-deps/; regenerating verifies the committed list
# still matches what the server actually requires, and the frozen install
# keeps transitive versions reproducible.
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
COPY server/node ./server/node
COPY scripts/portable ./scripts/portable
COPY scripts/updater.cjs ./scripts/updater.cjs
RUN node scripts/portable/gen-server-deps.cjs . /tmp/server-deps-check \
    && diff -q --strip-trailing-cr /tmp/server-deps-check/package.json scripts/portable/server-deps/package.json \
    && diff -q --strip-trailing-cr /tmp/server-deps-check/pnpm-workspace.yaml scripts/portable/server-deps/pnpm-workspace.yaml \
    && mkdir server-deps \
    && cp scripts/portable/server-deps/package.json scripts/portable/server-deps/pnpm-lock.yaml scripts/portable/server-deps/pnpm-workspace.yaml server-deps/
RUN --mount=type=cache,id=pnpm,target=/pnpm/store cd server-deps && pnpm install --prod --frozen-lockfile

# ------------------------------------------------------------------------------------------

FROM build-tools AS builder
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
COPY patches ./patches
# Install including dev deps before copying source so edits don't bust node_modules cache
RUN --mount=type=cache,id=pnpm,target=/pnpm/store pnpm install --frozen-lockfile
COPY . .
ENV NODE_OPTIONS="--max-old-space-size=4096"
RUN --mount=type=cache,id=pnpm,target=/pnpm/store pnpm build

# ------------------------------------------------------------------------------------------

FROM node:24-slim AS runtime
ARG TARGETARCH
ARG CLOUDFLARED_VERSION=2026.12.2
ARG CLOUDFLARED_SHA256_AMD64=758796d8fdea3c095a6899865e50a7a80b99d12d63a6e0e881ac14dcb1da51c2
ARG CLOUDFLARED_SHA256_ARM64=4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947
WORKDIR /app

# Install cloudflared for remote access tunnel support
RUN set -eu \
    && ARCH="${TARGETARCH:-$(dpkg --print-architecture)}" \
    && case "${ARCH}" in \
        amd64) CLOUDFLARED_SHA256="${CLOUDFLARED_SHA256_AMD64}" ;; \
        arm64) CLOUDFLARED_SHA256="${CLOUDFLARED_SHA256_ARM64}" ;; \
        *) echo "Unsupported ARCH: ${ARCH}" >&2; exit 1 ;; \
       esac \
    && apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && curl -fsSL "https://github.com/cloudflare/cloudflared/releases/download/${CLOUDFLARED_VERSION}/cloudflared-linux-${ARCH}" \
       -o /usr/local/bin/cloudflared \
    && echo "${CLOUDFLARED_SHA256}  /usr/local/bin/cloudflared" | sha256sum -c - \
    && chmod 0755 /usr/local/bin/cloudflared \
    && apt-get purge -y curl \
    && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/*

COPY package.json ./
COPY --from=deps /app/server-deps/node_modules /app/node_modules
COPY server/node ./server/node
COPY --from=builder /app/dist ./dist

ENV NODE_ENV=production
EXPOSE 6001

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD ["node", "-e", "const fs=require('fs'),n=Number(process.env.PORT),p=Number.isInteger(n)&&n>=1&&n<=65535?n:6001,raw=(process.env.HOST||'').trim(),h=!raw||raw==='0.0.0.0'?'127.0.0.1':raw==='::'?'::1':raw,ssl=fs.existsSync('server/node/ssl/certificate/server.key')&&fs.existsSync('server/node/ssl/certificate/server.crt');const go=(s,fb)=>{let d=0;const f=()=>{if(d)return;d=1;fb?go(false,false):process.exit(1)};const r=require(s?'https':'http').get({host:h,port:p,path:'/healthz',timeout:4000,rejectUnauthorized:false},res=>process.exit(res.statusCode===200?0:1));r.on('timeout',()=>{r.destroy();f()});r.on('error',f)};go(ssl,ssl)"]

CMD ["node", "server/node/server.cjs"]
