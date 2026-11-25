# syntax=docker/dockerfile:1
# yt-dlp and ffmpeg for ferrocrawl's `audio` and `video` formats. yt-dlp runs ONLY on an isolated
# (no-route-out) network whose single peer is the fc-egress gateway; ffmpeg runs with no network.
# Build:  docker build -t ferrocrawl-media deploy/media
FROM debian:trixie-slim
# Sites change often; rebuild with --build-arg YT_DLP_VERSION=... to update.
ARG YT_DLP_VERSION=2026.10.26
# Changes weekly (justfile), so a cached layer never keeps packages longer.
ARG PACKAGES_WEEK=unset
RUN : "$PACKAGES_WEEK" && apt-get update \
    && apt-get install -y --no-install-recommends \
        python3 python3-pip ffmpeg quickjs coreutils ca-certificates \
    # `pin` is yt-dlp's own set of exactly pinned optional dependencies (crypto, websockets, ...).
    && pip install --break-system-packages --no-cache-dir "yt-dlp[pin]==${YT_DLP_VERSION}" \
    && apt-get purge -y python3-pip && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10003 --create-home --home-dir /home/media media \
    # A fresh named volume mounted here takes this ownership.
    && mkdir /work && chown media:media /work
USER 10003
WORKDIR /work
CMD ["yt-dlp", "--version"]
