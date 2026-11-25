# syntax=docker/dockerfile:1
# The interact code sandbox: Node + Playwright, Python + Playwright and agent-browser.
# It runs with no network at all, no host mounts, a read-only root and dropped capabilities; its
# only channel is the frame protocol on stdin/stdout (docs/features/interact.md). No browser is
# installed: code drives the session's browser over the filtered CDP endpoint.
# Build:  docker build -t ferrocrawl-sandbox deploy/sandbox
FROM node:24-bookworm-slim
# Changes weekly (justfile), so a cached layer never keeps packages longer.
ARG PACKAGES_WEEK=unset
RUN : "$PACKAGES_WEEK" && apt-get update \
    && apt-get install -y --no-install-recommends bash ca-certificates curl jq python3 python3-pip tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10003 --no-create-home --home-dir /tmp/home sandbox
COPY requirements.txt /tmp/requirements.txt
RUN pip install --break-system-packages --no-cache-dir --require-hashes -r /tmp/requirements.txt \
    && rm /tmp/requirements.txt
WORKDIR /opt/runner
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund \
    && arch="$(uname -m | sed 's/x86_64/x64/;s/aarch64/arm64/')" \
    && mv "node_modules/agent-browser/bin/agent-browser-linux-${arch}" /usr/local/bin/agent-browser \
    && rm -rf node_modules/agent-browser/bin node_modules/.bin /root/.npm \
    && chmod 0755 /usr/local/bin/agent-browser
COPY --chmod=0644 runner/ ./
USER 10003
ENTRYPOINT ["/usr/bin/tini", "--", "node", "/opt/runner/shim.mjs"]
