//! The rusqlite versions of push's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::db::Db;
use crate::util::now_ms;
use aes_gcm::Aes128Gcm;
use aes_gcm::aead::{Aead, KeyInit};
use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::{PublicKey, SecretKey};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::path::Path;

use super::*;

/// Keeps a browser's subscription for a person (a browser that moves to another person moves too).
pub fn save_subscription(conn: &Connection, sub: &Subscription, device: &str, person: i64) -> anyhow::Result<()> {
    check_push_host(&sub.endpoint)?;
    // Validate the keys now rather than at the first push.
    let p256dh = B64.decode(sub.keys.p256dh.trim_end_matches('=')).context("p256dh isn't base64url")?;
    PublicKey::from_sec1_bytes(&p256dh).context("p256dh isn't a P-256 key")?;
    let auth = B64.decode(sub.keys.auth.trim_end_matches('=')).context("auth isn't base64url")?;
    if auth.len() != 16 {
        bail!("auth must be 16 bytes");
    }
    // A browser's endpoint stays with the person who subscribed it: another can't take it over
    // (the security review).
    let n = conn.execute(
        "INSERT INTO push_subscriptions (endpoint, p256dh, auth, device, created_at, person_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (endpoint) DO UPDATE SET p256dh = excluded.p256dh, auth = excluded.auth, device = excluded.device
         WHERE push_subscriptions.person_id IS excluded.person_id",
        params![sub.endpoint, sub.keys.p256dh, sub.keys.auth, device, now_ms(), person],
    )?;
    if n == 0 {
        bail!("this browser gets someone else's notifications; they turn them off first");
    }
    Ok(())
}

pub fn remove_subscription(conn: &Connection, endpoint: &str) -> anyhow::Result<bool> {
    Ok(conn.execute("DELETE FROM push_subscriptions WHERE endpoint = ?1", [endpoint])? > 0)
}

/// Removes one of the person's own devices; another's is left alone.
pub fn remove_device(conn: &Connection, id: i64, person: i64) -> anyhow::Result<bool> {
    Ok(conn.execute("DELETE FROM push_subscriptions WHERE id = ?1 AND person_id = ?2", [id, person])? > 0)
}

/// A person's devices.
pub fn devices(conn: &Connection, person: i64) -> anyhow::Result<Vec<DeviceRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, device, created_at, last_ok_at, last_error FROM push_subscriptions WHERE person_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([person], |r| {
        Ok(DeviceRow {
            id: r.get(0)?,
            device: r.get(1)?,
            created_at: r.get(2)?,
            last_ok_at: r.get(3)?,
            last_error: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Whether a person gets pushes of `kind` (each person's own choice, D-270). A device without a
/// person (from before people) follows the old shared switches.
pub fn is_enabled(conn: &Connection, person: Option<i64>, kind: Kind) -> anyhow::Result<bool> {
    let get = |key: String| -> anyhow::Result<Option<String>> {
        Ok(conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    };
    let v = match person {
        Some(p) => get(format!("person.{p}.notify.{}", kind.key()))?,
        None => get(format!("notify.{}", kind.key()))?,
    };
    Ok(v.as_deref() != Some("off"))
}

pub fn set_enabled(conn: &Connection, person: i64, kind: Kind, on: bool) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![format!("person.{person}.notify.{}", kind.key()), if on { "on" } else { "off" }],
    )?;
    Ok(())
}
