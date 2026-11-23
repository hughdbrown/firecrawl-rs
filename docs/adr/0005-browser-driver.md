# ADR 0005: Browser driver — a small hand-written CDP client

Status: accepted (2026-11-22)

## Context

`PROMPT.md` §4 names `chromiumoxide` as the primary choice for driving Chromium. The browser
here is never a local child process: it is a remote DevTools endpoint behind the egress
gateway (ADR 0004). The engine needs about thirty protocol methods, per-request `Fetch`
interception with our own policy, and (M12) a raw CDP WebSocket proxy.

## Decision

`fc-browser` talks CDP directly over `tokio-tungstenite` (`src/cdp.rs`): request/response
correlation, per-call timeouts, flattened sessions and an event broadcast. Everything above it
is written against the `Page` / `BrowserBackend` traits, which have a scripted fake for unit
tests.

## Why not chromiumoxide

- It adds a large generated protocol crate to every build for methods we don't call.
- Its process launcher and fetcher are unused here, since launch is owned by the isolation
  layer.
- M12 must proxy raw CDP anyway, so a second code path through a typed client buys little.

## Honest limits of this record

No side-by-side spike of `chromiumoxide` was run (§10 asks for two candidates where quality
matters). The choice rests on the reasons above and on the engine passing its real-Chromium
suites. If the hand-written client becomes a maintenance burden, the `Page` trait is the seam
to swap it behind.
