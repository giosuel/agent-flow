//! Queries through sqlx, written once for every database AgentFlow runs on (M25: SQLite, the
//! default, Postgres and MySQL/MariaDB; the owner, 2026-12-07: "lets support all").
//!
//! SQL is written with SQLite's numbered placeholders, `?1`, `?2`, and translated for the database
//! the connection talks to: as written for SQLite, `$1` for Postgres, and plain `?` in order for
//! MySQL, each value bound again where a number repeats. Values go in with `q!` or `Q::bind` and
//! come out of a `Row` by column; booleans are integers (0 or 1) in every database.
//!
//! The SQL is the part SQLite and Postgres share. For MySQL and MariaDB three forms of it are
//! rewritten as they're sent ([`for_mysql`]): `INSERT … ON CONFLICT DO NOTHING` as `INSERT IGNORE`,
//! `ON CONFLICT (…) DO UPDATE SET x = excluded.x` as `ON DUPLICATE KEY UPDATE x = VALUES(x)`, and
//! `IS NOT DISTINCT FROM` as `<=>`. What differs beyond that goes through a `Dialect` helper.
//!
//! ```ignore
//! let n: i64 = q!("SELECT count(*) FROM records WHERE project_id = ?1", pid).one(&mut c).await?;
//! for r in q!("SELECT id, title FROM records WHERE kind = ?1", kind).rows(&mut c).await? {
//!     let (id, title): (i64, String) = (r.get(0)?, r.get(1)?);
//! }
//! ```

use std::borrow::Cow;

use anyhow::{Context, anyhow};

use crate::q;
use sqlx::any::{AnyArguments, AnyRow};
use sqlx::{Arguments, AssertSqlSafe, Connection, Row as _, ValueRef as _};

/// A connection to whichever database is configured; a pooled one and a transaction both deref
/// to it.
pub type Conn = sqlx::AnyConnection;
/// A transaction: committed with `commit()`, rolled back when dropped without it.
pub type Tx<'c> = sqlx::Transaction<'c, sqlx::Any>;

/// The databases AgentFlow speaks; the SQL differs between them in a few places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Postgres,
    Mysql,
}

impl Dialect {
    pub fn of(c: &Conn) -> Dialect {
        match c.backend_name() {
            "PostgreSQL" => Dialect::Postgres,
            "MySQL" => Dialect::Mysql,
            _ => Dialect::Sqlite,
        }
    }

    /// How a transaction starts. SQLite's takes the write lock at once (IMMEDIATE): a deferred one
    /// starts as a reader and fails outright ("database is locked") when another write lands
    /// before its own, which busy_timeout can't wait out in WAL mode (usage.rs, 2026-11-17).
    /// Writers take turns, as SQLite's IMMEDIATE transactions make them: on Postgres, an advisory
    /// lock the transaction holds until it ends. Code that reads and then writes (a record's
    /// number is the highest so far plus one) is then right on every database.
    /// On MySQL, the lock on the one row of `write_turn`, which InnoDB holds until the
    /// transaction ends (its named locks, GET_LOCK, outlive the transaction).
    pub(crate) async fn take_write_turn(self, c: &mut Conn) -> anyhow::Result<()> {
        match self {
            Dialect::Postgres => {
                q!("SELECT pg_advisory_xact_lock(?1)", WRITE_TURN).exec(c).await?;
            }
            Dialect::Mysql => {
                q!("SELECT id FROM write_turn WHERE id = 1 FOR UPDATE").rows(c).await?;
            }
            Dialect::Sqlite => {}
        }
        Ok(())
    }

    /// `a / b` of whole numbers, rounded toward zero as SQLite and Postgres divide them (MySQL's `/`
    /// gives a decimal; its `DIV` divides whole).
    pub fn idiv(self, a: &str, b: &str) -> String {
        match self {
            Dialect::Mysql => format!("(({a}) DIV ({b}))"),
            _ => format!("(({a}) / ({b}))"),
        }
    }

    /// The value at `path` ("reply.state") in a column of JSON text, as text; NULL when it's
    /// missing or JSON null.
    pub fn json_text(self, col: &str, path: &str) -> String {
        match self {
            Dialect::Sqlite => format!("json_extract({col}, '$.{path}')"),
            Dialect::Postgres => format!("({col}::jsonb #>> '{{{}}}')", path.replace('.', ",")),
            // JSON null is the text 'null' there.
            Dialect::Mysql => format!("nullif(json_unquote(json_extract({col}, '$.{path}')), 'null')"),
        }
    }

