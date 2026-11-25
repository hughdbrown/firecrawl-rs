# Documents and media (M7, M17)

`POST /v2/parse`, `GET /v2/parse/formats`, document and image URLs in scrape, crawl, batch scrape
and search, and the `audio` / `video` formats. Contract: `spec/raw/v2-openapi.json` (`/parse`,
`/parse/formats`, the `parsers` option, `Document.pages`, `Document.blocks`, `Document.audio`,
`Document.video`) and `spec/raw/features-parse.mdx`.

## Quick start

```text
ferrocrawl parse report.pdf                 # the CLI; `--json` prints the API response
just ocr-models                             # optional: the two OCR models (12 MB) into data/ocr-models
just images                                 # optional: builds ferrocrawl-media (yt-dlp + ffmpeg) too
ferrocrawl doctor                           # reports "document parser", "ocr" and "media"; for a server
                                            # with its own directory, add its --config
```

The MCP tool is `firecrawl_parse` (`filePath`, plus the scrape options). Text documents work with
no setup. Images and scanned PDFs need an OCR engine; audio and video need a container runtime.

## Formats

`GET /v2/parse/formats` lists every format with `available`: false for the image formats while no
OCR engine is usable, so the list says what can be parsed right now.

| Kind | Formats |
|---|---|
| document | `pdf`, `docx` (`.docm`), `doc`, `odt`, `ods`, `odp`, `rtf`, `xlsx` (`.xlsm`), `xls`, `xlsb`, `pptx` (`.pptm`), `ppt`, `epub`, `csv`, `txt`, `md`, `html` |
| image (OCR) | `png`, `jpg`, `jp2`, `tiff`, `gif`, `bmp`, `webp`, `avif` |

A file's kind is decided by its leading bytes first, then its content type, then (only when the
content type says nothing, such as `application/octet-stream`) its extension. An HTML error page
behind a `.pdf` URL is treated as the web page it is.

## `POST /v2/parse`

Multipart: one `file` part and an optional JSON `options` part, in either order; other parts are
ignored. The result is the scrape `Document`, with `metadata.sourceFile` set to the file's base name.

- `formats`: `markdown` (default), `html`, `rawHtml`, `links`, `images`, `rawBase64`, `attributes`,
  `highlights`, and the model formats `summary`, `json`, `question`, `product` and `menu`, which
  read the document's Markdown exactly as they read a page's (`[llm]` must be configured).
  `screenshot`, `changeTracking`, `branding`, `audio` and `video` are refused, as are
  `actions`, `waitFor`, `mobile`, `location`, `profile` and any `proxy` but `basic` / `auto` (400,
  worded as the pinned SDKs word their own refusals). `maxAge`, `minAge`, `storeInCache` and
  `lockdown` are accepted and have no effect: an upload is never fetched or cached.
- `parsers`: `[{"type": "pdf", "mode": "fast" | "auto" | "ocr", "maxPages", "pages", "blocks",
  "pageMarkers"}]`. `[]` turns parsing off and returns the file as `rawBase64`. The upload schema
  has no image entry, so any list that keeps a parser keeps image OCR.
- `timeout`: 1 to 300000 ms, 30000 by default. It bounds parsing; the parser process is killed at
  the deadline (408 `SCRAPE_TIMEOUT`).
- `onlyMainContent`, `includeTags`, `excludeTags` apply to HTML uploads, which go through the page
  pipeline. `redactPII`, in every mode, covers the Markdown, every page and every block (block
  spans become null). `checkPromptInjection` and `onlyCleanContent` work as for pages.
- Uploads up to 1 MB stay in memory. Larger ones are streamed to a private temporary file, removed
  when the response is sent. A `zeroDataRetention` upload never touches the disk; because the
  options may arrive after the file, a file received before its options is kept in memory too.
- Nothing about the content is stored. The response's `metadata.scrapeId` is recorded with its
  owner (so feedback can refer to it) and `GET /v2/scrape/{id}` answers 404 for everyone. Under
  `zeroDataRetention` not even the ID is recorded.

| Problem | Answer |
|---|---|
| not multipart, no `file`, two `file` or `options` parts, empty file, bad options | 400 `BAD_REQUEST` |
| unrecognized, malformed or encrypted file | 400 `BAD_REQUEST` |
| over `max_upload_bytes`, or a parsing budget exceeded | 413 `PAYLOAD_TOO_LARGE` |
| `mode: "fast"` on a PDF with no text | 422 `UNPROCESSABLE_ENTITY` |
| OCR needed and no engine usable | 503 `SERVICE_UNAVAILABLE` (never an empty result) |
| upload stalls longer than `fetch.timeouts_ms.body_idle`, or parsing passes `timeout` | 408 |
| `max_concurrent_uploads` in progress for `fetch.timeouts_ms.queue` | 429 `CONCURRENCY_LIMIT_REACHED` |

