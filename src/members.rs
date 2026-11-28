//! Household members: a UUID and a unique display name each, independent of plans and the profile.
//!
//! [`create_member`] is the only code that writes `household_members`.
use crate::model::Member;
use sqlx::{Row, SqliteConnection, SqlitePool};

/// The longest display name, in Unicode scalar values, after trimming.
pub const MAX_NAME_CHARS: usize = 80;

/// Why a display name is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Blank,
    TooLong,
    LineBreak,
}

/// Unicode line breaks: LF, CR, VT, FF, NEL, LS and PS.
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// The trimmed, valid display name. Trimming comes first, so a trailing line break is just whitespace.
pub fn validate_name(raw: &str) -> Result<String, NameError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(NameError::Blank);
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(NameError::TooLong);
    }
    if trimmed.chars().any(is_line_break) {
        return Err(NameError::LineBreak);
    }
    Ok(trimmed.to_owned())
}

/// Case-folded key of an already trimmed name.
pub fn name_key(trimmed: &str) -> String {
    caseless::default_case_fold_str(trimmed)
}

fn member_from(row: &sqlx::sqlite::SqliteRow) -> Result<Member, sqlx::Error> {
    Ok(Member {
        id: row.try_get("id")?,
        display_name: row.try_get("display_name")?,
    })
}

/// Ordered by `name_key`, then `id`. One statement.
pub async fn list_members(pool: &SqlitePool) -> Result<Vec<Member>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    list_members_in(&mut conn).await
}

/// [`list_members`] on a caller-provided connection or transaction.
pub async fn list_members_in(conn: &mut SqliteConnection) -> Result<Vec<Member>, sqlx::Error> {
    sqlx::query("SELECT id, display_name FROM household_members ORDER BY name_key, id")
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(member_from)
        .collect()
}

/// Why a member could not be created.
#[derive(Debug)]
pub enum CreateError {
    InvalidName(NameError),
    /// A member with the same `name_key` exists; it is returned as stored.
    Taken {
        existing: Member,
    },
    /// Logged by the caller; never shown.
    Database(sqlx::Error),
}

impl From<sqlx::Error> for CreateError {
    fn from(error: sqlx::Error) -> Self {
        CreateError::Database(error)
    }
}

/// Validate, then in one `BEGIN IMMEDIATE` transaction on the write pool: look up `name_key`; if found,
/// `Taken`; else insert a new UUID v4 and commit. If the INSERT still fails with a UNIQUE violation on
/// `name_key` (the database guard), roll back, read the existing row and return `Taken`.
pub async fn create_member(
    write_pool: &SqlitePool,
    display_name: &str,
) -> Result<Member, CreateError> {
    create_member_with_pause(write_pool, display_name, std::future::ready(())).await
}

/// Test seam: `pause` is awaited inside the transaction after the lookup, before the insert.
#[doc(hidden)]
pub async fn create_member_with_pause(
    write_pool: &SqlitePool,
    display_name: &str,
    pause: impl std::future::Future<Output = ()>,
) -> Result<Member, CreateError> {
    let display_name = validate_name(display_name).map_err(CreateError::InvalidName)?;
    let key = name_key(&display_name);

    let mut tx = write_pool.begin_with("BEGIN IMMEDIATE").await?;
    let outcome = insert(&mut tx, display_name, &key, pause).await;
    match outcome {
        Ok(member) => {
            tx.commit().await?;
            Ok(member)
        }
        Err(error) => {
            // Roll back now so the write lock is released before the caller sees the error.
            let _ = tx.rollback().await;
            match error {
                CreateError::Database(sqlx::Error::Database(db)) if db.is_unique_violation() => {
                    let existing = find_by_key(write_pool, &key).await?;
                    Err(CreateError::Taken { existing })
                }
                other => Err(other),
            }
        }
    }
}

async fn find_by_key(pool: &SqlitePool, key: &str) -> Result<Member, sqlx::Error> {
    let row = sqlx::query("SELECT id, display_name FROM household_members WHERE name_key = ?")
        .bind(key)
        .fetch_one(pool)
        .await?;
    member_from(&row)
}

async fn insert(
    conn: &mut SqliteConnection,
    display_name: String,
    key: &str,
    pause: impl std::future::Future<Output = ()>,
) -> Result<Member, CreateError> {
    let existing = sqlx::query("SELECT id, display_name FROM household_members WHERE name_key = ?")
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(row) = existing {
        return Err(CreateError::Taken {
            existing: member_from(&row)?,
        });
    }
    pause.await;
    let id = uuid::Uuid::new_v4().hyphenated().to_string();
    sqlx::query("INSERT INTO household_members (id, display_name, name_key) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(&display_name)
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(Member { id, display_name })
}
