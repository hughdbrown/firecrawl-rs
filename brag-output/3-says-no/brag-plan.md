# Brag Plan: ferrocrawl — A scraper that says no

## What is this app?
A self-hosted, credit-free web scraping service written in Rust that speaks the Firecrawl v2 API.

## The angle
The brag is restraint. Unbuilt features return an explicit FEATURE_NOT_IMPLEMENTED, never a fake success; robots.txt is obeyed; CAPTCHAs are not solved; unsafe code is forbidden.

## Hook (first 2-3 seconds)
"A scraper / that says no."

## User flow worth showing
Run `ferrocrawl agent ...` (cut from scope) -> real error line -> the list of things it declines to do.

## Outro / punchline
ferrocrawl. "Politeness by default."

## Tone
- Preset: deadpan
- Creative direction: terminal-native, rust on iron; the product's own commands and output do the talking.

## Format: landscape — 1920x1080
## Duration: 22.37s

## Visual identity (the project has no UI stylesheet; look taken from its world: a terminal, and "ferro" = iron/rust)
- Background: #14110F
- Text: #F2E9DC
- Accent: #F0793A (rust), ok-green #9BCB74
- Display font: Archivo Black
- Body font: IBM Plex Mono (Inter for the menu mock)
- Strongest visual element: the terminal running the real `ferrocrawl` command

## Audio direction
- Music: happy-beats-business-moves vol-12 (110 BPM), quiet at 0.2, fade out 1.5s under the logo.
- Music cue guidance: bundled preset read; locks listed per scene and marked `// beat-locked` / `// beat-grid` in build.mjs.
- Audio-reactive treatment: subtle; the rust glow's opacity follows music RMS (baked at build time). No visualizer graphics.
- SFX posture: sparse; soft drops on sequential items, one soft impact on the logo, a mouse click where a click is shown. No typing sounds over the music.

## Storyboard

### Scene 1 — Hook — 3.27s
Two lines, second on beat 1.64.

### Scene 2 — The honest error — 5.47s
Typed command, then the real captured error text. Caption 'Not built? It says so. Never a fake success.'

### Scene 3 — Manners — 6.55s
Four rows on every other beat: robots.txt obeyed / user agent honest / CAPTCHAs not solved / browser fingerprints not spoofed. Scene cut locked to 8.74.

### Scene 4 — Lint policy — 3.27s
'unsafe_code: forbidden', 'unwrap, expect, panic: denied' (docs/STATUS.md).

### Scene 5 — Outro — 3.81s
Logo on the 18.56 strong cue.
