//! People's database functions on rusqlite, as they were before sqlx (M25.2), for code that
//! hasn't moved yet. They go once nothing calls them.

use rusqlite::{Connection, OptionalExtension};

/// Whose name this is or was: every username a person ever had stays theirs, renamed or removed
/// (the second review), since authors are kept as text.
pub fn name_owner(conn: &Connection, name: &str) -> anyhow::Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT person_id FROM people_names WHERE name = ?1
             UNION SELECT id FROM people WHERE username = ?1 COLLATE NOCASE LIMIT 1",
            [name.trim()],
            |r| r.get(0),
        )
        .optional()?)
}
