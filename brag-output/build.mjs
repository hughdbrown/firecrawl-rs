// Generates the three brag compositions. Run: node build.mjs
// Scene timings are snapped to the bundled music cue presets (see each brag-plan.md).
import { mkdirSync, writeFileSync, copyFileSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const SKILL = process.env.BRAG_SKILL_DIR ?? `${process.env.HOME}/.claude/skills/brag`;

const CSS = `
#root{position:absolute;inset:0;background:#14110F;color:#F2E9DC;font-family:'IBM Plex Mono',monospace;overflow:hidden}
.glow{position:absolute;left:260px;top:-160px;width:1400px;height:1400px;border-radius:50%;background:radial-gradient(circle,rgba(224,102,43,.42),rgba(224,102,43,0) 65%)}
.stage{position:absolute;inset:0;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:52px;padding:108px 160px}
.h{font-family:'Archivo Black',sans-serif;font-size:124px;line-height:1.06;text-align:center;letter-spacing:-0.02em}
.h2{font-family:'Archivo Black',sans-serif;font-size:68px;line-height:1.15;text-align:center}
.logo{font-family:'Archivo Black',sans-serif;font-size:190px;letter-spacing:-0.03em}
.sub{font-size:44px;color:#C9BCAB;text-align:center}
.fine{font-size:34px;color:#A89B8B;text-align:center}
.acc{color:#F0793A}
.ok{color:#9BCB74}
.dim{color:#A89B8B}
.term{width:1560px;background:#0B0908;border:2px solid #3A322C;border-radius:22px}
.bar{height:60px;background:#221D19;border-radius:20px 20px 0 0;display:flex;align-items:center;gap:14px;padding:0 26px}
.dot{width:18px;height:18px;border-radius:50%;background:#4A4038}
.body{padding:44px 52px 52px;font-size:40px;line-height:1.65}
.line{white-space:pre;display:block}
.type{display:inline-block;white-space:pre}
.rows{display:flex;flex-direction:column;gap:26px;width:1500px}
.row{display:flex;justify-content:space-between;align-items:center;background:#1D1815;border:2px solid #3A322C;border-radius:18px;padding:26px 40px;font-size:42px}
.chips{display:flex;gap:28px;flex-wrap:wrap;justify-content:center}
.chip{border:3px solid #F0793A;border-radius:999px;padding:20px 44px;font-size:44px}
.menubar{position:absolute;left:0;top:0;right:0;height:64px;background:#221D19;display:flex;align-items:center;justify-content:flex-end;gap:40px;padding:0 60px;font-size:28px;color:#C9BCAB}
.menu{position:absolute;right:230px;top:90px;width:820px;background:#1D1815;border:2px solid #3A322C;border-radius:18px;padding:16px;font-family:'Inter',sans-serif;font-size:44px}
.mi{padding:14px 24px;border-radius:10px}
.mh{font-size:30px;color:#A89B8B;padding:14px 24px 4px}
.cursor{position:absolute;left:0;top:0}
`;

// Timeline helpers available inside every scene script.
const HELPERS = `
const tl = gsap.timeline({ paused: true });
const inn = (s, t, d = 0.2) => tl.fromTo(s, { opacity: 0, filter: "blur(10px)" }, { opacity: 1, filter: "blur(0px)", duration: d, ease: "power4.out" }, t);
const rise = (s, t) => tl.fromTo(s, { opacity: 0, y: 40 }, { opacity: 1, y: 0, duration: 0.5, ease: "expo.out" }, t);
const type = (s, t, d) => { const n = document.querySelector(s).textContent.length; tl.fromTo(s, { clipPath: "inset(0 100% 0 0)" }, { clipPath: "inset(0 0% 0 0)", duration: d, ease: "steps(" + n + ")" }, t); };
const leave = (s, t) => tl.to(s, { opacity: 0, filter: "blur(8px)", duration: 0.2, ease: "power3.in" }, t);
`;

const term = (id, lines) =>
  `<div class="term" id="${id}"><div class="bar"><span class="dot"></span><span class="dot"></span><span class="dot"></span></div><div class="body">${lines}</div></div>`;
const outro = (p, tagline, fine) => ({
  html: `<div class="logo" id="${p}-logo">ferro<span class="acc">crawl</span></div><div class="sub" id="${p}-tag">${tagline}</div><div class="fine" id="${p}-fine">${fine}</div>`,
  js: `tl.fromTo("#${p}-logo",{opacity:0,scale:1.12,filter:"blur(14px)"},{opacity:1,scale:1,filter:"blur(0px)",duration:0.45,ease:"expo.out"},0.05);
inn("#${p}-tag",0.7); inn("#${p}-fine",1.0);`,
});

const SFX = {
  drop: ["interface/drop_001.ogg", "interface/drop_002.ogg", "interface/drop_003.ogg"],
  hit: "impact/impactSoft_medium_001.ogg",
  click: "ui/mouseclick1.ogg",
};

const videos = [
  {
    slug: "1-no-meter",
    music: "happy-beats-business-moves-vol-9-by-ende-dot-app.mp3",
    audio: "v9.json",
    volume: 0.32,
    duration: 22.5,
    scenes: [
      {
        id: "a1", start: 0, dur: 3.18,
        html: `<div class="h"><span id="a1-l1">Web scraping,</span><br><span id="a1-l2" class="acc">without the meter.</span></div><div class="sub" id="a1-sub">self-hosted · credit-free</div>`,
        js: `inn("#a1-l1",0.25); inn("#a1-l2",1.07); /* beat-grid: 1.07s */ inn("#a1-sub",1.59);`,
      },
      {
        id: "a2", start: 3.18, dur: 5.26,
        html: `<div class="h2" id="a2-h">Keep your client. Change the base URL.</div>${term("a2-t",
          `<span class="line dim"># Python SDK</span><span class="line" id="a2-old">Firecrawl(api_key="fc-...")</span><span class="line" id="a2-new">Firecrawl(api_key="fc-local",</span><span class="line acc" id="a2-url">          api_url="http://127.0.0.1:3002")</span>`)}`,
        js: `inn("#a2-h",0.15); rise("#a2-t",0.3);
inn("#a2-old",0.52); // beat-locked: 3.70s
tl.to("#a2-old",{opacity:0.45,textDecoration:"line-through",duration:0.2},2.1);
inn("#a2-new",2.3); tl.set("#a2-new",{opacity:0},0);
tl.set("#a2-url",{opacity:0},0); inn("#a2-url",3.16,0.25); // beat-locked: 6.34s`,
      },
      {
        id: "a3", start: 8.44, dur: 6.84,
        html: `${term("a3-t",
          `<span class="line"><span class="acc">$ </span><span class="type" id="a3-cmd">ferrocrawl scrape https://example.com</span></span><span class="line dim" id="a3-o1">Scrape ID: 01a22fe4-1f13-73c2-8dce-d1d09fa1b13a</span><span class="line" id="a3-o2">This domain is for use in documentation examples</span><span class="line" id="a3-o3">without needing permission. This is not a service;</span><span class="line" id="a3-o4">avoid relying on it for testing and monitoring purposes.</span>`)}<div class="sub" id="a3-cap">Clean Markdown out. <span class="acc">No server needed.</span></div>`,
        js: `rise("#a3-t",0); type("#a3-cmd",0.4,1.2);
tl.set(["#a3-o1","#a3-o2","#a3-o3","#a3-o4","#a3-cap"],{opacity:0},0);
inn("#a3-o1",2.1,0.1); // beat-locked: 10.54s
inn("#a3-o2",2.25,0.1); inn("#a3-o3",2.35,0.1); inn("#a3-o4",2.45,0.1);
inn("#a3-cap",4.21); // beat-locked: 12.65s`,
      },
      {
        id: "a4", start: 15.28, dur: 3.68,
        html: `<div class="h2" id="a4-h">Point what you already run at it</div><div class="chips">${["Python SDK", "JS/TS SDK", "Firecrawl CLI", "MCP server", "REST"].map((c, i) => `<span class="chip" id="a4-c${i}">${c}</span>`).join("")}</div>`,
        // beat-grid: chips at 15.81, 16.34, 16.86, 17.38, 17.91 — short labels, full set then holds 0.8s
        js: `inn("#a4-h",0.1); [0.53,1.06,1.58,2.10,2.63].forEach((t,i)=>tl.fromTo("#a4-c"+i,{opacity:0,scale:0.8},{opacity:1,scale:1,duration:0.3,ease:"back.out(1.4)"},t));`,
      },
      { id: "a5", start: 18.96, dur: 3.54, last: true, ...outro("a5", "Self-hosted. Credit-free. Written in Rust.", "An independent implementation. Not affiliated with Firecrawl.") },
    ],
    sfx: [[15.81, "drop", 0], [16.86, "drop", 1], [17.91, "drop", 2], [18.98, "hit"]],
  },
  {
    slug: "2-agents",
    music: "happy-beats-business-moves-vol-11-by-ende-dot-app.mp3",
    audio: "v11.json",
    volume: 0.32,
    duration: 23.7,
    scenes: [
      {
        id: "b1", start: 0, dur: 3.7,
        html: `<div class="h"><span id="b1-l1">Give your agent</span><br><span id="b1-l2" class="acc">the web.</span></div><div class="sub" id="b1-sub">on your own machine</div>`,
        js: `inn("#b1-l1",0.3); tl.fromTo("#b1-l2",{opacity:0,scale:1.25,filter:"blur(12px)"},{opacity:1,scale:1,filter:"blur(0px)",duration:0.35,ease:"expo.out"},1.6); // beat-locked: 1.60s
inn("#b1-sub",2.3);`,
      },
      {
        id: "b2", start: 3.7, dur: 5.26,
        html: `<div class="h2" id="b2-h">One command.</div>${term("b2-t",
          `<span class="line"><span class="acc">$ </span><span class="type" id="b2-cmd">claude mcp add ferrocrawl -- ferrocrawl mcp</span></span><span class="line dim" id="b2-o"># stdio; no server needed</span>`)}`,
        js: `inn("#b2-h",0.15); rise("#b2-t",0.2); type("#b2-cmd",0.5,1.5);
tl.set("#b2-o",{opacity:0},0); inn("#b2-o",2.1); // beat-locked: 5.80s`,
      },
      {
        id: "b3", start: 8.96, dur: 6.85,
        html: `<div class="rows">${[["firecrawl_search", "finds pages"], ["firecrawl_map", "lists a site's URLs"], ["firecrawl_scrape", "reads one page"], ["firecrawl_crawl", "reads many pages of a site"]].map(([n, d], i) => `<div class="row" id="b3-r${i}"><span><span class="ok">✓ </span>${n}</span><span class="dim">${d}</span></div>`).join("")}</div><div class="sub" id="b3-cap">Compatible with Firecrawl. <span class="acc">No account, no credits.</span></div>`,
        // beat-grid: rows at 9.50, 10.54, 11.60, 12.65 (every other beat: readable text)
        js: `[0.54,1.58,2.64,3.69].forEach((t,i)=>tl.fromTo("#b3-r"+i,{opacity:0,x:-60},{opacity:1,x:0,duration:0.4,ease:"expo.out"},t));
tl.set("#b3-cap",{opacity:0},0); inn("#b3-cap",4.74);`,
      },
      {
        id: "b4", start: 15.81, dur: 4.21,
        html: `<div class="h2" id="b4-h" style="margin-top:440px">Or one click in the menu bar.</div>`,
        extra: `<div class="menubar"><span class="acc">◆ Ferrocrawl</span><span>Mon 9:41</span></div><div class="menu" id="b4-menu"><div class="mh">Connect an AI Agent</div><div class="mi" id="b4-add">Add to Claude Code <span class="ok" id="b4-ok">✓</span></div><div class="mi">Copy MCP JSON Configuration</div><div class="mh">Service</div><div class="mi">Open Log</div><div class="mi">Edit Config File</div></div><svg class="cursor" id="b4-cur" width="44" height="60" viewBox="0 0 22 30"><path d="M1 1v24l6-6 4 9 4-2-4-9h9z" fill="#F2E9DC" stroke="#14110F" stroke-width="1.5"/></svg>`,
        js: `tl.fromTo("#b4-menu",{opacity:0,y:-20},{opacity:1,y:0,duration:0.3,ease:"expo.out"},0.2); inn("#b4-h",0.5);
tl.set("#b4-ok",{opacity:0},0);
tl.fromTo("#b4-cur",{x:900,y:820,opacity:1},{x:1500,y:205,duration:1.1,ease:"power2.inOut"},0.8);
tl.to("#b4-add",{backgroundColor:"#F0793A",color:"#14110F",duration:0.1},2.0);
tl.to("#b4-cur",{scale:0.8,duration:0.06,yoyo:true,repeat:1},2.1); // beat-locked: 17.91s
tl.to("#b4-ok",{opacity:1,color:"#14110F",duration:0.15},2.3);
tl.to(["#b4-menu","#b4-cur"],{opacity:0,duration:0.2},3.98);`,
      },
      { id: "b5", start: 20.02, dur: 3.68, last: true, ...outro("b5", "No account. No credits.", "Scrape, map, crawl and search for AI agent sessions.") },
    ],
    sfx: [[9.5, "drop", 0], [10.54, "drop", 1], [11.6, "drop", 2], [12.65, "drop", 0], [17.91, "click"], [20.04, "hit"]],
  },
  {
    slug: "3-says-no",
    music: "happy-beats-business-moves-vol-12-by-ende-dot-app.mp3",
    audio: "v12.json",
    volume: 0.2,
    duration: 22.37,
    scenes: [
      {
        id: "c1", start: 0, dur: 3.27,
        html: `<div class="h"><span id="c1-l1">A scraper</span><br><span id="c1-l2" class="acc">that says no.</span></div>`,
        js: `inn("#c1-l1",0.3); inn("#c1-l2",1.64); // beat-grid: 1.64s`,
      },
      {
        id: "c2", start: 3.27, dur: 5.47,
        html: `${term("c2-t",
          `<span class="line"><span class="acc">$ </span><span class="type" id="c2-cmd">ferrocrawl agent "do my research"</span></span><span class="line acc" id="c2-o1">error [FEATURE_NOT_IMPLEMENTED]: \`endpoint /v2/agent\`</span><span class="line acc" id="c2-o2">is not implemented in this ferrocrawl build</span>`)}<div class="sub" id="c2-cap">Not built? It says so. <span class="acc">Never a fake success.</span></div>`,
        js: `rise("#c2-t",0); type("#c2-cmd",0.4,1.3);
tl.set(["#c2-o1","#c2-o2","#c2-cap"],{opacity:0},0);
inn("#c2-o1",2.07,0.1); inn("#c2-o2",2.17,0.1); // beat-grid: 5.34s
inn("#c2-cap",2.74); // beat-grid: 6.00s`,
      },
      {
        id: "c3", start: 8.74, dur: 6.55, // beat-locked: scene cut at 8.74s
        html: `<div class="rows">${[["robots.txt", "obeyed"], ["user agent", "honest"], ["CAPTCHAs", "not solved"], ["browser fingerprints", "not spoofed"]].map(([n, d], i) => `<div class="row" id="c3-r${i}"><span>${n}</span><span class="acc">${d}</span></div>`).join("")}</div>`,
        // beat-grid: rows at 9.29, 10.37, 11.46, 12.55 (every other beat), set holds 2.5s
        js: `[0.55,1.63,2.72,3.81].forEach((t,i)=>tl.fromTo("#c3-r"+i,{opacity:0,x:-60},{opacity:1,x:0,duration:0.4,ease:"expo.out"},t));`,
      },
      {
        id: "c4", start: 15.29, dur: 3.27,
        html: `<div class="h" id="c4-h" style="font-family:'IBM Plex Mono',monospace;font-weight:700;font-size:104px">unsafe_code: <span class="acc">forbidden</span></div><div class="sub" id="c4-sub">unwrap, expect, panic: denied</div>`,
        js: `inn("#c4-h",0.1); inn("#c4-sub",1.09); // beat-grid: 16.38s`,
      },
      { id: "c5", start: 18.56, dur: 3.81, last: true, ...outro("c5", "Politeness by default.", "Self-hosted, credit-free web scraping, written in Rust.") }, // beat-locked: 18.56s
    ],
    sfx: [[5.34, "drop", 1], [18.58, "hit"]],
  },
];

