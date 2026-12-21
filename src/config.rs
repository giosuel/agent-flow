//! Server configuration, read from `~/.config/agentflow/config.toml`. Every field has a default, so
//! the file is optional.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::util::expand_home;

pub const SYSTEM_PATH: &str = "/etc/agentflow/config.toml";
/// A system install's socket for `sudo flow server setup`, `invite` and `add-device` (systemd's RuntimeDirectory).
#[cfg(not(target_os = "macos"))]
pub const SYSTEM_ADMIN_SOCKET: &str = "/run/agentflow/admin.sock";
#[cfg(target_os = "macos")]
pub const SYSTEM_ADMIN_SOCKET: &str = MAC_SYSTEM_ADMIN_SOCKET;
/// A Mac's system install keeps it in a folder of AgentFlow's own (`agentflow setup` makes it and
/// names it in the config): a Mac has no RuntimeDirectory, and empties /var/run at boot.
pub const MAC_SYSTEM_ADMIN_SOCKET: &str = "/Library/AgentFlow/run/admin.sock";
/// A Mac's user install's socket, in the server's user's home (a Mac has no XDG_RUNTIME_DIR).
pub const MAC_USER_ADMIN_SOCKET: &str = "Library/Application Support/AgentFlow/admin.sock";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where the server listens. Never a wildcard address: the machine has a public IP.
    pub listen: SocketAddr,
    /// The address people and agents use, e.g. `https://flow.giosuel.io`. Decides the cookie, the
    /// passkey relying party, the origin cookie posts must come from, and the MCP endpoint's
    /// allowed Host headers.
    pub public_url: String,
    /// Database, VAPID keys, notes, screenshots, builds and log archives.
    pub data_dir: String,
    /// Requests from these peers may set X-Forwarded-For (Caddy on the same machine).
    pub trusted_proxies: Vec<std::net::IpAddr>,
    /// When set, X-Forwarded-For is believed only on requests that also carry this value in
    /// `X-AgentFlow-Proxy` (Caddy: `header_up X-AgentFlow-Proxy <secret>` in `reverse_proxy`).
    /// A proxy on 127.0.0.1 is otherwise indistinguishable from any local process, which could
    /// then give itself any address. Empty: the peer's address alone is trusted, as before.
    pub proxy_secret: String,
    /// Where project and consultant tokens are written for Claude Code's headersHelper.
    pub token_dir: String,
    /// The old ai-handbook checkout: the handbook's files are brought in from it once, while the
    /// handbook is still empty (see `crate::handbook::import`). AgentFlow keeps them since.
    pub handbook_dir: String,
    /// No longer used (the handbook left git, 2026-11-18); kept so older configs still load.
    pub handbook_repo: String,
    /// The socket for `sudo flow server setup` and the like; empty: `$XDG_RUNTIME_DIR/agentflow/admin.sock`
    /// for a user install, `/run/agentflow/admin.sock` otherwise. On a Mac:
    /// `~/Library/Application Support/AgentFlow/admin.sock` (a Mac's system install names its own).
    pub admin_socket: String,
    /// The `flow` program the server hands out for download and writes into hooks; empty: the one
    /// installed next to the server.
    pub flow_bin: String,
    /// Where a released server takes the Mac programs of its version from when it has none of its
    /// own (`<releases_url>/v<version>/`, as on GitHub Releases). Empty: never.
    pub releases_url: String,
    /// No longer used (the handbook left git, 2026-11-18); kept so older configs still load.
    pub git_author: String,
    /// No longer used (the handbook left git, 2026-11-18); kept so older configs still load.
    pub github_writes: bool,
    /// The contact push services ask senders for (Apple requires one): mailto: or https:. Empty:
    /// this server's own address (`Config::push_contact()`).
    pub push_contact: String,
    /// Owner sessions end after this many days without a request…
    pub session_idle_days: i64,
    /// …and after this many days in any case.
    pub session_max_days: i64,
    /// GB a build upload must leave free on the data disk, which other projects share.
    pub build_free_gb: u64,
    /// Claude Code's transcripts, read for token usage.
    pub transcripts_dir: String,
    /// Also read every Claude Code transcript on this machine (`transcripts_dir`), as before the
    /// decoupling (the owner, 2026-11-13). Off: projects' conversations come by `flow sync`, from
    /// wherever they lie, and nothing else on this machine is read.
    pub local_transcripts: bool,
    /// When AgentFlow runs as its own user: the agents' home folder, where `~/` in the other
    /// paths points (e.g. "/home/viber"). Empty: this user's own home.
    pub agents_home: String,
    /// When AgentFlow runs as its own user: the socket of `agentflow hands`, which does what has
    /// to happen as the agents' user. Empty: do it in the server (one user for everything).
    pub hands_socket: String,
    /// The file with the GitHub token for other people's repositories (public_repo), used only
    /// when the owner presses Send on a draft. Empty: drafts can't be sent.
    pub external_token_file: String,
    /// Where repositories are fetched from and pushed to (tests use a local folder).
    pub git_host: String,
    /// SSH build servers, from before builders connected themselves: no longer used (the owner,
    /// 2026-11-17), still accepted so an old config starts; the server warns about them.
    pub build_servers: Vec<toml::Value>,
    /// Where the data lives: SQLite in the data folder unless `[database]` names another.
    pub database: Database,
}

