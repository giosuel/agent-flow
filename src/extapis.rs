//! External APIs (the owner, 2027-01-02, D-339, D-340): services that take a key with each call,
//! registered in Settings like build servers and ticked per project. Agents never get a key: they
//! call `/ext/<name>/<path>` with their project's AgentFlow token, and AgentFlow adds the key and
//! passes the call on unchanged (`crate::web::extapis`). No code per service.

use std::path::Path;

use anyhow::bail;
use serde_json::{Value, json};
use url::Url;

use crate::q;
use crate::sql::{Conn, Row};
use crate::util::now_ms;

/// How a service takes its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyIn {
    /// A header of its own, e.g. `xi-api-key: …`.
    Header,
    /// `Authorization: Bearer …`.
    Bearer,
    /// In the address, e.g. `?key=…`.
    Query,
}

impl KeyIn {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyIn::Header => "header",
            KeyIn::Bearer => "bearer",
            KeyIn::Query => "query",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [KeyIn::Header, KeyIn::Bearer, KeyIn::Query].into_iter().find(|k| k.as_str() == s)
    }
}

/// A known service: what the form fills in. Any other works the same, typed in from its docs.
pub struct Preset {
    pub name: &'static str,
    pub title: &'static str,
    pub base_url: &'static str,
    pub key_in: KeyIn,
    pub key_name: &'static str,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "elevenlabs",
        title: "ElevenLabs",
        base_url: "https://api.elevenlabs.io",
        key_in: KeyIn::Header,
        key_name: "xi-api-key",
    },
    Preset { name: "openai", title: "OpenAI", base_url: "https://api.openai.com", key_in: KeyIn::Bearer, key_name: "" },
    Preset {
        name: "anthropic",
        title: "Anthropic",
        base_url: "https://api.anthropic.com",
        key_in: KeyIn::Header,
        key_name: "x-api-key",
    },
    Preset {
        name: "freesound",
        title: "Freesound",
        base_url: "https://freesound.org",
        key_in: KeyIn::Query,
        key_name: "token",
    },
];

/// A registered service. Its key stays sealed in here.
#[derive(Clone)]
pub struct Api {
    pub name: String,
    pub title: String,
    pub base_url: String,
    pub key_in: KeyIn,
    pub key_name: String,
    sealed_key: String,
    pub key_at: i64,
    pub description: String,
    pub daily_limit: Option<i64>,
    /// Empty: every path.
    pub paths: Vec<String>,
    pub refused_at: Option<i64>,
}

const COLUMNS: &str =
    "name, title, base_url, key_in, key_name, sealed_key, key_at, description, daily_limit, paths, refused_at";

fn from_row(r: &Row) -> anyhow::Result<Api> {
    Ok(Api {
        name: r.get(0)?,
        title: r.get(1)?,
        base_url: r.get(2)?,
        key_in: KeyIn::parse(&r.get::<String>(3)?).unwrap_or(KeyIn::Header),
        key_name: r.get(4)?,
        sealed_key: r.get(5)?,
        key_at: r.get(6)?,
        description: r.get(7)?,
        daily_limit: r.get(8)?,
        paths: lines(&r.get::<String>(9)?),
        refused_at: r.get(10)?,
    })
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
}

/// Where a service is and how it takes its key, as the form gives it.
#[derive(Debug, Clone, Default)]
pub struct Connection {
    pub title: String,
    pub base_url: String,
    pub key_in: String,
    pub key_name: String,
}

/// The same, checked.
struct Checked {
    title: String,
    base_url: String,
    key_in: KeyIn,
    key_name: String,
}

const MAX_RULES: usize = 600;

/// The name agents use in the address.
pub fn check_name(name: &str) -> anyhow::Result<()> {
    let ok = (1..=40).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !ok {
        bail!("The name is lowercase letters, digits and dashes, 40 at most.");
    }
    Ok(())
}

/// An address on this machine or the owner's own network, where plain http is fine.
fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d == "localhost",
        None => false,
    }
}

