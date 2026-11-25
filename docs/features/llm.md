# LLM-backed features (M11)

The `fc-llm` library does the model work. This page covers how it is wired into the server.
Merging rules are in `docs/DESIGN.md`; contract disagreements are CONFLICTS C-040 to C-049.

## What is served

| Feature | Where |
|---|---|
| Formats `json`, `summary`, `question`, `query`, `product`, `menu` | scrape, batch, crawl, CLI (`-f`) |
| `changeTracking` with `modes: ["json"]` (schema and/or prompt) | scrape, batch, crawl |
| `onlyCleanContent`, `checkPromptInjection`, `redactPII` (`accurate`, `aggressive`) | scrape, batch, crawl, extract pages |
| Crawl `prompt`, `POST /v2/crawl/params-preview` | REST |
| `POST /v2/extract`, `GET /v2/extract/{id}` | REST, durable jobs |

Without `llm.enabled`, each of these returns 503 `SERVICE_UNAVAILABLE` naming the option, before
any fetch or job.

## Order of work on a page (`fc-scrape/src/llm.rs`)

1. Injection check on the page as fetched. A detection is 403 and no other model call is made.
2. Change comparison on the page's own Markdown.
3. Cleaning, then redaction.
4. LLM formats, highlights and change diffs, all from the cleaned and redacted text.
5. The change-tracking snapshot, last, so a failed request does not swallow a change.

The same code runs on cache hits (`lockdown` and `minAge` included), so a hit never skips a privacy
step. No browser page, fetch permit or transaction is held during a model call.

Redaction fails closed: if the model can't analyse all of the text, the request fails.

## Budgets and accounting

| Key | Default | Bounds |
|---|---|---|
| `budgets.max_llm_concurrency` | 2 | Model calls in flight, across all requests and jobs |
| `budgets.max_extract_urls` | 50 | Pages per extract job |
| `llm.max_context_tokens` | 16000 | Chunk size |
| `llm.max_output_tokens` | 4096 | Output per call |
| `llm.max_chunks` | 32 | Chunks per scrape format |
| `llm.max_extract_chunks` | 128 | Chunks per extract job |
| `llm.chunk_concurrency` | 4 | Chunk calls one operation issues at once |
| `llm.max_repair_attempts` | 1 | Repairs of malformed output |
| `llm.request_timeout_secs` | 300 | One model call |
| `llm.deadline_secs` | 300 | All model work of one scrape or preview (queueing included) |

An extract job is bounded by `fetch.timeouts_ms.job_deadline` instead of `llm.deadline_secs`.
Connection errors, 429 and 5xx are retried twice; timeouts are not. A dropped or cancelled request,
a cancelled job, the job deadline and shutdown all stop model calls in flight.

Tokens are reported as `metadata.tokensUsed` (a ferrocrawl extension) on documents and `tokensUsed`
on extract status. `/metrics` (admin) has `ferrocrawl_llm_requests_total`,
`ferrocrawl_llm_tokens_total{kind}` and `ferrocrawl_llm_in_flight`.

## Zero data retention

`zdr_safe = true` approves one exact `(base_url, model)` pair. The fingerprint is kept in the
database (`operator_state`, hashes only). If either part changes, the approval is lost, across
restarts, until the operator runs `ferrocrawl approve-zdr [endpoint]` (with the server's `--config`, if
it has one of its own) and restarts the server. An
unreadable ledger is an error, never a fresh approval. ZDR requests that need a model are rejected
with `details.code = "zdr_endpoint_not_approved"` before any fetch, and extract jobs are checked
again when they run. `onlyCleanContent` is never available under ZDR (documented).

The service client follows redirects only within the same service, so page content and prompts
never reach another host.

## Extract

- `urls` may contain `*` in the path or query. `https://a.example/blog/*` covers `/blog` and
  everything below it. Pages come from links, sitemaps (`ignoreSitemap` turns those off), the
  principal's URL history and, with `includeSubdomains` (default), the same registrable domain.
- Pages are read with the caller's `scrapeOptions`, always and only as Markdown; `formats` there has
  no effect. A page that can't be read (blocked, non-2xx, injection detected) is named in `warning`
  and the rest is extracted. If no page can be read, the job fails.
- The resolved URLs, the result, the terminal state and the webhook event are durable. An
  interrupted job runs again and produces one result; pages whose browser actions may have run are
  not repeated.
- `enableWebSearch` uses `fc_core::WebSearch`. Wire a provider with
  `state.jobs.set_web_search(...)`; `AppState::with_search` does this for the configured provider.
  The query is the first 500 characters of the caller's prompt; results are fetched through the
  ordinary egress policy. ZDR requires `search.zdr_safe` and never uses the fallback provider.
- Jobs end as `cancelled` through `ServerJobs::cancel`; the contract has no cancel route.

## Limitations

- `params-preview` never returns `maxDepth`, `deduplicateSimilarURLs`, `ignoreRobotsTxt` or
  `robotsUserAgent`: robots handling can't be derived, and the other two have no crawl option here.
- A resumed extract job repeats its page reads (usually from the cache) and its model calls.
- Widening crawl options are recognized in English prompts only. Prompts containing negation
  conservatively keep the narrow scope; set widening options explicitly for these or other languages.
- `query` accepts `prompt` and `mode: "freeform" | "directQuote"`, returning `answer`.
  A direct-quote response whose words are absent from the page carries a warning. `question` and
  `query` cannot be combined because both populate the same field.
- `creditsUsed` on documents stays 0; tokens are reported separately.
- `/v1/extract` is M19.

## Tests

- `fc-scrape/tests/llm.rs`, `fc-server/tests/{llm_options,extract,crawl_prompt}.rs`,
  `ferrocrawl/tests/llm.rs`, and unit tests beside the code.
- `just test-compat`: both pinned SDKs (json format, extract with their polling loops,
  params-preview) against a fake model.
- `just test-llm`: the real model named by `FERROCRAWL_LLM_MODEL` / `FERROCRAWL_LLM_BASE_URL`.
