---
title: Self-hosting
description: Running AgentFlow as its own user or as one user, https, passkeys, access, backups.
---

AgentFlow runs on one machine, usually the one the agents work on. There are two ways to run it.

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
user service (`packaging/agentflow.service`). It backs up the database before it replaces anything.
Everything runs as you, so agents running as you can read its files.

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
- **The owner's admin jobs** from a connected machine (tokens, projects, backups, importing PRs)
  wait for approval in the browser, every time. A token on disk is never enough for them.
- **Tokens** stand for a project's agent (changes its own project, reads the rest), the consultant
  (changes anything), a machine (reads) or a builder (builds). Only the owner's browser presses
  buttons such as Push tag. Settings lists the tokens and rotates them.

## Backups

Once a day the database is copied to `<data_dir>/backups/flow-<date>.db` and the copy is checked
(`PRAGMA integrity_check`), and every project is exported as Markdown to
`<data_dir>/export/<slug>.md`. Beside each copy, `files-<date>/` holds the notes, screenshots and
`vapid.key` that go with it; the notes and screenshots are hard links, so they take no extra space
on the same disk. `flow backup` makes a backup and the export at once, with the owner's approval;
`agentflow backup` makes one right away on the server. The last 30 daily backups are kept, and the
last 20 made on request.

Not in a backup:

- **Build archives** (`builds/`) and the log archive (`log-archive/`): builds are large, and each
  names the commit it was built from.
- **`secret.key`**, on purpose. The GitHub tokens in Settings are encrypted with it, so a backup
  alone never reveals them. Keep a copy of it somewhere else, such as a password manager. Without
  it, a restored AgentFlow works, but the two tokens in **Settings › GitHub** must be entered again.

The backups sit on the server's own disk. To survive losing the disk, copy `backups/` to another
machine with a tool that keeps hard links, such as `rsync -aH`.

### Restoring a backup

1. Stop AgentFlow: `sudo systemctl stop agentflow` (a single-user install:
   `systemctl --user stop agentflow`).
2. Restore it as the server's user:

   ```sh
   sudo -u agentflow agentflow --config /etc/agentflow/config.toml restore /var/lib/agentflow/backups/flow-2026-11-30.db
   ```

   A single-user install runs `agentflow restore ~/.local/state/agentflow/backups/flow-2026-11-30.db`.
   It refuses while AgentFlow runs and refuses a damaged backup. The database it replaces is kept
   as `flow.db.before-restore-<time>`. When the backup has its `files-<date>/` folder, its notes,
   screenshots and `vapid.key` come back too, and the ones before are kept the same way.
   `secret.key` isn't touched. At the end it lists the notes and screenshots whose file is missing.
3. Start AgentFlow again. An older backup is brought up to date as it starts.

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
