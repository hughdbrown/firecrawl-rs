# Operations (draft)

## Running

`ferrocrawl serve` runs the API, the job runner and webhook delivery in one process on one SQLite
database. Run one server per database.

`ferrocrawl service start` runs the same server in the background for one user, with a log file,
a single-instance lock and, on macOS, a login item and a menu bar app: see
`docs/features/menubar.md`.

| Probe | Use |
|---|---|
| `GET /livez` | The process is up |
| `GET /readyz` | The database answers |
| `GET /metrics` on `server.admin_bind` | Prometheus metrics; never on the public listener |
| `ferrocrawl doctor --config <the server's file>` | Every dependency, including the browser boundary |

## Who may call it

Any web page the user opens can reach a server on loopback, so all listeners (API, metrics, and the links
of `mcp --transport http`) refuse what a page could send. Programs are not affected, except that:

- **`Host`** must be a loopback name, the bound address (any address literal, when bound to `0.0.0.0` or
  `::`), the host of `server.public_base_url` or `server.artifact_origin`, or in `server.allowed_hosts`.
  Otherwise the answer is 403. A server that clients address by a name of its own, also a container name,
  needs that name in one of these. The port doesn't matter, so forwarded ports work.
- **`Origin`**, which only browsers send, must be that of the page's own server or of
  `server.public_base_url`, or be in `server.allowed_origins`. Otherwise the answer is 403. No CORS headers
  are sent: an allowed origin gets its requests in, and reads answers only where the browser does not ask
  for CORS (an extension, for example). A reverse proxy that rewrites `Host` needs `public_base_url`.
- A browser's request from another site without an `Origin` (`Sec-Fetch-Site`) is refused, except for the
  probes and the links that pages may embed: files and live views.
- A body needs `Content-Type: application/json`, or `multipart/form-data` for `/v2/parse`. Otherwise the
  answer is 415.

## Stopping and restarting

On Ctrl-C, SIGTERM or `ferrocrawl service stop` the server stops accepting requests, stops running jobs within
`fetch.timeouts_ms.shutdown_grace`, and returns them to the queue. They resume on the next start.

After a crash, a job is picked up again once its lease lapses (`storage.job_lease_secs`, 300 s by
default). A job is tried `storage.job_max_attempts` times (3). Zero-data-retention jobs can't be
resumed after a restart, because their key existed only in memory.

Browser sessions end when their process stops; their calls answer 410. Code or a prompt that was running
is never run again. Containers a crash left behind are removed when the next process starts its own, or
within ten minutes by a running server.

## Limits

| Key | Effect when reached |
|---|---|
| `budgets.max_active_jobs`, `max_active_jobs_per_principal` | Further jobs wait in the queue |
| `budgets.max_queued_jobs` | New jobs get 429 `CONCURRENCY_LIMIT_REACHED` |
| `budgets.max_disk_bytes` | New jobs get 429 until results expire |
| `budgets.max_job_bytes` | The job fails with `JOB_BYTES_EXCEEDED` and keeps its results |
| `fetch.timeouts_ms.job_deadline` | The job fails with `JOB_TIMEOUT`, counted from creation |

## Retention

A sweep runs hourly.

| Data | Kept for |
|---|---|
| Job results, errors, idempotency records | `storage.job_retention_hours` after the job ends (24) |
| Zero-data-retention results | Until read to the end, or `storage.zdr_result_ttl_secs` (600) |
| Artifacts | `storage.artifact_retention_hours` (24) |
| URL history | `storage.past_url_retention_hours` (168) |
| Settled webhooks | 24 hours |

Job requests are stored until the job expires, including any request headers a caller supplied,
because jobs must survive a restart. Protect the database file accordingly, or have callers use
`zeroDataRetention`.

## Webhooks

Set `storage.webhook_secret` to sign deliveries with `X-Firecrawl-Signature`. Without it they are
unsigned. Failed deliveries are retried after 1, 5 and 15 minutes. Destinations are subject to the
same egress policy as scrapes, so internal receivers need `security.target_allowlist_cidrs` and
`fetch.allowed_ports`.

## Backup

Stop the server, or use `sqlite3 ferrocrawl.db ".backup copy.db"`. Copying the file alone while
the server runs can miss data in the WAL. Artifacts are in `storage.blob_dir`. Without
`storage.signing_secret`, `interact.key` beside it opens what is kept for continuing scrapes: losing it
only means that those scrapes answer 409 to interact. Don't store it with the database.

## Not covered yet

Container deployment, the upgrade policy and performance tuning (M21, M22).