/// `[database]`: SQLite at `<data_dir>/flow.db` by default (nothing to set up), or Postgres or
/// MySQL/MariaDB at a URL (the owner, 2026-12-07: "lets also allow other databases like postgres
/// and add a config file where the user can change this. we still ship sqlite as default").
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Database {
    /// `postgres://agentflow@localhost/agentflow`, `mysql://…`, or a SQLite file as
    /// `sqlite:///path/flow.db`. Empty: SQLite at `<data_dir>/flow.db`.
    pub url: String,
    /// A file holding the database password, so it needn't be in the URL or the config.
    pub password_file: String,
}

/// A builder: a machine that connects itself to the server (`flow builder add`).
#[derive(Debug, Clone, PartialEq)]
pub struct BuildServer {
    /// What it's called on the pages and in `flow remote --server`.
    pub name: String,
    /// The folder in its home where each project gets its work folder and cache.
    pub root: String,
    /// Another job starts only while at least this many threads are free…
    pub min_threads: f64,
    /// …and this much memory (GB).
    pub min_memory_gb: f64,
    /// Below this much free memory (GB), running jobs pause until there's room again.
    pub reserve_memory_gb: f64,
    /// A project's work folder unused for this many days is deleted.
    pub keep_days: i64,
    /// How many jobs of one project run at once, each in a work folder (slot) of its own.
    pub slots: i64,
    /// What it's for, in the owner's words; its projects' agents read it to choose (D-327).
    pub description: String,
}

impl Default for BuildServer {
    fn default() -> Self {
        Self {
            name: String::new(),
            root: "agentflow".into(),
            min_threads: 8.0,
            min_memory_gb: 16.0,
            reserve_memory_gb: 8.0,
            keep_days: 14,
            slots: 1,
            description: String::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8790".parse().unwrap(),
            public_url: "http://127.0.0.1:8790".into(),
            data_dir: "~/.local/state/agentflow".into(),
            token_dir: "~/.config/agentflow/tokens".into(),
            push_contact: String::new(),
            handbook_dir: "~/ai-handbook".into(),
            handbook_repo: "giosuel/ai-handbook".into(),
            flow_bin: String::new(),
            releases_url: concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/download").into(),
            admin_socket: String::new(),
            git_author: "giosuel <me@giosuel.ch>".into(),
            github_writes: true,
            trusted_proxies: vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()],
            proxy_secret: String::new(),
            session_idle_days: 14,
            session_max_days: 30,
            build_free_gb: 10,
            transcripts_dir: "~/.claude/projects".into(),
            local_transcripts: false,
            agents_home: String::new(),
            hands_socket: String::new(),
            database: Database::default(),
            external_token_file: String::new(),
            git_host: "https://github.com".into(),
            build_servers: Vec::new(),
        }
    }
}

impl Config {
    /// `~/.config/agentflow/config.toml` (a single-user install), else `/etc/agentflow/config.toml`
    /// (the packaged system service) when that exists.
    pub fn default_path() -> PathBuf {
        let user = expand_home("~/.config/agentflow/config.toml");
        let system = PathBuf::from(SYSTEM_PATH);
        if !user.exists() && system.exists() { system } else { user }
    }

    /// Points `~/` at the agents' home and jobs at the helper, as the config says. Once, at start.
    pub fn apply(&self) {
        if !self.agents_home.is_empty() {
            crate::util::set_agents_home(self.agents_home.clone().into());
        }
        crate::hands::init((!self.hands_socket.is_empty()).then(|| PathBuf::from(&self.hands_socket)));
    }

