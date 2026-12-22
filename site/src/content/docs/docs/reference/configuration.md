---
title: Configuration
description: The server's config.toml, the client's files, and the environment variables.
---

## The server

`~/.config/agentflow/config.toml` for a single-user install, `/etc/agentflow/config.toml` for the
system service (`agentflow setup` writes it). Every field is optional; unknown fields are refused.

```toml
listen = "127.0.0.1:8790"              # never a wildcard address: refused at start
public_url = "https://flow.example"    # cookies, the passkey domain, allowed hosts
data_dir = "~/.local/state/agentflow"  # database, keys, notes, screenshots, builds, log archive
trusted_proxies = ["127.0.0.1", "::1"] # may set X-Forwarded-For (your reverse proxy)
proxy_secret = ""                      # if set, the proxy must also send it as X-AgentFlow-Proxy
session_idle_days = 14                 # the owner's session ends after this long idle
session_max_days = 30                  # and after this long in any case
token_dir = "~/.config/agentflow/tokens"  # token files for Claude Code's headersHelper
push_contact = ""                      # for push services, mailto: or https:; empty: public_url's host
build_free_gb = 10                     # disk a build upload must leave free
transcripts_dir = "~/.claude/projects" # Claude Code transcripts, for token usage
local_transcripts = false              # also read every transcript on this machine
external_token_file = ""               # GitHub token for other people's repositories
git_host = "https://github.com"        # where drafts' repositories are fetched and pushed
flow_bin = ""                          # the flow handed out; empty: the one next to the server
releases_url = "https://github.com/giosuel/agent-flow/releases/download"  # a released server's Mac programs; empty: never
admin_socket = ""                      # for `flow server setup`, `invite`, `add-device`; empty: the default (below)

# When AgentFlow runs as its own user (agentflow setup writes these):
agents_home = "/home/agents"           # where ~/ points: the agents' home
hands_socket = "/run/agentflow-hands/hands.sock"  # the agents' helper

[database]                             # leave it out for SQLite in the data folder
url = ""                               # postgres://, mysql://, mariadb:// or sqlite:///path/flow.db
password_file = ""                     # the database password, kept out of the URL and the config
```

| Field | Notes |
| --- | --- |
| `listen` | `0.0.0.0` or `[::]` is refused: put a reverse proxy in front. |
| `public_url` | Must start with `http://` or `https://`. Passkeys and push need https on a domain name. |
| `push_contact` | Sent with every push notification, so push services can reach whoever runs the server. Empty: `https://` and the host of `public_url`. |
| `local_transcripts` | Off: conversations come from each project's hooks (`flow sync`), wherever they run, and nothing else on the machine is read. |
| `external_token_file` | A token with `public_repo`, read only when the owner presses Send. The token can also be set in **Settings › GitHub**. |
| `handbook_dir` | The old ai-handbook checkout, imported once while the handbook is empty. |
| `admin_socket` | Empty: `$XDG_RUNTIME_DIR/agentflow/admin.sock` for a user's server, `/run/agentflow/admin.sock` for the system's. On a Mac, `~/Library/Application Support/AgentFlow/admin.sock`; a Mac's `agentflow setup` writes `/Library/AgentFlow/run/admin.sock`. |
| `hands_socket` | On a Mac, `agentflow setup` writes `/Library/AgentFlow/hands/hands.sock`. |

Still accepted so older configs load, and no longer used: `handbook_repo`, `git_author`,
`github_writes`, `build_servers`.

### The database

Without `[database]`, AgentFlow keeps everything in SQLite, in `flow.db` in the data folder, and
needs nothing else. To use a database server instead, give its URL:

| Database | `url` |
| --- | --- |
| SQLite, somewhere else | `sqlite:///srv/agentflow/flow.db` (the whole path) |
| PostgreSQL | `postgres://agentflow@localhost/agentflow` |
| MySQL 8 | `mysql://agentflow@localhost/agentflow` |
| MariaDB | `mariadb://agentflow@localhost/agentflow` (the same as `mysql://`) |

`password_file` names a file holding the password (one line, readable only by the server's user),
so it needn't be written in the URL. The connection uses TLS whenever the server offers it; add
`?sslmode=require` (Postgres) or `?ssl-mode=REQUIRED` (MySQL, MariaDB) to insist on it.
[Self-hosting](/docs/self-hosting/#the-database) says how to set one up.

### GitHub tokens

**Settings › GitHub** holds two tokens: one for your own repositories (Push tag, reading PRs and
tags, importing PRs) and one for other people's (sending contributions). They're kept encrypted in
the database with a key in its own file in the data folder, so a copy of the database alone doesn't
reveal them. Without them, `gh` uses the login of the user it runs as.

## The data folder

| Path | What's in it |
| --- | --- |
| `flow.db` | The SQLite database (WAL mode), unless `[database]` names another. |
| `export/<slug>.md` | Every project as Markdown, readable without AgentFlow, when `agentflow export` was run. |
| `log-archive/` | Reads older than 90 days, one zstd file per month. |
| `builds/` | Test builds, as they were published. |
| `screenshots/`, `notes/` | Uploaded screenshots and note files. |
| `handbook/` | The handbook's files as plain files. |
| `outgoing/` | AgentFlow's own repositories for contributions. |
| `blobs/` | Files `flow remote` sent, by their content. |
| `clients/<version>/<platform>/` | `flow` and `agentflow-builder` for Macs and Windows, of the server's version: from `agentflow clients add` or its release. |
| `vapid.key` | The server's key for signing push messages. |
| `secret.key` | The key the GitHub tokens are encrypted with. Back it up apart from the rest. |

## A machine with `flow`

| File | What it is |
| --- | --- |
| `~/.config/agentflow/flow.toml` | The server `flow connect` saved. |
| `~/.config/agentflow/token` | This machine's token. |
| `~/.config/agentflow/tokens/<project>.token` | A project's token, for its agent. |
| `~/.config/agentflow/builder.toml` | A builder's config, written by `flow builder add`. |
| `~/.local/share/agentflow/handbook/` | The handbook's copy. |

| Variable | What it does |
| --- | --- |
| `AGENTFLOW_URL` | The server, instead of the saved one. |
| `AGENTFLOW_TOKEN_FILE` | The token file; a project's folder sets it for its agent. |
| `AGENTFLOW_CONFIG` | The server's config file. |
| `AGENTFLOW_BUILDER_CONFIG` | A builder's config file. |
