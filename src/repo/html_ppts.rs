//! All SQL for `html_ppts` (see migrations/0005_html_ppts.sql).
//!
//! Each row is one self-contained HTML slide deck. Reads filter
//! `deleted_at IS NULL`; deletion is soft (posts/pages convention).

use sqlx::MySqlPool;

use crate::models::entities::HtmlPptRow;

/// `GET /api/html-ppts/{id}` and the admin single-deck GET.
pub async fn find_by_id(pool: &MySqlPool, id: u64) -> Result<Option<HtmlPptRow>, sqlx::Error> {
    sqlx::query_as::<_, HtmlPptRow>(
        "SELECT id, created_at, updated_at, title, content \
         FROM html_ppts WHERE deleted_at IS NULL AND id = ? LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// `GET /api/admin/html-ppts`: newest first, paginated.
pub async fn list(
    pool: &MySqlPool,
    limit: i64,
    offset: i64,
) -> Result<Vec<HtmlPptRow>, sqlx::Error> {
    sqlx::query_as::<_, HtmlPptRow>(
        "SELECT id, created_at, updated_at, title, content \
         FROM html_ppts WHERE deleted_at IS NULL ORDER BY id DESC LIMIT ? OFFSET ?",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// Count for [`list`].
pub async fn count(pool: &MySqlPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM html_ppts WHERE deleted_at IS NULL")
        .fetch_one(pool)
        .await
}

pub async fn create(pool: &MySqlPool, title: &str, content: &str) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO html_ppts (created_at, updated_at, title, content) \
         VALUES (NOW(3), NOW(3), ?, ?)",
    )
    .bind(title)
    .bind(content)
    .execute(pool)
    .await?;
    Ok(result.last_insert_id())
}

pub async fn update(
    pool: &MySqlPool,
    id: u64,
    title: &str,
    content: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE html_ppts SET title = ?, content = ?, updated_at = NOW(3) WHERE id = ?")
        .bind(title)
        .bind(content)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Soft delete: the row is kept so an old binary keeps working and the deck
/// stays restorable manually, mirroring posts/pages.
pub async fn soft_delete(pool: &MySqlPool, id: u64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE html_ppts SET deleted_at = NOW(3) WHERE id = ? AND deleted_at IS NULL")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
