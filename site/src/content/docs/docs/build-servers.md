---
title: Build servers
description: Machines that connect themselves and run agents' builds and tests with flow remote.
---

Agents run heavy builds and tests on a stronger machine:

```sh
flow remote --name "Release build" -- cargo build --release
flow remote --name "Lumen for a test build" --fetch target/release/lumen -- cargo build --release
flow remote --name "Tests for PR #12" -- cargo test --workspace
```

Every job has a name, a few words on one line: it's the job's title in AgentFlow.

The output streams back as it comes, and `flow remote` exits with the command's exit code.

| Exit code | Meaning |
| --- | --- |
| `75` | The build server is offline: build here instead. |
| `78` | No build server is assigned to the project: build where you are. |

## Adding one

A build server is a builder: `agentflow-builder`, a background program that connects out to the
server over a WebSocket. Nothing on it accepts connections, so it can sit behind any NAT; it's
online exactly while it's connected. On the machine, with `flow` connected:

```sh
flow builder add
```

It asks whether the builder gets a user of its own (recommended, so projects' build scripts and
tests never see your files), its name, and your approval in the browser; then it starts its user
service. A builder keeps running while its user isn't logged in only with linger on:
`sudo loginctl enable-linger <user>`. One builder per user.

On a Mac, `flow builder add` sets up launchd instead: a builder with a user of its own (hidden,
without a password or shell) is a LaunchDaemon that runs from boot; one with your own user
(`--current-user`) is a LaunchAgent that runs while you're logged in. Its output is in
`~/Library/Logs/agentflow-builder.log` of its user. The install command (`curl -fsSL
https://flow.example/install.sh | sh`) puts both programs on a Mac with Apple silicon as it does on
Linux, and running it again updates them and restarts your user's builder. When the server has no
Mac programs of its version ([Getting started](/docs/getting-started/) says where they come from),
build both on the Mac (with [Rust](https://rustup.rs) and Xcode's command line tools):

```sh
cargo install --locked --git https://github.com/giosuel/agent-flow --bin flow --bin agentflow-builder agentflow
flow connect https://flow.example
```

On Windows, install [Git for Windows](https://git-scm.com/downloads/win) first (its shell runs the
builder's scripts), then, in a terminal started with "Run as administrator":

```powershell
irm https://flow.example/install.ps1 | iex
flow builder add
```

The builder is a Windows service there, always with an account of its own that has no password and
can't read your files. It runs from boot with nobody logged in. Its config and log are in
`C:\ProgramData\agentflow-builder`, its work folders in
`C:\Windows\ServiceProfiles\agentflow-builder`. `flow builder add` also lets programs make links
without an administrator (developer mode's setting) and turns on long paths, both for the whole
machine. Run the install command again to update it.

Each project picks the build servers its agent may use in its own Settings: any number, say a
Linux machine and a Mac, and the one a job goes to without `--server`. Its agent may use only
those; `flow remote --server` naming any other is refused. Under Settings › Build servers, each
builder has an optional "What it's for" ("macOS and iOS builds: Xcode, Swift"), which the agent
reads with each builder's system and whether it's online, to choose where a job goes. A project
without any builds where its agent is.

## How a job runs

- Each project has a work folder on the builder. `flow remote` sends a snapshot of the checkout:
  only files the server and the builder don't have yet travel, by content, zstd-compressed and
  checked by SHA-256, with new commits as a git bundle.
- Only files that changed are rewritten, so the build tool rebuilds only that. The target folder
  stays between jobs, and sccache is used when it's installed there: each job has a server of its
  own, and all of them share one cache.
- Jobs run in a systemd unit of their own at low CPU and IO weight: they take what the machine's
  user isn't using, run several at once when there's room, and pause when memory runs short.
- On a Mac, a job runs in a process group of its own at niceness 10, in a sandbox that keeps the
  builder's token from it, and pauses when memory runs short. macOS can't cap a job's memory, so
  that pause is the only limit there. A job that starts a sandbox of its own (Swift packages'
  manifests, Bazel) fails inside it: `swift build --disable-sandbox` builds without one.
- On Windows, a job's command runs in Git's shell and in a job object of its own, with a memory
  limit and at a lower priority; stopping it ends everything it started, at once. A job runs without
  a desktop, so a test that needs to see or click a real window doesn't work there. Jobs can read the
  builder's token on Windows, and each says so in its output: add only a builder there whose projects
  you trust.
- A command can be 8,000 bytes long. Put a longer one in a script in your checkout and run that.
- A job keeps running when the network drops; its output and end are sent when the builder is
  back. `flow remote --cancel 338`, or Ctrl-C, stops it with all its processes.
- Output streams to the agent and the job's page; the Log gets the job's start and end, with its
  warnings and errors. A job's output is kept for 30 days after it ends, 32 MB of it at most.

| Option | What it does |
| --- | --- |
| `--name TEXT` | The job's name, its title in AgentFlow (required). |
| `--server NAME` | Which of the project's build servers, if not its default. |
| `--fetch PATH` | Bring a file or folder back when it succeeds (repeat for more). `target/…` comes from the project's target folder there. The server deletes its copy an hour after you have it, or after a day if nobody fetched it. |
| `--gpu` | Wait until the GPU there is idle. |
| `--dir DIR` | Run it in a folder of the checkout. |
| `--setup` | Run it in the builder's home instead, to install the tools a project needs: `flow remote --setup --name "Install the tools" -- sh -c '…'`. |
| `--cancel JOB` | Cancel jobs of this project by number. |

## Limits

`flow builder edit [name]` changes a builder's limits; the Settings page shows them.

| Limit | Default | Meaning |
| --- | --- | --- |
| `--min-threads` | 8 | Start another job only while at least this many threads are free… |
| `--min-memory` | 16 GB | …and this much memory. |
| `--reserve-memory` | 8 GB | Below this much free memory, running jobs pause. |
| `--keep-days` | 14 | A project's work folder unused this long is deleted. |
| `--slots` | 1 | How many jobs of one project run at once, each in a folder of its own (1–8). |

For the low priority to hold against the machine's own user, give the build user's slice a low
weight once, as root there:

```sh
systemctl set-property user-<uid>.slice CPUWeight=10 IOWeight=10
```

## Watching

`flow builder status [name]` follows a builder live in the terminal: its CPU (yours and the
builds'), memory, GPU and disk, its jobs, and the output of the one you pick. `↑↓` picks a job, `⏎`
follows it, `p` pauses the builds there, `q` quits. The web app's **Machines** page shows the same,
with a page per build machine and per job. `flow builder list` and `flow builder remove` do the rest.
