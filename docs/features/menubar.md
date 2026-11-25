# Background service and menu bar app

`ferrocrawl service` runs the server in the background for one user. On macOS, `Ferrocrawl.app`
puts it in the menu bar: start, stop, settings, logs and connecting AI agents. Both use the
`fc-service` crate, so they always agree about the state.

```bash
just deploy     # build, install to ~/.local/bin and ~/Applications, start, open the menu bar app
just status     # also: just stop, just logs
just bin_dir=/opt/x app_dir=/opt/apps launch_app= deploy   # other places; don't open the app
```

`just deploy` no longer means Docker Compose (C-100); those recipes are now `compose-*`.

## `ferrocrawl service`

| Command | Does |
|---|---|
| `start [--timeout 60]` | Starts in the background and waits for `/livez`. Already running: says so, exit 0 |
| `stop [--timeout 45] [--force]` | SIGTERM; running jobs go back to the queue. `--force` kills after the timeout |
| `restart` | Checks that the configuration loads, then stop and start. Keeps the running configuration unless `--config` names another |
| `status [--json]` | State, URL, uptime, jobs, configuration, log, login item. Exit 3 when stopped |
| `logs [-n 100] [-f]` | Prints or follows the log |
| `enable` / `disable` | Start at login or not (macOS). Neither starts or stops anything now |

Rules:

- **One instance per user.** The service holds a lock on `service.lock` for its whole life. A
  process is signalled only if the lock is held and the recorded PID's start time still matches, so
  a reused PID is never signalled.
- **Configuration:** `--config` or `FERROCRAWL_CONFIG`, else `~/.config/ferrocrawl/ferrocrawl.toml`
  (`$XDG_CONFIG_HOME`), created on the first start. `./ferrocrawl.toml` is never read. Relative paths
  in the file resolve against the file's directory. `server.bind` and `server.admin_bind` need fixed
  ports.
- **Data:** the per-user directory of `config::user_data_dir`, `~/.local/share/ferrocrawl`
  (`$XDG_DATA_HOME/ferrocrawl`), unless `storage` says otherwise. The CLI and `ferrocrawl mcp` use the
  same one, so they share a database with the service. The lock, `service.json` and `logs/` are
  there too, readable by the user only.
- **Stopping and inspecting work with a broken configuration.** Starting does not, and a failed
  restart leaves the running service alone.
- **A taken port** is reported with its configuration key before anything is started.
- **Crashes:** `status` says that the last run did not stop cleanly; the next start recovers. Under
  launchd the service is restarted after a failure, never after a clean stop.
- **A changed configuration file** is reported by `status` (`restartNeeded`) and in the menu.
- **States:** stopped, starting, running, unhealthy (alive but `/livez` fails), stopping.

### Start at login (macOS)

`enable` writes `~/Library/LaunchAgents/dev.ferrocrawl.service.plist`. A later `start` hands the
process to launchd when that file matches the binary and configuration in use. The job gets a fixed
`PATH` (Homebrew, `~/.local/bin`, Docker's and OrbStack's directories, the system directories) plus `HOME` and any non-default XDG
directories of whoever enabled it. `disable` removes the file; a running service keeps running and
is unloaded when it stops. Without a login session (ssh), `start` runs a plain background process.

On Linux, `enable` and `disable` fail with "available on macOS only"; everything else works.

## The menu bar app (macOS)

`just menubar-app` builds `Ferrocrawl.app` (ad-hoc signed, no Dock icon). The menu shows:

- state, version, uptime and job counts; the API URL and whether it needs a key;
- **Start**, **Stop**, **Restart**;
- **Open API Base URL**, **Copy API URL**, **Copy API Key Help**;
- **Connect an AI Agent**: **Add to Claude Code**, **Copy "claude mcp add" Command**, **Copy MCP
  JSON Configuration**;
- browser engine, search and language model reachability, and **Run Doctor**;
- **Logs**, **Settings**, **Edit Config File**;
- **Start Service at Login**, **Show This Menu at Login**;
- **Quit Menu**, which leaves the service running.

The app finds `ferrocrawl` beside itself, then in `~/.local/bin`, `~/.cargo/bin`,
`/opt/homebrew/bin` and `/usr/local/bin`. `PATH` is not searched. One copy runs per user.

### Connecting agents

**Add to Claude Code** runs `claude mcp remove --scope user ferrocrawl` and then

```bash
claude mcp add --scope user ferrocrawl -- /path/to/ferrocrawl mcp --api-url http://127.0.0.1:3002
```

so every new Claude Code session of this user has the ferrocrawl tools, served by the running
service. Open sessions need a restart. The item is disabled when `claude` isn't found or the server
requires an API key: the app stores only hashes of keys, so copy the command and replace
`YOUR_API_KEY` yourself. The MCP JSON is the `mcpServers` entry other agents take.

### Settings

A window edits the configuration file: server, security, fetching, language model, search,
specialized indexes, tools, browser sessions, storage, webhooks, logging, and API keys.

- Only changed keys are rewritten. Comments, order and formatting stay.
- Nothing is saved unless the result parses and passes validation. A file that doesn't parse is
  shown as broken and can only be opened in an editor.
- A file changed by someone else since it was loaded is a conflict, not an overwrite.
- Stored secrets are never sent to the window. An untouched secret stays as it is.
- Generated API keys are shown once; the file gets the SHA-256. A file with secrets becomes mode 0600.
- Changes that weaken security (listening beyond this machine, removing the last key, no rate
  limit, the `local` profile, ignoring robots.txt, skipping TLS checks, code execution) are named
  and need confirmation. Listening beyond this machine also needs the `shared` profile and a key.
- The window loads only its bundled page under a content security policy that allows no remote
  content and no inline code. It can't navigate, open windows or download.

## Configuration keys

| Key | Default | Meaning |
|---|---|---|
| `log.level` | `warn` | `error`, `warn`, `info`, `debug` or `trace`. `FERROCRAWL_LOG` overrides it |
| `log.max_bytes` | 10 MiB | The service's log is rotated at this size |
| `log.max_files` | 5 | Rotated logs kept |

`/metrics` (admin port) also reports `ferrocrawl_jobs{state="queued"|"running"}`, totals over all
principals.

## Limits

- The app is macOS only (12 or later). Elsewhere the binary prints that and exits 1.
- The app is ad-hoc signed and not notarized: it is meant to be built on the machine that runs it.
- The API key placeholder is never filled in for you.
- No system-wide (root) service and no systemd unit.

## Tests

- `crates/fc-service` (unit): lock and record, verified signalling, ports, health, log rotation,
  the launchd definition (checked with `plutil`).
- `crates/ferrocrawl/tests/service.rs`: the real binary in a temporary home with random ports and
  its own launchd label: start, status, restart, stop, signals, crash recovery, concurrent starts,
  broken configuration, log rotation, the CLI and MCP against the running service, login item files.
- `crates/ferrocrawl-menubar` (unit): menu texts and enabled states, agent commands (against a
  stand-in `claude`), settings edits, the window's messages.
- `just test-mac` (gated, needs a macOS login session): the app's `--self-test` creates the status
  item, opens the settings window and reports what both show; and the real launchd starts the
  enabled service, restarts it after `kill -9`, leaves it stopped after a clean stop and unloads it
  after `disable`.
