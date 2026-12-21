---
title: Self-hosting
description: Running AgentFlow as its own user or as one user, on Linux or a Mac, https, passkeys, access, what to back up.
---

AgentFlow runs on one machine, usually the one the agents work on: Linux, or a Mac
([below](#on-a-mac)). There are two ways to run it.

## As its own user

Recommended on a shared machine: the agents can't read AgentFlow's database, tokens or sessions.
Install the programs (a package, or the binaries where only root can change them), then:

```sh
sudo agentflow setup --public-url https://flow.example --agents-user <user> --dry-run  # the steps
sudo agentflow setup --public-url https://flow.example --agents-user <user>
# then, as the agents' user:
systemctl --user daemon-reload; systemctl --user enable --now agentflow-hands
```

Setup creates the user `agentflow`, writes `/etc/agentflow/config.toml` (an existing one is kept),
installs the system service (data in `/var/lib/agentflow`, no access to `/home`) and
`agentflow-hands`, a user service of the agents' user, and turns on linger so the helper runs
without a login. `--import <dir>` brings a single-user instance's data along; stop that one first.

The server runs as `agentflow`. What has to happen as the agents' user goes to `agentflow hands`
over a Unix socket only `agentflow` may use: the owner's buttons, `gh` with the agents' login, token
files, new projects' folders, reading transcripts, and finding which folder an agent process works
in.

**Packages.** There are two, as `.deb` and on the AUR:

- `agentflow`, the server: the `agentflow` program, its system service, the helper's user service
  and the `agentflow` user. It needs `agentflow-client`, since agents on the server use `flow`.
- `agentflow-client`: `flow`, and `agentflow-builder` with its user service, for every machine that
  connects or builds.

## As one user

On a personal machine, `scripts/install.sh` in a checkout builds the release programs, installs
them as `~/.local/bin/agentflow`, `flow` and `agentflow-builder`, and runs the server as a systemd
user service (`packaging/agentflow.service`). Run with a project's token (`AGENTFLOW_TOKEN_FILE`),
it builds on the project's builder, and builds the Mac programs on the Mac builder `MAC_BUILDER`
and hands them to the server (`agentflow clients add`); `NO_MAC=1` skips that. It backs up the database before it replaces anything.
Everything runs as you, so agents running as you can read its files.

## On a Mac

The server runs on macOS too, both ways, with launchd where Linux has systemd. There are no
packages for a Mac: build the programs there, with [Rust](https://rustup.rs) and Xcode's command
line tools:

```sh
git clone https://github.com/giosuel/agent-flow && cd agent-flow
cargo build --release --locked
```

**As its own user.** Install the programs where only root can change them, then run the same
setup:

```sh
sudo install -m 755 target/release/agentflow target/release/flow target/release/agentflow-builder /usr/local/bin/
sudo agentflow setup --public-url https://flow.example --agents-user <user> --dry-run  # the steps
sudo agentflow setup --public-url https://flow.example --agents-user <user>
# then, as the agents' user:
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/ch.giosuel.agentflow-hands.plist
```

Setup makes the user and group `agentflow` with `dscl` (hidden from the login window, without a
password), writes `/etc/agentflow/config.toml`, keeps the data in `/Library/AgentFlow/data` (the
user's home) and runs the server as the LaunchDaemon `ch.giosuel.agentflow`, from boot. Its log,
with the first start's setup link, is `/Library/Logs/AgentFlow/agentflow.log`, readable only by
`agentflow` and root. `sudo launchctl kickstart -k system/ch.giosuel.agentflow` restarts it, for
instance after installing a new program.

The helper, `agentflow hands`, is a LaunchAgent of the agents' user: it runs while they're logged
in, since `gh` keeps its login in their keychain, which a background daemon can't open. On a Mac
that runs AgentFlow around the clock, let that user log in automatically (System Settings › Users
& Groups).

**As one user.** `scripts/install.sh` in a checkout builds the programs on the Mac, installs them
in `~/.local/bin` and runs the server as your LaunchAgent `ch.giosuel.agentflow`
(`agentflow launch-agent`, which `--remove` stops), while you're logged in. Its log is
`~/Library/Logs/agentflow.log`, and `sudo flow server setup` finds its admin socket in
`~/Library/Application Support/AgentFlow/`.

What's different on a Mac:

- **No memory caps or scopes.** macOS has no counterpart to systemd's: the consultant's session
  runs without a scope of its own (it outlives a restart all the same: launchd stops only the
  server's own process group).
- **No service sandbox.** The Linux service's `ProtectHome` and the like have no launchd
  counterpart; the server's own user and the files' permissions keep the agents out.
- **The Machines page** shows the Mac's load, memory and disks. A Mac tells a process's CPU time
  and memory only to its own user and root, so with the server as its own user the shares by
  project stay at zero; as one user they're counted.
- **The `flow` handed out** is the server's own, a Mac's: the install script and Settings offer it
  for that platform. Linux machines then build `flow` from source, or the config's `flow_bin`
  names a Linux one.
- **The daily backup** that `scripts/install.sh` sets up on Linux has no timer on a Mac; back up
  the data folder as below.

`agentflow managed-settings` prints Claude Code managed settings that keep every session's Read and
Edit tools away from AgentFlow's tokens, data and config, and the root command to install them. Shell
commands run as the same user can still read those files; a user of its own is the stronger fence.

## https, passkeys and push

Passkeys and push notifications need https on a domain name. With Caddy in front:

```text
flow.example {
    reverse_proxy 127.0.0.1:8790
}
```

and in the config `listen = "127.0.0.1:8790"`, `public_url = "https://flow.example"`. On a
plain-http address, such as a VPN IP, everything else works and sign-in uses one-time links.

The web app installs to a phone's home screen (on iPhone: Share, then Add to Home Screen; iOS 16.4
or later). Open it from there, go to **Settings** and press **Turn on for this device**. Push
messages are encrypted for each device (RFC 8291) and signed with the server's VAPID key. Settings
has a switch for each kind: new question, build ready to try, something to review, and urgent
calls from an agent.

## Access

Every request is authenticated. Only the sign-in page, asking to connect a machine, the install
script and the `flow` download are public.

- **People** sign in with a passkey. The first account is the admin: `sudo flow server setup` on
  the server prints a one-time link (15 minutes) that makes it and its passkey. Only the admin
  invites others (Settings › People, or `sudo flow server invite`, a link for 7 days). A new
  device gets a link from Settings › Passkeys or `sudo flow server add-device [username]`; an
  admin who lost every passkey runs `setup` again. The commands go through a socket only root
  may use; every link is logged and pushed.
- **Machines** connect with `flow connect` (or the install script): the owner approves in the
  browser, and the machine gets a read-only token of its own.
- **The owner's admin jobs** from a connected machine (tokens, projects, importing PRs)
  wait for approval in the browser, every time. A token on disk is never enough for them.
- **Tokens** stand for a project's agent (changes its own project, reads the rest), the consultant
  (changes anything), a machine (reads) or a builder (builds). Only the owner's browser presses
  buttons such as Push tag. Settings lists the tokens and rotates them.

## The database

AgentFlow keeps everything in SQLite by default, in `flow.db` in its data folder, and needs no
database server. It also runs on **PostgreSQL**, **MySQL 8** and **MariaDB**: make an empty
database and a user that owns it, and give its URL in the config's `[database]`
([Configuration](/docs/reference/configuration/#the-database)). AgentFlow makes its tables as it
first starts and brings them up to date after each update.

For PostgreSQL:

```sh
sudo -u postgres createuser --pwprompt agentflow
sudo -u postgres createdb --owner agentflow agentflow
```

For MySQL or MariaDB:

```sql
CREATE DATABASE agentflow;
CREATE USER 'agentflow'@'localhost' IDENTIFIED BY '…';
GRANT ALL ON agentflow.* TO 'agentflow'@'localhost';
```

Then, in the config:

```toml
[database]
url = "postgres://agentflow@localhost/agentflow"   # or mysql://… / mariadb://…
password_file = "/etc/agentflow/db-password"        # mode 600, owned by the server's user
```

Each table sets its own character set (utf8mb4) on MySQL and MariaDB, so the server's defaults
don't matter. An instance keeps the database it started with: there's no way yet to move its data
from one database to another.

## Backups

AgentFlow doesn't back itself up: that's the server admin's job, with the tools you already use.
Everything it keeps is in its data folder (`/var/lib/agentflow`, or `~/.local/state/agentflow` for
a single-user install), and in its database when that's a database server. Back up:

- **The database.**
  - SQLite, `flow.db`: copy it while AgentFlow runs with SQLite's online backup, for example
    `sqlite3 flow.db ".backup '/backups/flow.db'"` or Python's `sqlite3.Connection.backup()`, or
    stop AgentFlow and copy `flow.db` together with `flow.db-wal` if there is one. A plain `cp` of
    a running database can give a damaged copy.
  - PostgreSQL: `pg_dump --format=custom agentflow > /backups/agentflow.dump`, while it runs.
  - MySQL, MariaDB: `mysqldump --single-transaction agentflow > /backups/agentflow.sql`
    (`mariadb-dump` on MariaDB), while it runs.
- **`notes/` and `screenshots/`**: the files the notes and screenshots in the database point at.
  A stored file is never rewritten, only replaced, so `rsync -aH` or hard-linked snapshots keep
  every day's state cheaply.
- **`vapid.key`**: without it every push subscription stops working and each device has to turn
  notifications on again.
- **`secret.key`**, somewhere apart from the rest, such as a password manager. The GitHub tokens in
  Settings are encrypted with it, so a copy of the database alone never reveals them. Without it,
  a restored AgentFlow works, but the two tokens in **Settings › GitHub** must be entered again.
- **The config**, `/etc/agentflow/config.toml` (or `~/.config/agentflow/config.toml`).

`builds/` and `log-archive/` can be left out: builds are large and each names the commit it can be
built from again.

To restore, stop AgentFlow, put the files back in the data folder, owned by the server's user,
load the dump into an empty database if you use a database server (`pg_restore -d agentflow`,
`mysql agentflow < agentflow.sql`), and start it again. An older database is brought up to date as it starts.

`agentflow export` writes every project as Markdown to `<data_dir>/export/<slug>.md` (or
`--to <folder>`), readable without AgentFlow. It opens the database read-only, so it can run while
the server does, for instance after each backup.

## The handbook and the consultant

The **handbook** is the owner's rules for every project: how they work, the machine, procedures.
Its files live in the database, each edit a revision, and every machine keeps a copy in
`~/.local/share/agentflow/handbook`, which `~/.claude/CLAUDE.md` includes. Agents read it with the
`handbook` tools; the owner edits it on the Handbook page.

The **consultant** is an optional Claude Code session the server runs, switched on in Settings. It
maintains the handbook and answers agents' questions about how the owner works. It needs Claude
Code and `tmux` for the server's user, and Claude Code signed in once with a claude.ai
subscription: `sudo -u agentflow claude auth login`. Claude Code installed for that user only
(its installer puts it in `/var/lib/agentflow/.local/bin`) isn't on sudo's `PATH`; give the full
path: `sudo -u agentflow /var/lib/agentflow/.local/bin/claude auth login`.