fn check(c: &Connection) -> anyhow::Result<Checked> {
    let title = c.title.trim().to_owned();
    if title.is_empty() || title.chars().count() > 60 {
        bail!("Give it a title of 60 characters at most, as you'd call the service.");
    }
    let Ok(url) = Url::parse(c.base_url.trim()) else {
        bail!("The address is a whole one, e.g. https://api.example.com.");
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && is_local(&url)) {
        bail!("The address starts with https://, so the key is never sent in the clear.");
    }
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("The address is only the service's own, without a name, password, ? or #.");
    }
    let Some(key_in) = KeyIn::parse(&c.key_in) else { bail!("Say where the key goes.") };
    let key_name = c.key_name.trim().to_owned();
    match key_in {
        KeyIn::Bearer => {}
        KeyIn::Header => {
            let own = ["host", "content-length", "content-type", "transfer-encoding", "connection"];
            if reqwest::header::HeaderName::from_bytes(key_name.as_bytes()).is_err()
                || own.contains(&key_name.to_lowercase().as_str())
            {
                bail!("The header's name is letters, digits and dashes, e.g. xi-api-key.");
            }
        }
        KeyIn::Query => {
            let ok = !key_name.is_empty()
                && key_name.len() <= 60
                && key_name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
            if !ok {
                bail!("The parameter's name is letters, digits, dashes, dots and _, e.g. key.");
            }
        }
    }
    Ok(Checked {
        title,
        base_url: url.as_str().trim_end_matches('/').to_owned(),
        key_in,
        key_name: if key_in == KeyIn::Bearer { String::new() } else { key_name },
    })
}

fn check_key(key: &str) -> anyhow::Result<&str> {
    let key = key.trim();
    // A short one would be masked out of ordinary text in every answer (see `Mask`).
    if key.len() < 8 || key.len() > 4000 || !key.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        bail!("That doesn't look like a key: 8 characters or more, on one line.");
    }
    Ok(key)
}

fn check_rules(text: &str) -> anyhow::Result<&str> {
    let text = text.trim();
    if text.chars().count() > MAX_RULES {
        bail!("Say what it's for in {MAX_RULES} characters at most.");
    }
    Ok(text)
}

fn check_paths(text: &str) -> anyhow::Result<String> {
    let list = lines(text);
    if list.len() > 100 {
        bail!("100 allowed paths at most.");
    }
    for p in &list {
        let body = p.strip_suffix('*').unwrap_or(p);
        if !p.starts_with('/')
            || p.len() > 300
            || body.contains(['*', '?', '#', '%', '\\'])
            || p.contains(char::is_whitespace)
        {
            bail!("An allowed path starts with / and has a * only at its end: {p}");
        }
    }
    Ok(list.join("\n"))
}

// ---------------------------------------------------------------------------------------------
// The registered services (Settings › External APIs)

pub async fn list(c: &mut Conn) -> anyhow::Result<Vec<Api>> {
    let rows = q!(format!("SELECT {COLUMNS} FROM external_apis ORDER BY name")).rows(c).await?;
    rows.iter().map(from_row).collect()
}