    /// The whole number at `path` in a column of JSON text; NULL when it's missing.
    pub fn json_int(self, col: &str, path: &str) -> String {
        match self {
            Dialect::Sqlite => format!("json_extract({col}, '$.{path}')"),
            Dialect::Postgres => format!("({col}::jsonb #>> '{{{}}}')::bigint", path.replace('.', ",")),
            Dialect::Mysql => format!("CAST(nullif(json_unquote(json_extract({col}, '$.{path}')), 'null') AS SIGNED)"),
        }
    }

    /// A condition: the value at `path` in a column of JSON text is `true` (false when it's
    /// missing or anything else).
    pub fn json_true(self, col: &str, path: &str) -> String {
        match self {
            Dialect::Sqlite => format!("coalesce(json_type({col}, '$.{path}') = 'true', 0)"),
            Dialect::Postgres => {
                format!("coalesce(({col}::jsonb #> '{{{}}}') = 'true'::jsonb, false)", path.replace('.', ","))
            }
            // MariaDB's json_extract gives text, MySQL's JSON: both unquote `true` to 'true'.
            Dialect::Mysql => format!("coalesce(json_unquote(json_extract({col}, '$.{path}')) = 'true', false)"),
        }
    }

    /// The larger of two values (SQLite's `max` with two arguments).
    pub fn greatest(self, a: &str, b: &str) -> String {
        match self {
            Dialect::Sqlite => format!("max({a}, {b})"),
            Dialect::Postgres | Dialect::Mysql => format!("greatest({a}, {b})"),
        }
    }

    /// The smaller of two values (SQLite's `min` with two arguments).
    pub fn least(self, a: &str, b: &str) -> String {
        match self {
            Dialect::Sqlite => format!("min({a}, {b})"),
            Dialect::Postgres | Dialect::Mysql => format!("least({a}, {b})"),
        }
    }

    /// How many characters `expr` has (MySQL's `length` counts bytes).
    pub fn char_length(self, expr: &str) -> String {
        match self {
            Dialect::Mysql => format!("char_length({expr})"),
            _ => format!("length({expr})"),
        }
    }

    /// `sum(expr)` of whole numbers, as a whole number (Postgres sums BIGINTs to NUMERIC).
    pub fn sum_int(self, expr: &str) -> String {
        match self {
            Dialect::Sqlite => format!("sum({expr})"),
            Dialect::Postgres => format!("CAST(sum({expr}) AS BIGINT)"),
            Dialect::Mysql => format!("CAST(sum({expr}) AS SIGNED)"),
        }
    }

    /// `expr` as a floating-point number.
    pub fn real(self, expr: &str) -> String {
        match self {
            Dialect::Sqlite => format!("CAST({expr} AS REAL)"),
            Dialect::Postgres => format!("CAST({expr} AS DOUBLE PRECISION)"),
            Dialect::Mysql => format!("CAST({expr} AS DOUBLE)"),
        }
    }

    /// The distinct values of `expr` in a group, joined with commas.
    pub fn group_concat_distinct(self, expr: &str) -> String {
        match self {
            Dialect::Postgres => format!("string_agg(DISTINCT {expr}, ',')"),
            Dialect::Sqlite | Dialect::Mysql => format!("group_concat(DISTINCT {expr})"),
        }
    }

    pub(crate) fn begin(self) -> &'static str {
        match self {
            Dialect::Sqlite => "BEGIN IMMEDIATE",
            Dialect::Postgres => "BEGIN",
            Dialect::Mysql => "START TRANSACTION",
        }
    }
}

/// Starts a unit of work on `c`: a transaction, or a savepoint when `c` is in one already, so a
/// function that reads and then writes can use it whoever calls it (the caller's commit or
/// rollback decides when there is one).
pub async fn tx(c: &mut Conn) -> anyhow::Result<Tx<'_>> {
    if c.is_in_transaction() {
        return Ok(c.begin().await?);
    }
    let d = Dialect::of(c);
    let mut tx = c.begin_with(d.begin()).await?;
    d.take_write_turn(&mut tx).await?;
    Ok(tx)
}