for (const v of videos) {
  const dir = join(here, v.slug, "composition");
  mkdirSync(join(dir, "compositions"), { recursive: true });
  const frames = JSON.parse(readFileSync(join(here, "audio-data", v.audio), "utf8")).frames;
  // Audio-reactive: the rust glow's opacity follows the music's RMS, baked into tweens at build time.
  const rms = (t) => { const w = frames.filter((f) => f.time >= t && f.time < t + 0.2); return w.reduce((a, f) => a + f.rms, 0) / (w.length || 1); };

  for (const s of v.scenes) {
    const keys = [];
    for (let t = 0; t < s.dur; t += 0.2) keys.push([+t.toFixed(2), +(0.3 + 0.6 * rms(s.start + t)).toFixed(3)]);
    writeFileSync(join(dir, "compositions", `${s.id}.html`), `<template>
<style>${CSS}</style>
<div id="root" data-composition-id="${s.id}" data-width="1920" data-height="1080">
<div class="glow" id="${s.id}-glow" data-layout-ignore></div>
<div class="stage" id="${s.id}-stage">${s.html}</div>
${s.extra ?? ""}
</div>
<script>
${HELPERS}
${s.js}
${JSON.stringify(keys)}.forEach(([t, o]) => tl.to("#${s.id}-glow", { opacity: o, duration: 0.2, ease: "none" }, t));
${s.last ? `tl.to({}, { duration: 0.01 }, ${s.dur - 0.01});` : `leave("#${s.id}-stage", ${(s.dur - 0.22).toFixed(2)});`}
window.__timelines["${s.id}"] = tl;
</script>
</template>
`);
  }

  const audio = [`<audio id="music" data-start="0" data-duration="${v.duration}" data-track-index="10" data-volume="${v.volume}" data-fade-in="0.3" data-fade-out="1.5" src="assets/music/${v.music}"></audio>`];
  mkdirSync(join(dir, "assets/music"), { recursive: true });
  copyFileSync(join(SKILL, "assets/music", v.music), join(dir, "assets/music", v.music));
  v.sfx.forEach(([t, kind, i], n) => {
    const rel = Array.isArray(SFX[kind]) ? SFX[kind][i] : SFX[kind];
    mkdirSync(join(dir, "assets/sfx", dirname(rel)), { recursive: true });
    copyFileSync(join(SKILL, "assets/sfx", rel), join(dir, "assets/sfx", rel));
    audio.push(`<audio id="sfx-${n}" data-start="${t}" data-duration="1" data-track-index="${11 + n}" data-volume="0.6" src="assets/sfx/${rel}"></audio>`);
  });

  writeFileSync(join(dir, "index.html"), `<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=1920, height=1080" />
    <script src="https://cdn.jsdelivr.net/npm/gsap@3.15.0/dist/gsap.min.js"></script>
    <style>
      * { margin: 0; padding: 0; box-sizing: border-box; }
      html, body { margin: 0; width: 1920px; height: 1080px; overflow: hidden; background: #14110F; }
    </style>
  </head>
  <body>
    <div id="root" data-composition-id="main" data-start="0" data-duration="${v.duration}" data-width="1920" data-height="1080">
${v.scenes.map((s) => `      <div id="${s.id}" data-composition-id="${s.id}" data-composition-src="compositions/${s.id}.html" data-start="${s.start}" data-duration="${s.dur}" data-track-index="1" data-track-kind="graphics" data-width="1920" data-height="1080"></div>`).join("\n")}
      ${audio.join("\n      ")}
    </div>
    <script>
      window.__timelines["main"] = gsap.timeline({ paused: true });
    </script>
  </body>
</html>
`);
  for (const f of ["hyperframes.json", "package.json", "meta.json"]) {
    try { copyFileSync(join(process.env.PROBE, f), join(dir, f)); } catch {}
  }
  console.log("built", v.slug, v.scenes.reduce((a, s) => a + s.dur, 0).toFixed(2));
}