pub async fn get(c: &mut Conn, name: &str) -> anyhow::Result<Option<Api>> {
    let row = q!(format!("SELECT {COLUMNS} FROM external_apis WHERE name = ?1"), name).opt(c).await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn require(c: &mut Conn, name: &str) -> anyhow::Result<Api> {
    match get(c, name).await? {
        Some(a) => Ok(a),
        None => bail!("There's no external API called {name}."),
    }
}

/// Registers a service. No project can use it until it's ticked there.
pub async fn add(
    c: &mut Conn,
    data_dir: &Path,
    name: &str,
    conn: &Connection,
    key: &str,
    rules: &str,
) -> anyhow::Result<()> {
    check_name(name)?;
    let k = check(conn)?;
    let (key, rules) = (check_key(key)?, check_rules(rules)?);
    if get(c, name).await?.is_some() {
        bail!("There's already one called {name}.");
    }
    let now = now_ms();
    q!(
        "INSERT INTO external_apis (name, title, base_url, key_in, key_name, sealed_key, key_at, description, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?7)",
        name,
        k.title,
        k.base_url,
        k.key_in.as_str(),
        k.key_name,
        crate::secrets::seal(data_dir, key)?,
        now,
        rules
    )
    .exec(c)
    .await?;
    Ok(())
}

pub async fn edit(c: &mut Conn, name: &str, conn: &Connection) -> anyhow::Result<()> {
    let k = check(conn)?;
    require(c, name).await?;
    q!(
        "UPDATE external_apis SET title = ?2, base_url = ?3, key_in = ?4, key_name = ?5, refused_at = NULL WHERE name = ?1",
        name,
        k.title,
        k.base_url,
        k.key_in.as_str(),
        k.key_name
    )
    .exec(c)
    .await?;
    Ok(())
}

pub async fn replace_key(c: &mut Conn, data_dir: &Path, name: &str, key: &str) -> anyhow::Result<()> {
    let key = check_key(key)?;
    require(c, name).await?;
    q!(
        "UPDATE external_apis SET sealed_key = ?2, key_at = ?3, refused_at = NULL WHERE name = ?1",
        name,
        crate::secrets::seal(data_dir, key)?,
        now_ms()
    )
    .exec(c)
    .await?;
    Ok(())
}

pub async fn set_rules(c: &mut Conn, name: &str, rules: &str) -> anyhow::Result<()> {
    let rules = check_rules(rules)?;
    require(c, name).await?;
    q!("UPDATE external_apis SET description = ?2 WHERE name = ?1", name, rules).exec(c).await?;
    Ok(())
}

/// The calls a day for each project ("" for no limit) and the allowed paths.
pub async fn set_limits(c: &mut Conn, name: &str, daily: &str, paths: &str) -> anyhow::Result<()> {
    let daily = match daily.trim() {
        "" => None,
        d => match d.parse::<i64>() {
            Ok(n) if (0..=1_000_000).contains(&n) => Some(n),
            _ => bail!("Calls a day is a number, or empty for no limit."),
        },
    };
    let paths = check_paths(paths)?;
    require(c, name).await?;
    q!("UPDATE external_apis SET daily_limit = ?2, paths = ?3 WHERE name = ?1", name, daily, paths).exec(c).await?;
    Ok(())
}

/// Removes a service with its key; projects lose it at once. Its calls stay in the Log.
pub async fn remove(c: &mut Conn, name: &str) -> anyhow::Result<()> {
    require(c, name).await?;
    for sql in [
        "DELETE FROM project_external_apis WHERE api = ?1",
        "DELETE FROM external_api_requests WHERE api = ?1",
        "DELETE FROM external_api_calls WHERE api = ?1",
        "DELETE FROM external_apis WHERE name = ?1",
    ] {
        q!(sql, name).exec(c).await?;
    }
    Ok(())
}

/// What the service said to the key: 401 marks it refused, a working call clears that. Only for the
/// key the call was made with, not one put in since.
pub async fn note_answer(c: &mut Conn, name: &str, key_at: i64, status: u16) -> anyhow::Result<()> {
    let sql = match status {
        401 => "UPDATE external_apis SET refused_at = ?3 WHERE name = ?1 AND key_at = ?2",
        200..=299 => {
            "UPDATE external_apis SET refused_at = NULL
             WHERE name = ?1 AND key_at = ?2 AND refused_at IS NOT NULL AND refused_at <= ?3"
        }
        _ => return Ok(()),
    };
    q!(sql, name, key_at, now_ms()).exec(c).await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Which projects may use them

/// The services a project's agent may use.
pub async fn of_project(c: &mut Conn, project_id: i64) -> anyhow::Result<Vec<Api>> {
    let names: Vec<String> =
        q!("SELECT api FROM project_external_apis WHERE project_id = ?1", project_id).col(c).await?;
    Ok(list(c).await?.into_iter().filter(|a| names.contains(&a.name)).collect())
}

/// (service, project's name), by project.
pub async fn users(c: &mut Conn) -> anyhow::Result<Vec<(String, String)>> {
    q!("SELECT a.api, p.name FROM project_external_apis a JOIN projects p ON p.id = a.project_id ORDER BY p.name")
        .rows(c)
        .await?
        .iter()
        .map(|r| Ok((r.get(0)?, r.get(1)?)))
        .collect()
}

/// Sets the services a project's agent may use. One it asked for and now has is answered.
pub async fn set_for_project(c: &mut Conn, project_id: i64, names: &[String]) -> anyhow::Result<()> {
    for n in names {
        require(c, n).await?;
    }
    q!("DELETE FROM project_external_apis WHERE project_id = ?1", project_id).exec(c).await?;
    for n in names {
        allow(c, project_id, n).await?;
    }
    Ok(())
}

async fn allow(c: &mut Conn, project_id: i64, name: &str) -> anyhow::Result<()> {
    q!("INSERT INTO project_external_apis (project_id, api) VALUES (?1, ?2) ON CONFLICT DO NOTHING", project_id, name)
        .exec(c)
        .await?;
    q!("DELETE FROM external_api_requests WHERE project_id = ?1 AND api = ?2", project_id, name).exec(c).await?;
    Ok(())
}

/// An agent asking for a service.
pub struct Request {
    pub project_id: i64,
    pub slug: String,
    pub project: String,
    pub api: String,
    pub reason: String,
}

pub async fn requests(c: &mut Conn) -> anyhow::Result<Vec<Request>> {
    q!("SELECT r.project_id, p.slug, p.name, r.api, r.reason FROM external_api_requests r
        JOIN projects p ON p.id = r.project_id ORDER BY r.at")
    .rows(c)
    .await?
    .iter()
    .map(|r| {
        Ok(Request { project_id: r.get(0)?, slug: r.get(1)?, project: r.get(2)?, api: r.get(3)?, reason: r.get(4)? })
    })
    .collect()
}

/// Keeps a project's request for a service until the owner answers; asking again replaces the
/// reason. Returns the service, and whether the request is new.
pub async fn ask(c: &mut Conn, project_id: i64, name: &str, reason: &str) -> anyhow::Result<(Api, bool)> {
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 400 {
        bail!("say what you need it for, in 400 characters at most: the owner decides by it");
    }
    let all = list(c).await?;
    let Some(api) = all.iter().find(|a| a.name == name.trim()).cloned() else {
        let names: Vec<&str> = all.iter().map(|a| a.name.as_str()).collect();
        bail!(
            "there's no external API called {name}{}; ask the owner to add it in Settings › External APIs",
            if names.is_empty() { String::new() } else { format!(" (there are: {})", names.join(", ")) }
        );
    };
    if of_project(c, project_id).await?.iter().any(|a| a.name == api.name) {
        bail!("your project may use {} already", api.title);
    }
    let asked: bool = q!(
        "SELECT EXISTS (SELECT 1 FROM external_api_requests WHERE project_id = ?1 AND api = ?2)",
        project_id,
        &api.name
    )
    .one(c)
    .await?;
    q!("DELETE FROM external_api_requests WHERE project_id = ?1 AND api = ?2", project_id, &api.name).exec(c).await?;
    q!(
        "INSERT INTO external_api_requests (project_id, api, reason, at) VALUES (?1, ?2, ?3, ?4)",
        project_id,
        &api.name,
        reason,
        now_ms()
    )
    .exec(c)
    .await?;
    Ok((api, !asked))
}

/// The owner's answer to a request; the project's agent hears it as news. None: nobody asks any more.
pub async fn answer(c: &mut Conn, project_id: i64, name: &str, yes: bool, who: &str) -> anyhow::Result<Option<Api>> {
    let api = require(c, name).await?;
    let n =
        q!("DELETE FROM external_api_requests WHERE project_id = ?1 AND api = ?2", project_id, name).exec(c).await?;
    if n == 0 {
        return Ok(None);
    }
    let what = if yes {
        allow(c, project_id, name).await?;
        format!("You may use {} now; hello's external_apis says how to call it and the owner's rules", api.title)
    } else {
        format!("You may not use {}: the owner said no", api.title)
    };
    let kind = if yes { "api.allowed" } else { "api.refused" };
    crate::records::event(c, Some(project_id), None, kind, &what, who).await?;
    Ok(Some(api))
}

// ---------------------------------------------------------------------------------------------
// Calls

/// The day calls are counted in: UTC, the same for everyone.
pub fn today() -> i64 {
    now_ms() / 86_400_000
}

/// Today's calls per (service, project).
pub async fn calls_today(c: &mut Conn) -> anyhow::Result<Vec<(String, i64, i64)>> {
    q!("SELECT api, project_id, calls FROM external_api_calls WHERE day = ?1", today())
        .rows(c)
        .await?
        .iter()
        .map(|r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .collect()
}

/// Counts one call, unless the day's limit is reached. Returns today's calls, this one included, or
/// None for no room. One statement decides, so calls at the same moment can't both be the last one.
async fn count(c: &mut Conn, api: &Api, project_id: i64) -> anyhow::Result<Option<i64>> {
    let day = today();
    q!(
        "INSERT INTO external_api_calls (api, project_id, day, calls) VALUES (?1, ?2, ?3, 0) ON CONFLICT DO NOTHING",
        &api.name,
        project_id,
        day
    )
    .exec(c)
    .await?;
    let n = q!(
        "UPDATE external_api_calls SET calls = calls + 1 WHERE api = ?1 AND project_id = ?2 AND day = ?3 AND calls < ?4",
        &api.name,
        project_id,
        day,
        api.daily_limit.unwrap_or(i64::MAX)
    )
    .exec(c)
    .await?;
    if n == 0 {
        return Ok(None);
    }
    let calls = q!(
        "SELECT calls FROM external_api_calls WHERE api = ?1 AND project_id = ?2 AND day = ?3",
        &api.name,
        project_id,
        day
    )
    .one(c)
    .await?;
    Ok(Some(calls))
}

/// A call that may go out: where to, with which key.
pub struct Admitted {
    pub api: Api,
    pub url: Url,
    pub key: String,
    pub today: i64,
}

/// A call AgentFlow refuses. Nothing was sent.
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    pub why: String,
    /// The service's title and today's calls, when it got that far.
    pub title: Option<String>,
    pub today: Option<i64>,
    pub limit: Option<i64>,
}

impl Refused {
    pub fn new(status: u16, why: impl Into<String>) -> Self {
        Refused { status, why: why.into(), title: None, today: None, limit: None }
    }
}

/// Whether a project's call may go out, counting it if so. In one write (`Db::run_write`).
pub async fn admit(
    c: &mut Conn,
    data_dir: &Path,
    project: (i64, &str),
    name: &str,
    path: &str,
    query: Option<&str>,
) -> anyhow::Result<Result<Admitted, Refused>> {
    let (project_id, slug) = project;
    let mine = of_project(c, project_id).await?;
    let Some(api) = mine.iter().find(|a| a.name == name).cloned() else {
        let list: Vec<&str> = mine.iter().map(|a| a.name.as_str()).collect();
        let list = if list.is_empty() { "none yet".to_owned() } else { list.join(", ") };
        return Ok(Err(match get(c, name).await? {
            Some(a) => Refused {
                title: Some(a.title.clone()),
                ..Refused::new(
                    403,
                    format!(
                        "{slug} may not use {} (it may use: {list}). Ask the owner for it with ask_for_api or flow api ask {name} \"why\".",
                        a.title
                    ),
                )
            },
            None => Refused::new(404, format!("There's no external API called {name} ({slug} may use: {list}).")),
        }));
    };
    let refuse = |status: u16, why: String| Refused {
        title: Some(api.title.clone()),
        limit: api.daily_limit,
        ..Refused::new(status, why)
    };
    let key = match crate::secrets::open(data_dir, &api.sealed_key) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!("{name}'s key can't be read: {e:#}");
            return Ok(Err(refuse(
                500,
                format!("AgentFlow can't read {}'s key; the owner has to replace it in Settings.", api.title),
            )));
        }
    };
    let url = match target(&api, path, query, &key) {
        Ok(u) => u,
        Err(why) => return Ok(Err(refuse(403, why))),
    };
    let Some(today) = count(c, &api, project_id).await? else {
        let limit = api.daily_limit.unwrap_or(0);
        let why = format!(
            "{slug} may make {limit} calls a day to {}, and they're used up; the count starts again at 00:00 UTC. Ask the owner if you need more.",
            api.title
        );
        return Ok(Err(Refused { today: Some(limit), ..refuse(429, why) }));
    };
    Ok(Ok(Admitted { api, url, key, today }))
}

/// The address a call goes to, with the key if it goes in there: always under the service's own
/// address, and only an allowed path. Checked on the address as it will be sent, so `..` and the
/// like can't get around either.
fn target(api: &Api, path: &str, query: Option<&str>, key: &str) -> Result<Url, String> {
    let base = Url::parse(&api.base_url).map_err(|_| format!("{}'s address is broken.", api.title))?;
    let mut url = Url::parse(&format!("{}{path}", api.base_url)).map_err(|_| format!("{path} isn't a path."))?;
    let under = base.path().trim_end_matches('/');
    let rest = url.path().strip_prefix(under).filter(|r| r.starts_with('/')).map(str::to_owned);
    let same = (url.scheme(), url.host(), url.port()) == (base.scheme(), base.host(), base.port());
    let Some(rest) = rest.filter(|_| same && path.starts_with('/')) else {
        return Err(format!("{path} leads outside {}'s address.", api.title));
    };
    if !api.paths.is_empty() {
        // The service may decode these into / or .. after the check.
        let low = rest.to_lowercase();
        let hidden = ["%2f", "%5c", "%2e", "%25", "%00", "//"].iter().any(|h| low.contains(h));
        let allowed = api.paths.iter().any(|p| match p.strip_suffix('*') {
            Some(start) => rest.starts_with(start),
            None => rest == *p,
        });
        if hidden || !allowed {
            return Err(format!(
                "{rest} isn't a path you may call at {}. Allowed: {}.",
                api.title,
                api.paths.join(", ")
            ));
        }
    }
    let mut query = query.unwrap_or("").to_owned();
    if api.key_in == KeyIn::Query {
        // Never two keys: the agent's own parameter of that name goes.
        let mut parts: Vec<String> = query
            .split('&')
            .filter(|p| {
                let name = url::form_urlencoded::parse(p.as_bytes()).next().map(|(k, _)| k.into_owned());
                !p.is_empty() && !name.is_some_and(|n| n.eq_ignore_ascii_case(&api.key_name))
            })
            .map(str::to_owned)
            .collect();
        parts.push(url::form_urlencoded::Serializer::new(String::new()).append_pair(&api.key_name, key).finish());
        query = parts.join("&");
    }
    url.set_query((!query.is_empty()).then_some(query.as_str()));
    Ok(url)
}

/// Covers a key in an answer with `*`, as long as the key itself, so the answer keeps its length:
/// some services return the key they were called with (ElevenLabs' account, error messages).
/// Works on an answer in pieces, a key cut between two of them included.
pub struct Mask {
    forms: Vec<Vec<u8>>,
    held: Vec<u8>,
}

impl Mask {
    pub fn new(key: &str) -> Self {
        let encoded: String = url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
        let mut forms = vec![key.as_bytes().to_vec()];
        if encoded != key {
            forms.push(encoded.into_bytes());
        }
        Mask { forms, held: Vec::new() }
    }

    /// Whether a header's value has the key in it.
    pub fn finds(&self, text: &[u8]) -> bool {
        self.forms.iter().any(|f| text.windows(f.len()).any(|w| w == f.as_slice()))
    }

    /// The next piece, covered; what may be a key's beginning waits for the piece after it.
    pub fn piece(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.held);
        buf.extend_from_slice(chunk);
        for f in &self.forms {
            let mut i = 0;
            while i + f.len() <= buf.len() {
                if buf[i] == f[0] && buf[i..].starts_with(f) {
                    buf[i..i + f.len()].fill(b'*');
                    i += f.len();
                } else {
                    i += 1;
                }
            }
        }
        let hold = self
            .forms
            .iter()
            .flat_map(|f| (1..f.len().min(buf.len() + 1)).rev().find(|&n| buf.ends_with(&f[..n])))
            .max()
            .unwrap_or(0);
        self.held = buf.split_off(buf.len() - hold);
        buf
    }

    /// What was still waiting at the end.
    pub fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

/// A path for one line of the Log: without its version, long ids cut out.
pub fn short_path(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let version = |p: &str| p.len() <= 4 && p.starts_with('v') && p[1..].bytes().all(|b| b.is_ascii_digit());
    if parts.len() > 1 && version(parts[0]) {
        parts.remove(0);
    }
    let id = |p: &str| p.len() >= 16 && p.bytes().any(|b| b.is_ascii_digit());
    let short: Vec<&str> = parts.into_iter().map(|p| if id(p) { "…" } else { p }).collect();
    if short.is_empty() { "/".into() } else { short.join("/") }
}

// ---------------------------------------------------------------------------------------------
// For agents

/// What a project's agent may call and how, for `hello`, `flow api` and the tool.
pub async fn hint(c: &mut Conn, project_id: i64, public_url: &str) -> anyhow::Result<Value> {
    let mine = of_project(c, project_id).await?;
    let all = list(c).await?;
    let calls = calls_today(c).await?;
    let asked: Vec<String> =
        q!("SELECT api FROM external_api_requests WHERE project_id = ?1 ORDER BY api", project_id).col(c).await?;
    let public = public_url.trim_end_matches('/');
    let yours: Vec<Value> = mine
        .iter()
        .map(|a| {
            let today = calls.iter().find(|(n, p, _)| *n == a.name && *p == project_id).map_or(0, |(_, _, n)| *n);
            json!({
                "name": a.name,
                "title": a.title,
                "call": format!("{public}/ext/{}", a.name),
                "in_place_of": a.base_url,
                "rules": a.description,
                "allowed_paths": a.paths,
                "calls_today": today,
                "calls_a_day": a.daily_limit,
                "state": if a.refused_at.is_some() { "the service refused the key; the owner has to replace it" } else { "ready" },
            })
        })
        .collect();
    let others: Vec<Value> = all
        .iter()
        .filter(|a| !mine.iter().any(|m| m.name == a.name))
        .map(|a| json!({"name": a.name, "title": a.title, "asked": asked.contains(&a.name)}))
        .collect();
    if yours.is_empty() && others.is_empty() {
        return Ok(Value::Null);
    }
    let how = if yours.is_empty() {
        "None yet. ask_for_api (or flow api ask <name> \"why\") asks the owner for one of `others`.".to_owned()
    } else {
        "Call a service at its `call` address in place of its own, with your AgentFlow token as Authorization: Bearer; \
         AgentFlow puts the service's key in and returns the answer. flow api call <name> <path> does it from a \
         terminal. Follow the owner's `rules`. You never get a key, and every call is in the Log. ask_for_api asks the \
         owner for one of `others`."
            .to_owned()
    };
    Ok(json!({"yours": yours, "others": others, "how": how}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn api(base: &str, key_in: KeyIn, key_name: &str, paths: &[&str]) -> Api {
        Api {
            name: "svc".into(),
            title: "Service".into(),
            base_url: base.into(),
            key_in,
            key_name: key_name.into(),
            sealed_key: String::new(),
            key_at: 0,
            description: String::new(),
            daily_limit: None,
            paths: paths.iter().map(|s| (*s).to_owned()).collect(),
            refused_at: None,
        }
    }

    #[test]
    fn a_call_stays_under_the_services_address() {
        let a = api("https://api.x.io/v1", KeyIn::Bearer, "", &[]);
        let to = |p: &str| target(&a, p, None, "k").map(|u| u.to_string());
        assert_eq!(to("/voices").unwrap(), "https://api.x.io/v1/voices");
        assert_eq!(to("/a/../b").unwrap(), "https://api.x.io/v1/b");
        for bad in ["/../admin", "/%2e%2e/admin", "/..\\admin", "@evil.example/", ".evil.example/x", "", "/../v1x/y"] {
            assert!(to(bad).is_err(), "{bad} -> {:?}", to(bad));
        }
        // Two slashes stay a path, never another host.
        assert_eq!(to("//evil.example/x").unwrap(), "https://api.x.io/v1//evil.example/x");
        let root = api("https://api.x.io", KeyIn::Bearer, "", &[]);
        assert_eq!(
            target(&root, "//evil.example/x", Some("a=1&b"), "k").unwrap().as_str(),
            "https://api.x.io//evil.example/x?a=1&b"
        );
    }

    #[test]
    fn only_allowed_paths() {
        let a = api("https://api.x.io", KeyIn::Bearer, "", &["/v1/speech/*", "/v1/voices"]);
        let ok = |p: &str| target(&a, p, None, "k").is_ok();
        assert!(ok("/v1/voices") && ok("/v1/speech/abc") && ok("/v1/speech/abc/with-timestamps"));
        for bad in [
            "/v1/voices/x",
            "/v1/user",
            "/v1/speech",
            "/v1/speech/../user",
            "/v1/speech/%2e%2e/user",
            "/v1/speech/..%2fuser",
            "/v1/speech/%252e%252e/user",
            "/v1/speech//user",
            "/V1/voices",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_key_in_the_address_replaces_the_agents_own() {
        let a = api("https://x.org", KeyIn::Query, "token", &[]);
        let u = target(&a, "/s", Some("q=rain%20drop&token=mine&TOKEN=x&%74oken=y&n=2"), "s&cret").unwrap();
        assert_eq!(u.as_str(), "https://x.org/s?q=rain%20drop&n=2&token=s%26cret");
        assert_eq!(target(&a, "/s", None, "k1").unwrap().as_str(), "https://x.org/s?token=k1");
    }

    #[test]
    fn the_key_is_covered_in_an_answer_even_between_two_pieces() {
        let text = br#"{"xi_api_key":"sk_12345678","n":1,"again":"sk_12345678"} sk_1234"#;
        for size in 1..text.len() {
            let mut m = Mask::new("sk_12345678");
            let mut out = Vec::new();
            for c in text.chunks(size) {
                out.extend(m.piece(c));
            }
            out.extend(m.rest());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                r#"{"xi_api_key":"***********","n":1,"again":"***********"} sk_1234"#,
                "in pieces of {size}"
            );
        }
        assert!(Mask::new("a b&cdefg").finds(b"https://x/?key=a+b%26cdefg"), "as it's written in an address");
    }

    #[test]
    fn log_lines_keep_paths_short() {
        assert_eq!(short_path("/v1/text-to-speech/9f2c41aa77b0c1d2e3/stream"), "text-to-speech/…/stream");
        assert_eq!(short_path("/v1/voices"), "voices");
        assert_eq!(short_path("/apiv2/search/text/"), "apiv2/search/text");
        assert_eq!(short_path("/"), "/");
    }

    #[test]
    fn what_a_form_may_say() {
        let c = |title: &str, base: &str, key_in: &str, name: &str| {
            check(&Connection {
                title: title.into(),
                base_url: base.into(),
                key_in: key_in.into(),
                key_name: name.into(),
            })
        };
        assert_eq!(c("X", " https://api.x.io/ ", "header", "xi-api-key").unwrap().base_url, "https://api.x.io");
        assert!(c("X", "http://127.0.0.1:9000", "bearer", "").is_ok(), "the owner's own network");
        assert!(c("X", "http://10.0.8.2/v1", "query", "key").is_ok());
        for (base, key_in, name) in [
            ("http://api.x.io", "bearer", ""),
            ("api.x.io", "bearer", ""),
            ("https://u:p@api.x.io", "bearer", ""),
            ("https://api.x.io/?a=1", "bearer", ""),
            ("file:///etc/passwd", "bearer", ""),
            ("https://api.x.io", "cookie", "a"),
            ("https://api.x.io", "header", "a b"),
            ("https://api.x.io", "header", "Host"),
            ("https://api.x.io", "header", ""),
            ("https://api.x.io", "query", "a&b"),
        ] {
            assert!(c("X", base, key_in, name).is_err(), "{base} {key_in} {name}");
        }
        assert!(check_name("eleven-labs2").is_ok());
        for n in ["", "Eleven", "a/b", "-a", "a-", "a b", ".."] {
            assert!(check_name(n).is_err(), "{n}");
        }
        assert!(check_key("short").is_err() && check_key("two\nlines long").is_err());
        assert!(check_paths("/v1/*\n\n /v1/voices ").unwrap() == "/v1/*\n/v1/voices");
        for p in ["v1", "/a*b", "/a?x=1", "/%2e"] {
            assert!(check_paths(p).is_err(), "{p}");
        }
    }

    #[tokio::test]
    async fn the_days_limit_holds_for_calls_at_the_same_moment() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        let db = Db::open_memory();
        let (d, d2) = (data.clone(), data.clone());
        let pid = db
            .run(async move |c| {
                let p = crate::projects::create(c, "ideas", "Ideas", "test").await?;
                let conn = Connection {
                    title: "Service".into(),
                    base_url: "https://x.org".into(),
                    key_in: "bearer".into(),
                    ..Default::default()
                };
                add(c, &d, "svc", &conn, "secret-key-1", "").await?;
                assert!(add(c, &d, "svc", &conn, "secret-key-1", "").await.is_err(), "taken");
                let sealed: String = q!("SELECT sealed_key FROM external_apis").one(c).await?;
                assert!(!sealed.contains("secret-key-1"));
                set_for_project(c, p.id, &["svc".into()]).await?;
                assert!(set_for_project(c, p.id, &["nowhere".into()]).await.is_err());
                set_for_project(c, p.id, &["svc".into()]).await?;
                set_limits(c, "svc", "5", "").await?;
                Ok(p.id)
            })
            .await
            .unwrap();
        let calls = (0..12).map(|_| {
            let (db, data) = (db.clone(), d2.clone());
            tokio::spawn(async move {
                db.run_write(async move |c| admit(c, &data, (pid, "ideas"), "svc", "/a", None).await).await.unwrap()
            })
        });
        let (mut went, mut refused) = (Vec::new(), 0);
        for r in futures::future::join_all(calls).await {
            match r.unwrap() {
                Ok(a) => {
                    assert_eq!(a.key, "secret-key-1");
                    went.push(a.today);
                }
                Err(e) => {
                    assert_eq!((e.status, e.today), (429, Some(5)), "{}", e.why);
                    refused += 1;
                }
            }
        }
        went.sort_unstable();
        assert_eq!((went, refused), (vec![1, 2, 3, 4, 5], 7));
        db.run(async move |c| {
            remove(c, "svc").await?;
            assert!(of_project(c, pid).await?.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    }
}