/// The advisory lock Postgres writers take turns on ("AF" and 1).
const WRITE_TURN: i64 = 0x4146_0001;

/// A value for a placeholder.
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

macro_rules! int_arg {
    ($($t:ty),*) => {$(
        impl From<$t> for Arg {
            fn from(v: $t) -> Arg {
                Arg::Int(v as i64)
            }
        }
    )*};
}
int_arg!(i64, i32, i16, u32, u16, u8, usize, u64);

impl From<bool> for Arg {
    fn from(v: bool) -> Arg {
        Arg::Int(v as i64)
    }
}
impl From<f64> for Arg {
    fn from(v: f64) -> Arg {
        Arg::Real(v)
    }
}
impl From<&str> for Arg {
    fn from(v: &str) -> Arg {
        Arg::Text(v.to_owned())
    }
}
impl From<String> for Arg {
    fn from(v: String) -> Arg {
        Arg::Text(v)
    }
}
impl From<&String> for Arg {
    fn from(v: &String) -> Arg {
        Arg::Text(v.clone())
    }
}
impl From<Cow<'_, str>> for Arg {
    fn from(v: Cow<'_, str>) -> Arg {
        Arg::Text(v.into_owned())
    }
}
impl From<Vec<u8>> for Arg {
    fn from(v: Vec<u8>) -> Arg {
        Arg::Blob(v)
    }
}
impl From<&[u8]> for Arg {
    fn from(v: &[u8]) -> Arg {
        Arg::Blob(v.to_vec())
    }
}
impl From<&serde_json::Value> for Arg {
    fn from(v: &serde_json::Value) -> Arg {
        Arg::Text(v.to_string())
    }
}
impl From<serde_json::Value> for Arg {
    fn from(v: serde_json::Value) -> Arg {
        Arg::Text(v.to_string())
    }
}
impl From<&Arg> for Arg {
    fn from(v: &Arg) -> Arg {
        v.clone()
    }
}
impl<T: Into<Arg>> From<Option<T>> for Arg {
    fn from(v: Option<T>) -> Arg {
        v.map_or(Arg::Null, Into::into)
    }
}
impl<T: Clone + Into<Arg>> From<&Option<T>> for Arg {
    fn from(v: &Option<T>) -> Arg {
        v.clone().map_or(Arg::Null, Into::into)
    }
}

/// A value `q!` binds by reference, as rusqlite's `params!` did: an argument is never moved into
/// the statement.
pub trait ToArg {
    fn to_arg(&self) -> Arg;
}

macro_rules! to_arg_via_from {
    ($($t:ty),*) => {$(
        impl ToArg for $t {
            fn to_arg(&self) -> Arg {
                Arg::from(self.clone())
            }
        }
    )*};
}
to_arg_via_from!(i64, i32, i16, u32, u16, u8, usize, u64, bool, f64, String, Vec<u8>, serde_json::Value, Arg);

impl ToArg for str {
    fn to_arg(&self) -> Arg {
        Arg::Text(self.to_owned())
    }
}
impl ToArg for [u8] {
    fn to_arg(&self) -> Arg {
        Arg::Blob(self.to_vec())
    }
}
impl ToArg for Cow<'_, str> {
    fn to_arg(&self) -> Arg {
        Arg::Text(self.to_string())
    }
}
impl<T: ToArg> ToArg for Option<T> {
    fn to_arg(&self) -> Arg {
        self.as_ref().map_or(Arg::Null, ToArg::to_arg)
    }
}
impl<T: ToArg + ?Sized> ToArg for &T {
    fn to_arg(&self) -> Arg {
        (**self).to_arg()
    }
}

/// A statement and its values. Build it with `q!`.
#[derive(Debug, Clone)]
pub struct Q {
    text: Cow<'static, str>,
    args: Vec<Arg>,
}

/// `q!("… ?1 … ?2", a, b)`: a statement with its values, for `exec`, `rows`, `one` and the rest.
#[macro_export]
macro_rules! q {
    ($sql:expr $(, $arg:expr)* $(,)?) => {
        $crate::sql::Q::new($sql)$(.bind_ref(&$arg))*
    };
}

