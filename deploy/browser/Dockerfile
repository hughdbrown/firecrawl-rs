# syntax=docker/dockerfile:1
# Headless Chromium for ferrocrawl. It runs ONLY on an isolated (no-route-out) network whose
# single peer is the fc-egress gateway (ADR 0004).
# Build:  docker build -t ferrocrawl-browser deploy/browser
FROM debian:bookworm-slim
# The oldest Chromium with every fix Debian had published when this was last raised. Raising it
# also makes Docker install the current one instead of reusing a cached layer.
ARG CHROMIUM_MIN=156.0.8078.108
# Changes weekly (justfile), so a cached layer never keeps packages longer.
ARG PACKAGES_WEEK=unset
RUN : "$PACKAGES_WEEK" && apt-get update \
    && apt-get install -y --no-install-recommends \
        chromium socat tini ca-certificates \
        fonts-liberation fonts-dejavu-core fonts-noto-core fonts-noto-color-emoji \
    && dpkg --compare-versions "$(dpkg-query -W -f '${Version}' chromium)" ge "$CHROMIUM_MIN" \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10002 --create-home --home-dir /home/browser browser \
    && mkdir -p /data/profile && chown -R browser:browser /data
COPY --chmod=0755 entrypoint.sh /usr/local/bin/entrypoint.sh
USER 10002
ENV HOME=/home/browser
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]
