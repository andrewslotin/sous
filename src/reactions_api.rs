//! Meal reactions over HTTP: `PUT` and `DELETE /api/meals/{mealId}/reactions/{memberId}`.
use crate::AppState;
use crate::api;
use crate::model::ReactionValue;
use crate::profile_api::{self, MAX_BODY_BYTES, ProfileWrite};
use crate::queries::is_canonical_uuid;
use crate::reactions::{self, ReactionError};
use axum::Router;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use serde::Deserialize;

/// `/api/meals/{meal_id}/reactions/{member_id}`, matched before the API's year, date and week routes.
pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/meals/{meal_id}/reactions/{member_id}",
        put(put_reaction)
            .delete(delete_reaction)
            .fallback(method_not_allowed),
    )
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "PUT,DELETE")],
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutBody {
    value: String,
}

fn not_configured() -> Response {
    api::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
        "Meal plans are temporarily unavailable.",
    )
}

fn invalid_ids() -> Response {
    profile_api::invalid_input("The meal and member ids must be lowercase UUIDs.")
}

fn invalid_body() -> Response {
    profile_api::invalid_input(
        "The body must be a JSON object with a value of \"like\" or \"dislike\", and no other fields.",
    )
}

/// The 404 or 503 for a failed pair check or write.
fn failure(error: ReactionError) -> Response {
    match error {
        ReactionError::MealNotFound => {
            api::error(StatusCode::NOT_FOUND, "meal_not_found", "No such meal.")
        }
        ReactionError::MemberNotFound => api::error(
            StatusCode::NOT_FOUND,
            "member_not_found",
            "No such household member.",
        ),
        ReactionError::Database(error) => api::unavailable(&error),
    }
}

/// Checks 1 to 3 of the documented order, shared by both methods: Host and Origin, the path ids, then
/// that the meal and the member exist.
#[allow(clippy::result_large_err)]
async fn check_target<'a>(
    write: &'a ProfileWrite,
    parts: &Parts,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<(&'a ProfileWrite, String, String), Response> {
    if !profile_api::request_allowed(&parts.uri, &parts.headers, write) {
        return Err(profile_api::forbidden());
    }
    let Ok(Path((meal_id, member_id))) = path else {
        return Err(invalid_ids());
    };
    if !is_canonical_uuid(&meal_id) || !is_canonical_uuid(&member_id) {
        return Err(invalid_ids());
    }
    reactions::check_pair(&write.write_pool, &meal_id, &member_id)
        .await
        .map_err(failure)?;
    Ok((write, meal_id, member_id))
}

async fn put_reaction(
    State(state): State<AppState>,
    path: Result<Path<(String, String)>, PathRejection>,
    request: Request,
) -> Response {
    let Some(write) = state.profile_write.as_deref() else {
        return not_configured();
    };
    let (parts, body) = request.into_parts();
    let (write, meal_id, member_id) = match check_target(write, &parts, path).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    // 4. The media type.
    if !profile_api::is_json(&parts.headers) {
        return api::error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "The request body must be application/json.",
        );
    }
    // 5. The body size, with or without Content-Length.
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY_BYTES).await else {
        return api::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "The request body must be at most 64 KiB.",
        );
    };
    // 6. The shape, then the value. A derived `Deserialize` would also accept a JSON array of fields;
    // only an object is valid.
    let is_object = bytes.trim_ascii_start().first() == Some(&b'{');
    let value = is_object
        .then(|| serde_json::from_slice::<PutBody>(&bytes).ok())
        .flatten()
        .and_then(|body| ReactionValue::parse(&body.value));
    let Some(value) = value else {
        return invalid_body();
    };
    // 7 and 8.
    match reactions::set_reaction(&write.write_pool, &meal_id, &member_id, value).await {
        Ok(reaction) => api::json(StatusCode::OK, &reaction),
        Err(error) => failure(error),
    }
}

async fn delete_reaction(
    State(state): State<AppState>,
    path: Result<Path<(String, String)>, PathRejection>,
    request: Request,
) -> Response {
    let Some(write) = state.profile_write.as_deref() else {
        return not_configured();
    };
    // Any body and content type are ignored.
    let (parts, _body) = request.into_parts();
    let (write, meal_id, member_id) = match check_target(write, &parts, path).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    match reactions::clear_reaction(&write.write_pool, &meal_id, &member_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failure(error),
    }
}