impl Q {
    pub fn new(text: impl Into<Cow<'static, str>>) -> Q {
        Q { text: text.into(), args: Vec::new() }
    }

    pub fn bind_ref<T: ToArg + ?Sized>(mut self, v: &T) -> Q {
        self.args.push(v.to_arg());
        self
    }

    pub fn bind(mut self, v: impl Into<Arg>) -> Q {
        self.args.push(v.into());
        self
    }

    /// Values bound one after another, e.g. the ids of an `IN (…)` list made with `list`.
    pub fn bind_all<T: Into<Arg>>(mut self, vs: impl IntoIterator<Item = T>) -> Q {
        self.args.extend(vs.into_iter().map(Into::into));
        self
    }

    /// The statement as the database `d` wants it, and its values in the order they go.
    fn prepare(&self, d: Dialect) -> anyhow::Result<(String, AnyArguments)> {
        let nulls: Vec<bool> = self.args.iter().map(|a| *a == Arg::Null).collect();
        let (text, order) = translate(&self.text, d, &nulls)?;
        let text = if d == Dialect::Mysql { for_mysql(&text) } else { text };
        let mut args = AnyArguments::default();
        for i in order {
            let v = self.args.get(i).ok_or_else(|| anyhow!("?{} has no value in: {}", i + 1, self.text))?;
            let added = match v {
                Arg::Null => args.add(Option::<i64>::None),
                Arg::Int(n) => args.add(*n),
                Arg::Real(f) => args.add(*f),
                Arg::Text(s) => args.add(s.clone()),
                Arg::Blob(b) => args.add(b.clone()),
            };
            added.map_err(|e| anyhow!("binding ?{}: {e}", i + 1))?;
        }
        Ok((text, args))
    }

    fn what(&self) -> String {
        let one_line: String = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        one_line.chars().take(160).collect()
    }

    /// Runs it; returns how many rows it changed.
    pub async fn exec(&self, c: &mut Conn) -> anyhow::Result<u64> {
        let (text, args) = self.prepare(Dialect::of(c))?;
        let done = sqlx::query_with(AssertSqlSafe(text), args).execute(&mut *c).await.with_context(|| self.what())?;
        Ok(done.rows_affected())
    }

    /// Runs an INSERT and returns the new row's id.
    pub async fn insert(&self, c: &mut Conn) -> anyhow::Result<i64> {
        self.insert_keyed(c, "id").await
    }

    /// Runs an INSERT into a table whose key column is called `key` (`seq`), and returns the new
    /// row's key.
    pub async fn insert_keyed(&self, c: &mut Conn, key: &str) -> anyhow::Result<i64> {
        let d = Dialect::of(c);
        if d == Dialect::Postgres {
            let with = Q {
                text: format!("{} RETURNING {key}", self.text.trim_end().trim_end_matches(';')).into(),
                args: self.args.clone(),
            };
            return with.one(c).await;
        }
        let (text, args) = self.prepare(d)?;
        let done = sqlx::query_with(AssertSqlSafe(text), args).execute(&mut *c).await.with_context(|| self.what())?;
        done.last_insert_id.ok_or_else(|| anyhow!("no id for: {}", self.what()))
    }

    pub async fn rows(&self, c: &mut Conn) -> anyhow::Result<Vec<Row>> {
        let (text, args) = self.prepare(Dialect::of(c))?;
        let rows = sqlx::query_with(AssertSqlSafe(text), args).fetch_all(&mut *c).await.with_context(|| self.what())?;
        Ok(rows.into_iter().map(Row).collect())
    }

    pub async fn opt(&self, c: &mut Conn) -> anyhow::Result<Option<Row>> {
        let (text, args) = self.prepare(Dialect::of(c))?;
        let row =
            sqlx::query_with(AssertSqlSafe(text), args).fetch_optional(&mut *c).await.with_context(|| self.what())?;
        Ok(row.map(Row))
    }

    /// The one row it must return.
    pub async fn row(&self, c: &mut Conn) -> anyhow::Result<Row> {
        self.opt(c).await?.ok_or_else(|| NotFound(self.what()).into())
    }

    /// The first column of the one row it must return, e.g. a `count(*)`.
    pub async fn one<T: Col>(&self, c: &mut Conn) -> anyhow::Result<T> {
        self.row(c).await?.get(0)
    }

