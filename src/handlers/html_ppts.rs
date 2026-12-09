//! HTML PPT deck endpoints (see migration 0005): the public deck fetch used by
//! the embedded player and the admin CRUD.
//!
//! A deck is one self-contained HTML slide deck; posts/pages embed it by ID
//! via `<div class="html-ppt" data-ppt-id="ID"></div>` in the markdown body.
//! Additive surface — no Go baseline contract to preserve.
//!
//! Deck HTML is rendered in a sandboxed iframe (`srcdoc`) by the frontend,
//! under the same trust model as the raw HTML already allowed in post bodies
//! (`markdown.rs` renders with `unsafe = true`). The public read is
//! unauthenticated so published posts can load their decks; management sits
//! behind the admin/API-token layers like posts and pages.

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;

use crate::error::AppError;
use crate::models::{HtmlPptDto, HtmlPptListResponse, HtmlPptSummaryDto, MessageResponse};
use crate::repo::html_ppts;
use crate::services::params::parse_gin_int;
use crate::state::SharedState;

/// Deck bodies are full HTML files and can carry inline styles/images, so the
/// default 2 MiB JSON limit is lifted on create/update; this manual cap keeps
/// an accidental paste from exhausting memory. 10 MiB comfortably fits decks
/// that inline their assets.
const MAX_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// `GET /api/html-ppts/{id}` — the embedded player's fetch, unauthenticated.
///
/// The `{id}` segment is parsed GORM-style: a non-numeric or non-positive id
/// finds nothing and returns 404 rather than a routing error, matching how
/// `parse_gin_int` behaves on the admin id routes.
pub async fn get_html_ppt(
    State(state): State<SharedState>,
    Path(raw_id): Path<String>,
) -> Result<Json<HtmlPptDto>, AppError> {
    let id = parse_gin_int(&raw_id);
    if id <= 0 {
        return Err(AppError::NotFound("PPT not found"));
    }
    let row = html_ppts::find_by_id(&state.db, id as u64)
        .await
        .map_err(internal)?
        .ok_or(AppError::NotFound("PPT not found"))?;
    Ok(Json(HtmlPptDto::from_row(row, state.tz)))
}

#[derive(Debug, Default, Deserialize)]
pub struct HtmlPptListQuery {
    page: Option<String>,
    page_size: Option<String>,
}

/// `GET /api/admin/html-ppts` — management table, newest first.
pub async fn get_admin_html_ppts(
    State(state): State<SharedState>,
    Query(query): Query<HtmlPptListQuery>,
) -> Result<Json<HtmlPptListResponse>, AppError> {
    let page = query.page.as_deref().map(parse_gin_int).unwrap_or(1);
    let page_size = query.page_size.as_deref().map(parse_gin_int).unwrap_or(20);
    let (limit, offset) = pagination(page, page_size);

    let (total, rows) = tokio::try_join!(
        html_ppts::count(&state.db),
        html_ppts::list(&state.db, limit, offset)
    )
    .map_err(internal)?;

    let list = rows
        .into_iter()
        .map(|row| HtmlPptSummaryDto::from_row(row, state.tz))
        .collect();
    Ok(Json(HtmlPptListResponse {
        list,
        page,
        page_size,
        total,
    }))
}

/// `GET /api/admin/html-ppts/_id/{id}` — full deck including content.
pub async fn get_admin_html_ppt(
    State(state): State<SharedState>,
    Path(raw_id): Path<String>,
) -> Result<Json<HtmlPptDto>, AppError> {
    let id = parse_gin_int(&raw_id);
    if id <= 0 {
        return Err(AppError::NotFound("PPT not found"));
    }
    let row = html_ppts::find_by_id(&state.db, id as u64)
        .await
        .map_err(internal)?
        .ok_or(AppError::NotFound("PPT not found"))?;
    Ok(Json(HtmlPptDto::from_row(row, state.tz)))
}

#[derive(Debug, Default, Deserialize)]
struct SaveHtmlPptRequest {
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
}

/// `POST /api/admin/html-ppts`.
pub async fn create_html_ppt(
    State(state): State<SharedState>,
    body: Result<Bytes, BytesRejection>,
) -> Result<(StatusCode, Json<HtmlPptDto>), AppError> {
    let request = parse_deck_body(&body)?;

    let id = html_ppts::create(&state.db, &request.title, &request.content)
        .await
        .map_err(|err| AppError::internal_msg("Failed to create PPT", err))?;

    let row = html_ppts::find_by_id(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::NotFound("PPT not found"))?;
    Ok((
        StatusCode::CREATED,
        Json(HtmlPptDto::from_row(row, state.tz)),
    ))
}

/// `PUT /api/admin/html-ppts/_id/{id}` — replace title/content wholesale;
/// decks are edited as whole files, there is no partial-update surface.
pub async fn update_html_ppt(
    State(state): State<SharedState>,
    Path(raw_id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<HtmlPptDto>, AppError> {
    let id = parse_gin_int(&raw_id);
    if id <= 0 {
        return Err(AppError::NotFound("PPT not found"));
    }
    let request = parse_deck_body(&body)?;

    let Some(row) = html_ppts::find_by_id(&state.db, id as u64)
        .await
        .map_err(internal)?
    else {
        return Err(AppError::NotFound("PPT not found"));
    };

    html_ppts::update(&state.db, row.id, &request.title, &request.content)
        .await
        .map_err(|err| AppError::internal_msg("Failed to update PPT", err))?;

    let row = html_ppts::find_by_id(&state.db, row.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::NotFound("PPT not found"))?;
    Ok(Json(HtmlPptDto::from_row(row, state.tz)))
}

/// `DELETE /api/admin/html-ppts/_id/{id}` — soft delete.
///
/// Registered under `admin_or_api_key_middleware`, whose token path only
/// accepts GET/POST/PUT, so an API token cannot delete a deck.
pub async fn delete_html_ppt(
    State(state): State<SharedState>,
    Path(raw_id): Path<String>,
) -> Result<Json<MessageResponse>, AppError> {
    let id = parse_gin_int(&raw_id);
    if id > 0 {
        html_ppts::soft_delete(&state.db, id as u64)
            .await
            .map_err(|err| AppError::internal_msg("Failed to delete PPT", err))?;
    }
    Ok(Json(MessageResponse {
        message: "PPT deleted",
    }))
}

/// Shared validation for create/update: JSON body, non-empty title and
/// content, size cap (see [`MAX_CONTENT_BYTES`]).
fn parse_deck_body(body: &Result<Bytes, BytesRejection>) -> Result<SaveHtmlPptRequest, AppError> {
    let bytes = body
        .as_ref()
        .map_err(|_| AppError::BadRequest("Invalid request"))?;
    if bytes.len() > MAX_CONTENT_BYTES {
        return Err(AppError::BadRequest("PPT content too large"));
    }
    let request: SaveHtmlPptRequest =
        serde_json::from_slice(bytes).map_err(|_| AppError::BadRequest("Invalid request"))?;
    if request.title.trim().is_empty() || request.content.trim().is_empty() {
        return Err(AppError::BadRequest("Invalid request"));
    }
    Ok(request)
}

/// GORM pagination semantics (mirrors `handlers/posts.rs::pagination`).
fn pagination(page: i64, page_size: i64) -> (i64, i64) {
    let offset = (page - 1).wrapping_mul(page_size);
    let limit = if page_size < 0 { i64::MAX } else { page_size };
    (limit, offset.max(0))
}

fn internal(err: sqlx::Error) -> AppError {
    AppError::internal_msg("Internal server error", err)
}
