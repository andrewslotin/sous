//! Household members over HTTP: `GET /api/members` and `POST /api/members`.
use crate::AppState;
use crate::api::{self, ErrorBody};
use crate::members::{self, CreateError, NameError};
use crate::model::{Member, MemberList};
use crate::profile_api::{self, MAX_BODY_BYTES};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};

/// `/api/members`, matched before the API's year, date and week routes.
pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/members",
        get(list).post(create).fallback(method_not_allowed),
    )
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "GET,HEAD,POST")],
    )
        .into_response()
}

async fn list(State(state): State<AppState>) -> Response {
    match members::list_members(&state.pool).await {
        Ok(members) => api::json(StatusCode::OK, &MemberList { members }),
        Err(error) => api::unavailable(&error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PostBody {
    display_name: String,
}

/// The 409 body: the usual error object plus the member that already has the name.
#[derive(Serialize)]
struct NameTakenBody {
    error: ErrorBody,
    member: Member,
}

async fn create(State(state): State<AppState>, request: Request) -> Response {
    let Some(write) = state.profile_write.as_deref() else {
        return api::error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "Meal plans are temporarily unavailable.",
        );
    };
    let (parts, body) = request.into_parts();

    // 1. Host and Origin.
    if !profile_api::request_allowed(&parts.uri, &parts.headers, write) {
        return profile_api::forbidden();
    }
    // 2. The media type.
    if !profile_api::is_json(&parts.headers) {
        return api::error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "The request body must be application/json.",
        );
    }
    // 3. The body size, with or without Content-Length.
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY_BYTES).await else {
        return api::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "The request body must be at most 64 KiB.",
        );
    };
    // 4. The shape, then the name.
    // A derived `Deserialize` would also accept a JSON array of fields; only an object is valid.
    let is_object = bytes.trim_ascii_start().first() == Some(&b'{');
    let Some(body) = is_object
        .then(|| serde_json::from_slice::<PostBody>(&bytes).ok())
        .flatten()
    else {
        return profile_api::invalid_input(
            "The body must be a JSON object with a displayName string, and no other fields.",
        );
    };
    match members::create_member(&write.write_pool, &body.display_name).await {
        Ok(member) => api::json(StatusCode::CREATED, &member),
        Err(CreateError::InvalidName(error)) => profile_api::invalid_input(match error {
            NameError::Blank => "Your name can't be blank.",
            NameError::TooLong => "Your name must be at most 80 characters.",
            NameError::LineBreak => "Your name must be on one line.",
        }),
        Err(CreateError::Taken { existing }) => api::json(
            StatusCode::CONFLICT,
            &NameTakenBody {
                error: ErrorBody {
                    code: "member_name_taken",
                    message: "That name is already in use.",
                },
                member: existing,
            },
        ),
        Err(CreateError::Database(error)) => api::unavailable(&error),
    }
}