    /// The first column of its first row, if there is one.
    pub async fn opt_one<T: Col>(&self, c: &mut Conn) -> anyhow::Result<Option<T>> {
        self.opt(c).await?.map(|r| r.get(0)).transpose()
    }

    /// The first column of every row.
    pub async fn col<T: Col>(&self, c: &mut Conn) -> anyhow::Result<Vec<T>> {
        self.rows(c).await?.iter().map(|r| r.get(0)).collect()
    }
}

/// A query that had to return a row returned none; `is_not_found` tells it apart.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no row for: {}", self.0)
    }
}
impl std::error::Error for NotFound {}

pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NotFound>().is_some()
}

/// `?1, ?2, …, ?n` from `from`: placeholders for an `IN (…)` list bound with `bind_all`. An empty
/// list is `NULL`, which `IN` matches nothing to on every database (`IN ()` is SQLite's alone).
pub fn list(from: usize, n: usize) -> String {
    if n == 0 {
        return "NULL".into();
    }
    (from..from + n).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ")
}

/// The statement for `d`, and which value (0-based) goes to each placeholder in order. Strings,
/// quoted names and comments are left alone. A bare `?` takes the next number, as in SQLite.
///
/// On Postgres a NULL value is written into the statement as `NULL` instead of `$n`: a bound value
/// carries a type (BIGINT for a NULL, here), and Postgres refuses it in a column of another type,
/// where a literal NULL takes the type its place needs. `nulls` says which values are NULL.
fn translate(sql: &str, d: Dialect, nulls: &[bool]) -> anyhow::Result<(String, Vec<usize>)> {
    let n_args = nulls.len();
    let mut out = String::with_capacity(sql.len() + 8);
    let mut order = Vec::new();
    let mut next = 0usize; // the number a bare `?` gets
    let mut highest = 0usize;
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        match ch {
            b'\'' | b'"' | b'`' => {
                let end = sql[i + 1..].find(ch as char).map_or(b.len(), |j| i + 1 + j + 1);
                out.push_str(&sql[i..end]);
                i = end;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                let end = sql[i..].find('\n').map_or(b.len(), |j| i + j);
                out.push_str(&sql[i..end]);
                i = end;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = sql[i + 2..].find("*/").map_or(b.len(), |j| i + 2 + j + 2);
                out.push_str(&sql[i..end]);
                i = end;
            }
            b'?' => {
                let digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
                let num = if digits == 0 {
                    next + 1
                } else {
                    sql[i + 1..i + 1 + digits].parse::<usize>().context("placeholder number")?
                };
                if num == 0 {
                    anyhow::bail!("?0 in: {sql}");
                }
                next = num;
                highest = highest.max(num);
                match d {
                    Dialect::Sqlite => {
                        out.push('?');
                        out.push_str(&num.to_string());
                    }
                    Dialect::Postgres if nulls.get(num - 1) == Some(&true) => out.push_str("NULL"),
                    Dialect::Postgres => {
                        out.push('$');
                        out.push_str(&num.to_string());
                    }
                    Dialect::Mysql => {
                        out.push('?');
                        order.push(num - 1);
                    }
                }
                i += 1 + digits;
            }
            _ => {
                // Whole UTF-8 characters: a multi-byte one never holds a quote or `?`.
                let len = sql[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&sql[i..i + len]);
                i += len;
            }
        }
    }
    if highest > n_args {
        anyhow::bail!("?{highest} but {n_args} values in: {sql}");
    }
    if d != Dialect::Mysql {
        // Numbered: the values go in their own order, and each once.
        order = (0..n_args).collect();
    }
    Ok((out, order))
}

