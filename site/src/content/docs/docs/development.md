---
title: Development
description: Building, testing and the layout of the repository.
---

AgentFlow is one Rust crate (edition 2024, Rust 1.90 or newer) with three programs. Building it
also needs a C compiler (SQLite and zstd are compiled in), pkg-config and OpenSSL's headers
(Debian, Ubuntu: `sudo apt install build-essential pkg-config libssl-dev`; Arch: `base-devel
openssl`). The checks CI runs:

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

The tests include end-to-end tests of the HTTP layer: a real server on a random local port, real
requests (`src/web/tests/`).

They run on SQLite. To run them on a database server, set `AGENTFLOW_TEST_DATABASE` to a user that
may create databases; each test gets a database of its own and drops it afterwards:

```sh
AGENTFLOW_TEST_DATABASE=postgres://user:pw@localhost/postgres cargo test
AGENTFLOW_TEST_DATABASE=mysql://root:pw@localhost/mysql cargo test   # MySQL or MariaDB
```

SQL is written once, in SQLite's form with `?1` parameters, through the `q!` macro in `src/sql.rs`.
It turns the parameters into each database's own and rewrites the few forms MySQL lacks; where the
databases really differ, a `Dialect` helper writes each one's SQL.

## Layout

| Path | What's there |
| --- | --- |
| `src/main.rs` | `agentflow`, the server. |
| `src/bin/flow.rs` | `flow`. |
| `src/bin/agentflow-builder.rs` | The builder. |
| `src/mcp/` | The MCP tools and the server instructions. |
| `src/web/` | The HTTP server: pages, the JSON API, the MCP endpoint. |
| `templates/` | The pages (askama). |
| `static/` | Styles, scripts, fonts, icons, compiled into the binary. |
| `migrations/` | The schema, one file per migration. `postgres/` and `mysql/` hold the schema a new Postgres or MySQL/MariaDB database starts from (migration 41); later migrations run on all three. |
| `packaging/`, `scripts/` | systemd units, the AUR `PKGBUILD`, `install.sh`, `deb.sh`, `version.sh`. |
| `site/` | This website. |

## The UI library

`static/ui.css` holds every token and component once; pages build only from those. `/ui` on a
running server shows the catalogue: every token and component in its states, drawn with the
stylesheet itself. This website uses the same file.

## Versions

Versions come from the git tags, like MinVer (`scripts/version.sh`, `version.rs`):

| Checkout | Version |
| --- | --- |
| on `v0.4.0` | `0.4.0` |
| 5 commits after `v0.4.0` | `0.4.1-dev.5+gde73aff` |
| no tag yet | `0.0.0-dev+gde73aff` |

`cargo build --release --features vendored-openssl` builds programs with OpenSSL compiled in, so
they need no particular OpenSSL on the machine they run on. Building them needs `perl` and `make`
instead of OpenSSL's headers.

## Packages

`scripts/deb.sh` builds the two `.deb` packages from the release programs.
`packaging/arch/PKGBUILD` builds the AUR split package from a release tag.

## This website

It needs Node 22.23.4 or newer (`site/.nvmrc`).

```sh
cd site
npm ci
npm run dev       # http://localhost:4321/agent-flow/
npm run build     # into site/dist
```

`SITE_URL` and `SITE_BASE` say where it's served (default: `https://giosuel.github.io/agent-flow/`).
CI builds it for every pull request, since it reads the app's icons and stylesheet; the Pages
workflow builds and deploys it on every push to `main`.
