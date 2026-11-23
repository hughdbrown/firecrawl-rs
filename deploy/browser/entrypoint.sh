#!/bin/sh
# Start headless Chromium behind the egress proxy and expose DevTools on the isolated network.
set -eu

: "${FC_PROXY:?FC_PROXY (the fc-egress proxy URL) is required; Chromium never starts without it}"

# Chromium binds DevTools to loopback only; relay it to the isolated interface for the gateway.
socat TCP-LISTEN:9223,fork,reuseaddr TCP:127.0.0.1:9222 &

# shellcheck disable=SC2086  # FC_CHROMIUM_EXTRA_ARGS is a deliberate word-split list
exec chromium \
    --headless=new \
    --no-sandbox \
    --disable-gpu \
    --disable-dev-shm-usage \
    --remote-debugging-port=9222 \
    --user-data-dir=/data/profile \
    --proxy-server="${FC_PROXY}" \
    --proxy-bypass-list="<-loopback>" \
    --force-webrtc-ip-handling-policy=disable_non_proxied_udp \
    --webrtc-ip-handling-policy=disable_non_proxied_udp \
    --disable-quic \
    --disable-background-networking \
    --disable-component-update \
    --disable-sync \
    --disable-default-apps \
    --no-first-run \
    --no-default-browser-check \
    --hide-scrollbars \
    --mute-audio \
    ${FC_CHROMIUM_EXTRA_ARGS:-} \
    about:blank
