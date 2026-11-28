//! Meal reactions: one member's like or dislike of one stored meal occurrence.
//!
//! [`set_reaction`] and [`clear_reaction`] are the only code that writes `meal_reactions` outside the
//! week replacement in `save`, which carries retained rows across it. Reactions are not part of a week's
//! revision or its document. MCP reads them (feature 24) but never writes them.
use crate::model::{MemberReaction, Reaction, ReactionValue};
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::collections::HashMap;

/// Why a reaction could not be written.
#[derive(Debug)]
pub enum ReactionError {
    MealNotFound,
    MemberNotFound,
    /// Logged by the caller; never shown.
    Database(sqlx::Error),
}

impl From<sqlx::Error> for ReactionError {
    fn from(error: sqlx::Error) -> Self {
        ReactionError::Database(error)
    }
}

/// Both records exist: the meal first, then the member.
async fn check_pair_in(
    conn: &mut SqliteConnection,
    meal_id: &str,
    member_id: &str,
) -> Result<(), ReactionError> {
    if sqlx::query("SELECT 1 FROM meals WHERE id = ?")
        .bind(meal_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_none()
    {
        return Err(ReactionError::MealNotFound);
    }
    if sqlx::query("SELECT 1 FROM household_members WHERE id = ?")
        .bind(member_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_none()
    {
        return Err(ReactionError::MemberNotFound);
    }
    Ok(())
}

/// Both records exist: meal first (`MealNotFound`), then member (`MemberNotFound`). One read on `pool`.
pub async fn check_pair(
    pool: &SqlitePool,
    meal_id: &str,
    member_id: &str,
) -> Result<(), ReactionError> {
    let mut conn = pool.acquire().await?;
    check_pair_in(&mut conn, meal_id, member_id).await
}

/// In one `BEGIN IMMEDIATE` transaction on the write pool: re-check meal then member, then upsert the
/// pair. Returns the stored row.
pub async fn set_reaction(
    write_pool: &SqlitePool,
    meal_id: &str,
    member_id: &str,
    value: ReactionValue,
) -> Result<Reaction, ReactionError> {
    let mut tx = write_pool.begin_with("BEGIN IMMEDIATE").await?;
    let outcome = async {
        check_pair_in(&mut tx, meal_id, member_id).await?;
        sqlx::query(
            "INSERT INTO meal_reactions (meal_id, member_id, value) VALUES (?, ?, ?) \
             ON CONFLICT (meal_id, member_id) DO UPDATE SET value = excluded.value",
        )
        .bind(meal_id)
        .bind(member_id)
        .bind(value.as_str())
        .execute(&mut *tx)
        .await?;
        Ok::<_, ReactionError>(Reaction {
            meal_id: meal_id.to_owned(),
            member_id: member_id.to_owned(),
            value,
        })
    }
    .await;
    finish(tx, outcome).await
}

/// In one `BEGIN IMMEDIATE` transaction on the write pool: re-check meal then member, then delete only
/// that pair. An absent pair is `Ok`.
pub async fn clear_reaction(
    write_pool: &SqlitePool,
    meal_id: &str,
    member_id: &str,
) -> Result<(), ReactionError> {
    let mut tx = write_pool.begin_with("BEGIN IMMEDIATE").await?;
    let outcome = async {
        check_pair_in(&mut tx, meal_id, member_id).await?;
        sqlx::query("DELETE FROM meal_reactions WHERE meal_id = ? AND member_id = ?")
            .bind(meal_id)
            .bind(member_id)
            .execute(&mut *tx)
            .await?;
        Ok::<_, ReactionError>(())
    }
    .await;
    finish(tx, outcome).await
}

/// Commit on success; on failure roll back first, so the write lock is released before the caller
/// sees the error.
async fn finish<T>(
    tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    outcome: Result<T, ReactionError>,
) -> Result<T, ReactionError> {
    match outcome {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// Current reactions to the given meals with each member's display name, grouped by meal id. Each group is
/// ordered by the member's `name_key`, then id. Meals without reactions are absent from the map.
pub async fn member_reactions_for(
    conn: &mut SqliteConnection,
    meal_ids: &[String],
) -> Result<HashMap<String, Vec<MemberReaction>>, sqlx::Error> {
    let mut grouped: HashMap<String, Vec<MemberReaction>> = HashMap::new();
    if meal_ids.is_empty() {
        return Ok(grouped);
    }
    let ids = serde_json::to_string(meal_ids).map_err(|error| sqlx::Error::Encode(error.into()))?;
    let rows = sqlx::query(
        "SELECT r.meal_id, r.member_id, h.display_name, r.value \
         FROM meal_reactions r \
         JOIN household_members h ON h.id = r.member_id \
         WHERE r.meal_id IN (SELECT value FROM json_each(?1)) \
         ORDER BY r.meal_id, h.name_key, h.id",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        let value: String = row.try_get("value")?;
        let reaction = ReactionValue::parse(&value)
            .ok_or_else(|| sqlx::Error::Decode(format!("bad reaction value {value:?}").into()))?;
        grouped
            .entry(row.try_get("meal_id")?)
            .or_default()
            .push(MemberReaction {
                member_id: row.try_get("member_id")?,
                display_name: row.try_get("display_name")?,
                reaction,
            });
    }
    Ok(grouped)
}

/// Reactions for the meals of week `week_id`, ordered by weekday, meal position, member `name_key`,
/// member id.
pub async fn reactions_in_week(
    conn: &mut SqliteConnection,
    week_id: &str,
) -> Result<Vec<Reaction>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT r.meal_id, r.member_id, r.value \
         FROM meal_reactions r \
         JOIN meals m ON m.id = r.meal_id \
         JOIN days d ON d.id = m.day_id \
         JOIN household_members h ON h.id = r.member_id \
         WHERE d.week_id = ? \
         ORDER BY d.weekday, m.position, h.name_key, h.id",
    )
    .bind(week_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let value: String = row.try_get("value")?;
            Ok(Reaction {
                meal_id: row.try_get("meal_id")?,
                member_id: row.try_get("member_id")?,
                value: ReactionValue::parse(&value).ok_or_else(|| {
                    sqlx::Error::Decode(format!("bad reaction value {value:?}").into())
                })?,
            })
        })
        .collect()
}
