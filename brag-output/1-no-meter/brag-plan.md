# Brag Plan: ferrocrawl — Web scraping, without the meter

## What is this app?
A self-hosted, credit-free web scraping service written in Rust that speaks the Firecrawl v2 API.

## The angle
The value is the migration cost: zero. Keep the Firecrawl client you already have, change the base URL, and the credit meter is gone.

## Hook (first 2-3 seconds)
"Web scraping, without the meter." with "self-hosted · credit-free" under it.

## User flow worth showing
Change one line in the Python SDK call -> run `ferrocrawl scrape https://example.com` -> Markdown on stdout.

## Outro / punchline
ferrocrawl. "Self-hosted. Credit-free. Written in Rust." Fine print: independent, not affiliated with Firecrawl.

## Tone
- Preset: default
- Creative direction: terminal-native, rust on iron; the product's own commands and output do the talking.

## Format: landscape — 1920x1080
## Duration: 22.5s

## Visual identity (the project has no UI stylesheet; look taken from its world: a terminal, and "ferro" = iron/rust)
- Background: #14110F
- Text: #F2E9DC
- Accent: #F0793A (rust), ok-green #9BCB74
- Display font: Archivo Black
- Body font: IBM Plex Mono (Inter for the menu mock)
- Strongest visual element: the terminal running the real `ferrocrawl` command

## Audio direction
- Music: happy-beats-business-moves vol-9 (114.8 BPM), fade out 1.5s under the logo.
- Music cue guidance: bundled preset read; locks listed per scene and marked `// beat-locked` / `// beat-grid` in build.mjs.
- Audio-reactive treatment: subtle; the rust glow's opacity follows music RMS (baked at build time). No visualizer graphics.
- SFX posture: sparse; soft drops on sequential items, one soft impact on the logo, a mouse click where a click is shown. No typing sounds over the music.

## Storyboard

### Scene 1 — Hook — 3.18s
Headline, then the two README adjectives. Line 2 on beat 1.07.

### Scene 2 — The one-line swap — 5.26s
README 'Moving from Firecrawl' Python row: old call struck through, new call with api_url in rust. Locks: 3.70, 6.34.

### Scene 3 — It runs — 6.84s
Typed command, then the real captured output (Scrape ID + example.com text). Caption 'Clean Markdown out. No server needed.' Locks: 10.54, 12.65.

### Scene 4 — Clients — 3.68s
Five chips, one per beat (15.81-17.91), set holds 0.8s: Python SDK, JS/TS SDK, Firecrawl CLI, MCP server, REST.

### Scene 5 — Outro — 3.54s
Logo, tagline, disclaimer.