## Documents behind URLs

Scrape, crawl, batch scrape and the pages search scrapes all parse document and image responses
the same way, with the request's `parsers` (`pdf` and `image` are on by default).

- A PDF's `metadata.numPages` / `totalPages`, `pages` and `blocks` are returned and kept with the
  job like any other field.
- `parsers` without `pdf` returns a PDF as `rawBase64`. An image whose parser is off, or a file no
  parser handles, is `UNSUPPORTED_SITE` unless `rawBase64` was requested.
- `metadata.provider` is `document`. Documents add no links to crawl discovery.
- The cache holds the fetched file, not its parse, so a hit is parsed again with the new request's
  `parsers`.
- A URL that names a document is never sent to the browser because of `waitFor` (the browser would
  download it instead of rendering it).
- Model formats and model redaction read the parsed text, and `/v2/extract` reads documents with
  its `scrapeOptions.parsers`.

## Parser processes

Each document is parsed in its own `ferrocrawl parse-worker` process (a hidden subcommand), so a
hung or runaway parser can be killed: at the request deadline, on cancellation of its job, and when
the server shuts down. The whole process group is killed, which covers tesseract.

- At most `budgets.max_parser_processes` run at once; a request waits `fetch.timeouts_ms.queue` for
  a slot, then fails with 429.
- The worker gets no environment but `PATH`, reads the document from stdin, and then lowers its
  limits: no new file descriptors, no file writes, no core dump, CPU seconds bounded by the
  deadline and `budgets.max_parser_memory_bytes` of address space. With tesseract,
  which needs pipes to its child, the descriptor limit is 64 and file writes stay possible.
- The kernel enforces the memory limit (`RLIMIT_AS`) on Linux and macOS, so one allocation over it
  fails at once and the parse is `422`. On Linux it covers the whole process. macOS refuses a limit
  below what is already mapped, so there it is what the parse may add. A worker that can't set the
  limit refuses to parse. The PDF library has no decompression limit of its own: a nested-filter
  PDF bomb is stopped by this limit only, after it used that much.
- These are resource limits, not a security sandbox (see Deviations).
- A crash, garbage output or an output flood is a failed parse, never a hang or a panic.
- The admin listener's `/metrics` has the gauges `ferrocrawl_parser_processes` and
  `ferrocrawl_media_extractions`: parses and extractions running right now.
- A `Scraper` built without `with_documents` (tests, embedders) parses in-process with the same
  budgets but cannot kill a hung parser. `serve`, `mcp` and the in-process CLI all use the worker.

## OCR

`[ocr] engine = "ocrs"` (default, pure Rust) reads its two models from `ocr.model_dir`. Nothing
downloads them automatically: `just ocr-models [dir]` fetches them and checks their SHA-256.
`engine = "tesseract"` runs the installed binary with no shell, the image on stdin and a time limit.
With `mode: "auto"` only pages without embedded text are read by OCR.

## Audio and video

`formats: ["audio"]` gives an MP3 and `["video"]` the best-quality video, each as a signed URL that
expires in an hour (`storage.signed_url_ttl_secs`). The file is an artifact owned by the caller's
principal: the owner's key or the signed URL opens it, nothing else does.

```text
  yt-dlp ──proxy──▶ gateway (fc-egress, host allowlist) ──policy-checked──▶ the internet
    │ (internal network: no other route, no DNS)
  /work (volume) ──▶ ffmpeg (no network, local files only) ──▶ ferrocrawl
```

- Every connection yt-dlp opens (redirects, manifests, segments, API calls) is checked by the
  gateway against the egress policy and `media.allowed_hosts`. A blocked one fails the request with
  `URL_BLOCKED`; a page on a host outside the allowlist is `UNSUPPORTED_SITE` before anything runs.
- One gateway, network and volume per extraction, removed when it ends. What a killed ferrocrawl
  leaves behind is removed by the next extraction or browser start: everything carries the label
  of its process's lock file, and is removed once that process no longer exists on this host.
- Without a container runtime or the images, media formats fail with `BROWSER_EGRESS_UNAVAILABLE`
  and `doctor` says what to do. Nothing is ever downloaded outside the boundary.