    /// Reads the file if it exists; a missing file means all defaults.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let config: Config = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> anyhow::Result<()> {
        if self.listen.ip().is_unspecified() {
            bail!(
                "listen = {} would be reachable from the internet; use 127.0.0.1 behind a reverse proxy, or a private address",
                self.listen
            );
        }
        if !(self.public_url.starts_with("http://") || self.public_url.starts_with("https://")) {
            bail!("public_url must start with http:// or https://");
        }
        if !self.agents_home.is_empty() && !Path::new(&self.agents_home).is_absolute() {
            bail!("agents_home must be an absolute path like /home/agents");
        }
        Ok(())
    }

    pub fn data_dir(&self) -> PathBuf {
        expand_home(&self.data_dir)
    }

    pub fn token_dir(&self) -> PathBuf {
        expand_home(&self.token_dir)
    }

    pub fn admin_socket(&self) -> PathBuf {
        if !self.admin_socket.is_empty() {
            return expand_home(&self.admin_socket);
        }
        if cfg!(target_os = "macos") {
            return match std::env::var_os("HOME") {
                Some(h) if !h.is_empty() => PathBuf::from(h).join(MAC_USER_ADMIN_SOCKET),
                _ => PathBuf::from(SYSTEM_ADMIN_SOCKET),
            };
        }
        match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(d) if !d.is_empty() => PathBuf::from(d).join("agentflow").join("admin.sock"),
            _ => PathBuf::from(SYSTEM_ADMIN_SOCKET),
        }
    }

    /// The `flow` program: as configured, else next to the server.
    pub fn flow_bin(&self) -> PathBuf {
        if self.flow_bin.is_empty() { crate::util::flow_path() } else { expand_home(&self.flow_bin) }
    }

    pub fn handbook_dir(&self) -> PathBuf {
        expand_home(&self.handbook_dir)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir().join("flow.db")
    }

    /// The database to open: `[database]`, or SQLite in the data folder.
    pub fn database(&self) -> anyhow::Result<crate::db::Target> {
        let d = &self.database;
        if d.url.is_empty() {
            if !d.password_file.is_empty() {
                bail!("[database] password_file needs a url");
            }
            return Ok(crate::db::Target::Sqlite(self.db_path()));
        }
        let password = if d.password_file.is_empty() {
            None
        } else {
            let path = expand_home(&d.password_file);
            let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            Some(text.trim_end_matches(['\n', '\r']).to_owned())
        };
        crate::db::Target::parse(&d.url, password.as_deref())
    }

    pub fn is_https(&self) -> bool {
        self.public_url.starts_with("https://")
    }

    /// `flow.giosuel.io` or `10.0.8.1:8790`: the host part of the public URL.
    pub fn public_host(&self) -> &str {
        let rest = self.public_url.split_once("://").map(|(_, r)| r).unwrap_or(&self.public_url);
        rest.split('/').next().unwrap_or(rest)
    }

    /// The contact every push carries: as configured, else this server's own address, never a
    /// built-in one (every self-hosted server would send its pushes with the author's email).
    /// https: even when the server is reached over http: push services take only mailto: or https:.
    pub fn push_contact(&self) -> String {
        match self.push_contact.trim() {
            "" => format!("https://{}", self.public_host()),
            set => set.to_owned(),
        }
    }

    /// The origin browsers send in the Origin header, e.g. `https://flow.giosuel.io`.
    pub fn public_origin(&self) -> String {
        let scheme = if self.is_https() { "https" } else { "http" };
        format!("{scheme}://{}", self.public_host())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_listen_is_refused() {
        let c: Config = toml::from_str("listen = \"0.0.0.0:8790\"").unwrap();
        assert!(c.check().is_err());
        let c: Config = toml::from_str("listen = \"[::]:8790\"").unwrap();
        assert!(c.check().is_err());
        let c: Config = toml::from_str("listen = \"10.0.8.1:8790\"").unwrap();
        assert!(c.check().is_ok());
    }

    #[test]
    fn push_contact_is_this_servers_own_unless_set() {
        assert!(Config::default().push_contact.is_empty());
        let c: Config = toml::from_str("public_url = \"https://flow.example/\"").unwrap();
        assert_eq!(c.push_contact(), "https://flow.example");
        let c: Config = toml::from_str("public_url = \"http://10.0.0.5:8790\"").unwrap();
        assert_eq!(c.push_contact(), "https://10.0.0.5:8790");
        let c: Config =
            toml::from_str("public_url = \"https://flow.example\"\npush_contact = \"mailto:ops@example.com\"").unwrap();
        assert_eq!(c.push_contact(), "mailto:ops@example.com");
    }

    #[test]
    fn public_host_and_origin() {
        let c: Config = toml::from_str("public_url = \"https://flow.giosuel.io/\"").unwrap();
        assert_eq!(c.public_host(), "flow.giosuel.io");
        assert_eq!(c.public_origin(), "https://flow.giosuel.io");
        assert!(c.is_https());
    }
}
