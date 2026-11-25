# ADR 0004: Browser egress boundary (M0b)

Status: accepted (2026-11-22)

## Decision

Chromium runs only inside a container attached to an `--internal` (no route out) container
network. The only other member of that network is the `fc-egress` gateway, a dual-homed
container that runs the enforcing proxy. Chromium is started with
`--proxy-server=http://<gateway>:3128 --proxy-bypass-list=<-loopback>`, so even loopback
requests go to the proxy.

```text
ferrocrawl (host) ──127.0.0.1:published──▶ gateway ──forward──▶ browser:9223 (DevTools)
                                           gateway ◀──proxy───  browser (all page traffic)
                                           gateway ──policy-checked──▶ the internet
```

- The gateway resolves every name itself and connects only to addresses that pass the egress
  policy (`fc-policy`), so browser-side DNS (including DoH) never chooses a connection address.
- The network has no route out, so traffic that ignores the proxy (WebRTC UDP, raw sockets)
  has nowhere to go.
- ferrocrawl reaches DevTools through inbound forwards on the gateway. A forward drops
  connections arriving from the isolated network, so a page can't reach DevTools through it. It
  also drops every connection whose first request path does not start with the stack's 128-bit
  secret, because containers on the runtime's default bridge, containers that reach the host's
  loopback (Docker Desktop) and other local users can connect to it. A gateway image that is too
  old to check the secret does not start (run `just images`).
- CDP `Fetch` interception applies the same policy plus ad blocking inside the page. It is the
  second layer, never the only one.
- There is no configuration that starts Chromium outside this boundary. With no usable
  container runtime (`security.sandbox = "none"`, or Docker/Podman not running), browser-backed
  requests fail with `BROWSER_EGRESS_UNAVAILABLE` (503) and HTTP scraping keeps working.

## Evidence

`crates/fc-browser/tests/egress.rs`, run with a real Chromium 156 in Docker Desktop 29.6.1 on
macOS (aarch64):

```sh
just images
FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p fc-browser --run-ignored only
```

The page-level policy is deliberately permissive in these tests, so each block below is the
gateway's doing. A "canary" container with a private (RFC 1918) address on the runtime's
default bridge records every TCP connection and UDP datagram it receives.

| Case (PROMPT.md M0b) | How it is exercised | Result |
|---|---|---|
| Allowed fixture renders | navigate, read DOM and title | 200, rendered |
| Private-IP navigation | canary IP, `169.254.169.254`, `127.0.0.1` | `URL_BLOCKED` |
| Name resolving to `127.0.0.1` / `169.254.169.254` | gateway `/etc/hosts` entries `rebind.test`, `meta.test`; navigation and `fetch` | blocked |
| Redirect from a public page to a private address | fixture 307 → canary and → metadata | `URL_BLOCKED` |
| Private subresources | `<img>`, `<script>`, `fetch` (http and https) | all fail |
| `fetch` from a Web Worker | worker script fetches the canary | fails |
| WebSocket | `ws://` to the canary (control: `ws://` to the fixture works) | fails |
| WebRTC | `RTCPeerConnection` with a STUN server on the canary | no candidates, no datagram |
| DNS-over-HTTPS | DoH-style request to a private resolver; and Chromium forced into secure-DNS mode on a page-author resolver | blocked; rebind names still blocked |
| Destination's own view | canary hit log after all of the above | empty |
| DevTools from another container | ordinary container on the default bridge: the gateway's address and the published port, without the secret (control: with it) | dropped |
| Control | same canary, allowlisted in a second stack | reached, 200 |

The true rebinding sequence (a public answer followed by a private one) is covered at unit
level with a scripted resolver in `crates/fc-egress/tests/proxy.rs`; the real-browser test
shows the property that makes it hold: the proxy, not the browser, resolves.

In the forced-DoH run Chromium never contacted the configured DoH endpoint (0 hits): with a
proxy configured it leaves name resolution to the proxy. The claim verified is therefore
"browser-side DNS settings do not affect which address is connected to", not "Chromium's DoH
requests were observed and refused".

## Known limits

- **Chromium's own sandbox is off (`--no-sandbox`).** The default container seccomp profile
  forbids the namespace calls it needs. The container is the boundary instead: non-root user,
  `--cap-drop ALL`, `no-new-privileges`, pid and memory limits. A page that exploits the renderer therefore runs as that user and can
  read other pages of the same container (all sessions without a profile). Shipping a seccomp profile that
  re-enables the renderer sandbox is tracked for M22.
- **Chromium is Debian's.** `just images` (and `just deploy`) installs the current packages at
  least once a week, and refuses a Chromium older than `CHROMIUM_MIN` in
  `deploy/browser/Dockerfile`. `doctor` reports the version and warns when the image is more than
  two weeks old. Debian's arm64 package can be behind Google's stable release (156 against 158 on
  2026-11-25).
- **The host's own networks, and IPv6.** The gateway can't see the host's interfaces. It refuses
  IPv6 altogether, because a host's IPv6 networks are public and change; sites with both kinds of
  address are reached over IPv4, and IPv6-only sites by plain fetches only. An operator opts in by
  naming IPv6 networks in `security.target_allowlist_cidrs`, which then also exempts them from the
  private-network block (`2000::/3` is all public IPv6, the host's own networks included). The
  host's public IPv4 networks, if any, are passed when it starts; when the host joins another, the
  gateway is replaced before the next page opens with no other page open.
- **HTTPS refusals are not distinguishable from unreachable hosts** in the browser: both
  surface as a failed `CONNECT` tunnel (`BAD_GATEWAY`). Plain-HTTP refusals carry the
  `X-Ferrocrawl-Egress-Refusal` header and map to `URL_BLOCKED`. The scrape orchestrator
  pre-checks the URL and its DNS answer, so callers normally get `URL_BLOCKED` before the
  browser is asked.
- **Linux namespace back ends (`nsjail`, `bwrap`) are not built.** They are reported as
  unavailable. Docker or Podman covers Linux; a rootless network-namespace back end needs a
  user-mode network stack (slirp4netns/pasta) and is not started.
- **Stale stacks** left by a killed process are not swept yet (`doctor` work, M22). Containers
  and networks are labelled `ferrocrawl.instance=<id>`.
- Verified on Docker Desktop only. Podman and native Linux Docker use the same CLI calls but
  have not been run.