- Media alone does not fetch the page. With other formats the page is scraped as usual.
- `zeroDataRetention` with a media format is refused (400) before any work: the files are stored
  artifacts. Media requests are not cached. Caller `headers` are not sent and a warning says so.
- Other errors: `PAYLOAD_TOO_LARGE` (`media.max_bytes`), `SCRAPE_TIMEOUT`,
  `CONCURRENCY_LIMIT_REACHED` (`media.max_concurrent`), `UNPROCESSABLE_ENTITY` (the download could
  not be converted), `BAD_GATEWAY`.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `budgets.max_upload_bytes` | 52428800 | largest `/v2/parse` file |
| `budgets.max_concurrent_uploads` | 8 | uploads being received at once |
| `budgets.max_parser_processes` | 4 | parser processes at once |
| `budgets.max_parser_memory_bytes` | 4294967296 | address space of one parser (see Parser processes) |
| `budgets.max_document_expanded_bytes` | 268435456 | bytes inflated out of one Office, OpenDocument or EPUB file |
| `budgets.max_pdf_pages` | 2000 | pages parsed, whatever `maxPages` asks |
| `budgets.max_screenshot_pixels` | 50000000 | also the largest decoded image |
| `ocr.engine` | `ocrs` | `ocrs` or `tesseract` |
| `ocr.model_dir` | `./data/ocr-models` (the user data directory for the service) | the `ocrs` models |
| `ocr.tesseract`, `ocr.languages` | `tesseract`, `eng` | binary and `+`-joined language codes |
| `media.image` | `ferrocrawl-media:latest` | image holding yt-dlp and ffmpeg |
| `media.yt_dlp`, `media.ffmpeg` | `yt-dlp`, `ffmpeg` | commands inside that image |
| `media.allowed_hosts` | YouTube, Vimeo, Dailymotion, SoundCloud and their CDNs | hosts (and subdomains) media may come from |
| `media.max_bytes` | 536870912 | largest file downloaded or produced |
| `media.max_duration_secs` | 300 | longest extraction, whatever `timeout` asks |
| `media.max_concurrent` | 2 | extractions at once |

Fixed limits: 10000 archive entries, 2000000 spreadsheet cells, nesting depth 256.

## Deviations

- **Parser isolation is a killable process with resource limits, not a sandbox** (C-110). §2.15.6 asks for
  a process boundary so that parsers can be terminated, which this is. Native parser code could
  still open files the server's user can read. Nothing here widens fetch scope: a parser has no
  network client.
- **`media.yt_dlp` and `media.ffmpeg` name commands inside the media image** (C-111), not host binaries
  (§5 does not say which). The host's copies are never run, because only the container gives the
  enforced egress boundary M17 requires.
- **`/v2/parse` results are not retrievable later.** The contract has no endpoint for that; only
  the ID's owner is recorded.

## Tests

| What | Where |
|---|---|
| endpoint: shapes, errors, limits, timeouts, ZDR, ownership | `crates/fc-server/tests/parse.rs` |
| documents in scrape, cache, budgets, redaction | `crates/fc-scrape/tests/documents.rs` |
| documents in crawl, batch and extract, model formats, the gauges, cancellation kills the parser | `crates/fc-server/tests/document_jobs.rs` |
| documents and media in search results | `crates/fc-server/tests/search.rs`, `media.rs` |
| worker pool: kill, bounds, environment, floods | `crates/fc-docparse/tests/pool.rs` |
| the real worker process against the whole corpus | `crates/ferrocrawl/tests/parse_worker.rs` |
| CLI `parse` and MCP `firecrawl_parse` through the real binary | `crates/ferrocrawl/tests/mcp.rs` |
| media: signed URLs, ownership, ZDR, jobs | `crates/fc-server/tests/media.rs`, `crates/fc-scrape/tests/media.rs` |
| gateway allowlist | `crates/fc-egress/tests/proxy.rs` |

Gated:

| Command | What it needs | What it proves |
|---|---|---|
| `just test-ocr [dir]` | the models from `just ocr-models`; tesseract if installed | both engines read scans and images inside the worker |
| `just test-gated` (`FERROCRAWL_MEDIA_TESTS=1`) | Docker and `just images` | real yt-dlp and ffmpeg containers: a redirect to a private address, manifest segments on `169.254.169.254` and a segment on a host outside the allowlist are each blocked with a documented code; neither container has another way out |
| `just test-compat` | `uv`, `node` | the pinned Python and Node SDKs upload to `/v2/parse` and list formats |