/// The statement as MySQL and MariaDB take it: the forms of SQLite's and Postgres's SQL they
/// don't know, rewritten (see the module's documentation). Upserts' assignments may refer to the
/// row's own columns and to `excluded.`; MySQL makes them in order, so none may read a column an
/// earlier one set.
pub(crate) fn for_mysql(sql: &str) -> String {
    let mut s = sql.replace(" IS NOT DISTINCT FROM ", " <=> ");
    let Some(at) = s.find("ON CONFLICT") else { return s };
    let rest = &s[at + "ON CONFLICT".len()..];
    let rest = rest.trim_start();
    // The conflict's columns, if named: MySQL's upsert is on any unique key.
    let rest =
        if let Some(r) = rest.strip_prefix('(') { r.split_once(')').map_or(r, |(_, r)| r).trim_start() } else { rest };
    let head = s[..at].trim_end().to_owned();
    if let Some(after) = rest.strip_prefix("DO NOTHING") {
        s = format!("{}{after}", head.replacen("INSERT INTO", "INSERT IGNORE INTO", 1));
    } else if let Some(set) = rest.strip_prefix("DO UPDATE SET") {
        let mut out = String::with_capacity(set.len() + 16);
        let mut rest = set;
        while let Some(i) = rest.find("excluded.") {
            let name_end = rest[i + 9..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .map_or(rest.len(), |j| i + 9 + j);
            out.push_str(&rest[..i]);
            out.push_str(&format!("VALUES({})", &rest[i + 9..name_end]));
            rest = &rest[name_end..];
        }
        out.push_str(rest);
        s = format!("{head} ON DUPLICATE KEY UPDATE{out}");
    }
    s
}

/// A row of a result.
pub struct Row(AnyRow);

impl std::fmt::Debug for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<String> = (0..self.len()).map(|i| self.name(i)).collect();
        write!(f, "Row({})", names.join(", "))
    }
}

impl Row {
    /// Column `i` (from 0) as `T`.
    pub fn get<T: Col>(&self, i: usize) -> anyhow::Result<T> {
        T::get(&self.0, i).with_context(|| format!("column {i} ({})", self.name(i)))
    }

    /// The column called `name` as `T`.
    pub fn by<T: Col>(&self, name: &str) -> anyhow::Result<T> {
        let i = self
            .0
            .columns()
            .iter()
            .position(|c| sqlx::Column::name(c) == name)
            .ok_or_else(|| anyhow!("no column {name}"))?;
        self.get(i)
    }

    pub fn len(&self) -> usize {
        self.0.columns().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn name(&self, i: usize) -> String {
        self.0.columns().get(i).map(|c| sqlx::Column::name(c).to_owned()).unwrap_or_default()
    }
}

/// What a column can be read as.
pub trait Col: Sized {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self>;
}

fn is_null(row: &AnyRow, i: usize) -> anyhow::Result<bool> {
    Ok(row.try_get_raw(i)?.is_null())
}

impl Col for i64 {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        if let Ok(v) = row.try_get::<i64, _>(i) {
            return Ok(v);
        }
        // A whole number SQLite handed back as a real (sum() of reals, a REAL column).
        let f: f64 = row.try_get(i)?;
        if f.fract() == 0.0 { Ok(f as i64) } else { Err(anyhow!("{f} isn't a whole number")) }
    }
}

macro_rules! int_col {
    ($($t:ty),*) => {$(
        impl Col for $t {
            fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
                let v = i64::get(row, i)?;
                <$t>::try_from(v).map_err(|_| anyhow!("{v} doesn't fit {}", stringify!($t)))
            }
        }
    )*};
}
int_col!(i32, i16, u32, u16, u8, usize, u64);

impl Col for bool {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        if let Ok(b) = row.try_get::<bool, _>(i) {
            return Ok(b);
        }
        Ok(i64::get(row, i)? != 0)
    }
}

impl Col for f64 {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        if let Ok(v) = row.try_get::<f64, _>(i) {
            return Ok(v);
        }
        Ok(row.try_get::<i64, _>(i)? as f64)
    }
}

impl Col for String {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        if let Ok(s) = row.try_get::<String, _>(i) {
            return Ok(s);
        }
        // A number where text was asked for (SQLite's columns take any type).
        if let Ok(n) = row.try_get::<i64, _>(i) {
            return Ok(n.to_string());
        }
        if let Ok(b) = row.try_get::<Vec<u8>, _>(i) {
            return String::from_utf8(b).map_err(|_| anyhow!("not UTF-8 text"));
        }
        Ok(row.try_get::<f64, _>(i)?.to_string())
    }
}

impl Col for Vec<u8> {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        if let Ok(b) = row.try_get::<Vec<u8>, _>(i) {
            return Ok(b);
        }
        Ok(row.try_get::<String, _>(i)?.into_bytes())
    }
}

impl Col for serde_json::Value {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        let s = String::get(row, i)?;
        Ok(serde_json::from_str(&s)?)
    }
}

impl<T: Col> Col for Option<T> {
    fn get(row: &AnyRow, i: usize) -> anyhow::Result<Self> {
        if is_null(row, i)? { Ok(None) } else { T::get(row, i).map(Some) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(sql: &str, d: Dialect, n: usize) -> (String, Vec<usize>) {
        translate(sql, d, &vec![false; n]).unwrap()
    }

    #[test]
    fn placeholders_are_translated_for_each_database() {
        let sql = "SELECT a FROM t WHERE b = ?1 AND c = ?2 OR d = ?1";
        assert_eq!(tr(sql, Dialect::Sqlite, 2).0, sql);
        assert_eq!(tr(sql, Dialect::Postgres, 2).0, "SELECT a FROM t WHERE b = $1 AND c = $2 OR d = $1");
        let (my, order) = tr(sql, Dialect::Mysql, 2);
        assert_eq!(my, "SELECT a FROM t WHERE b = ? AND c = ? OR d = ?");
        assert_eq!(order, [0, 1, 0], "a repeated number binds its value again");
        // Bare `?` counts on from the last number, as SQLite does.
        assert_eq!(tr("VALUES (?, ?, ?)", Dialect::Postgres, 3).0, "VALUES ($1, $2, $3)");
        assert_eq!(tr("x = ?2 AND y = ?", Dialect::Mysql, 3).1, [1, 2]);
    }

    #[test]
    fn strings_names_and_comments_keep_their_question_marks() {
        let sql = "SELECT '?1', \"a?\" FROM t -- why ?2\nWHERE x = ?1 /* ?3 */ AND y LIKE 'é?%'";
        assert_eq!(
            tr(sql, Dialect::Postgres, 1).0,
            "SELECT '?1', \"a?\" FROM t -- why ?2\nWHERE x = $1 /* ?3 */ AND y LIKE 'é?%'"
        );
        assert_eq!(tr("x = 'it''s' AND y = ?1", Dialect::Postgres, 1).0, "x = 'it''s' AND y = $1");
    }

    #[test]
    fn upserts_and_comparisons_are_rewritten_for_mysql() {
        assert_eq!(
            for_mysql("INSERT INTO t (a, b) VALUES (?, ?) ON CONFLICT DO NOTHING"),
            "INSERT IGNORE INTO t (a, b) VALUES (?, ?)"
        );
        assert_eq!(
            for_mysql("INSERT INTO t (a) SELECT a FROM u\n ON CONFLICT (a) DO NOTHING"),
            "INSERT IGNORE INTO t (a) SELECT a FROM u"
        );
        assert_eq!(
            for_mysql(
                "INSERT INTO settings (name, value) VALUES (?, ?)\n ON CONFLICT (name) DO UPDATE SET value = excluded.value, n = greatest(settings.n, excluded.n)"
            ),
            "INSERT INTO settings (name, value) VALUES (?, ?) ON DUPLICATE KEY UPDATE value = VALUES(value), n = greatest(settings.n, VALUES(n))"
        );
        assert_eq!(for_mysql("SELECT 1 WHERE ip IS NOT DISTINCT FROM ?"), "SELECT 1 WHERE ip <=> ?");
        assert_eq!(for_mysql("SELECT a FROM t"), "SELECT a FROM t");
    }

    #[test]
    fn a_missing_value_is_an_error() {
        assert!(translate("x = ?3", Dialect::Sqlite, &[false, false]).is_err());
        assert!(translate("x = ?0", Dialect::Sqlite, &[false, false]).is_err());
    }

    #[test]
    fn a_null_is_written_into_the_statement_on_postgres() {
        let sql = "INSERT INTO log (ip, detail, at) VALUES (?1, ?2, ?3)";
        let (pg, _) = translate(sql, Dialect::Postgres, &[true, false, true]).unwrap();
        assert_eq!(pg, "INSERT INTO log (ip, detail, at) VALUES (NULL, $2, NULL)");
        assert_eq!(translate(sql, Dialect::Sqlite, &[true, false, true]).unwrap().0, sql);
    }

    #[test]
    fn in_lists() {
        assert_eq!(list(3, 3), "?3, ?4, ?5");
        assert_eq!(list(1, 0), "NULL");
    }
}
