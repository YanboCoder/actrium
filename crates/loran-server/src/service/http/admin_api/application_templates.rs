//! Operator-managed templates use the Realm package-selection contract.

use super::{AdminApiState, realm_writes_disabled_error};
use actr_protocol::realm_profile::RealmPackageSelection;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use platform::storage::db::get_database;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::sync::Arc;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApplicationTemplate {
    id: String,
    name: String,
    pub(super) selection: RealmPackageSelection,
}

impl ApplicationTemplate {
    fn validate(&mut self) -> Result<(), String> {
        if self.id.len() > 64
            || !self
                .id
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err("Template ID must start with a letter or digit and use at most 64 letters, digits, dots, underscores, or hyphens.".into());
        }
        if self.name.chars().any(char::is_control) {
            return Err("Template name cannot contain control characters.".into());
        }
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err("Template name must contain 1–64 characters.".into());
        }
        self.selection.check()?;
        self.name = name.to_owned();
        Ok(())
    }
}

type StoredTemplate = (String, String, String);
type ApiError = (StatusCode, Json<Value>);

fn error(status: StatusCode, message: impl Into<String>) -> ApiError {
    (status, Json(json!({ "error": message.into() })))
}

fn database_error(cause: sqlx::Error) -> ApiError {
    tracing::error!(%cause, "Application template database operation failed");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Application template storage is unavailable.",
    )
}

fn selection_error(cause: serde_json::Error) -> ApiError {
    tracing::error!(%cause, "Application template selection could not be decoded");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Application template selection is unavailable.",
    )
}

fn decoded(
    (id, name, selection): StoredTemplate,
) -> Result<ApplicationTemplate, serde_json::Error> {
    Ok(ApplicationTemplate {
        id,
        name,
        selection: serde_json::from_str(&selection)?,
    })
}

pub(super) async fn find(pool: &SqlitePool, id: &str) -> Result<ApplicationTemplate, ApiError> {
    let record = sqlx::query_as::<_, StoredTemplate>(
        "SELECT id, name, selection FROM application_template WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(database_error)?
    .ok_or_else(|| error(StatusCode::NOT_FOUND, "Application template not found."))?;
    decoded(record).map_err(selection_error)
}

async fn list() -> Result<Json<Vec<ApplicationTemplate>>, ApiError> {
    let rows = sqlx::query_as::<_, StoredTemplate>(
        "SELECT id, name, selection FROM application_template ORDER BY name, id",
    )
    .fetch_all(get_database().get_pool())
    .await
    .map_err(database_error)?;
    let templates = rows
        .into_iter()
        .map(decoded)
        .collect::<Result<_, _>>()
        .map_err(selection_error)?;
    Ok(Json(templates))
}

async fn create(
    State(state): State<Arc<AdminApiState>>,
    Json(mut template): Json<ApplicationTemplate>,
) -> Result<(StatusCode, Json<ApplicationTemplate>), ApiError> {
    if !state.realm_writes_enabled {
        return Err(realm_writes_disabled_error());
    }
    template
        .validate()
        .map_err(|message| error(StatusCode::BAD_REQUEST, message))?;
    let selection = serde_json::to_string(&template.selection).map_err(selection_error)?;
    let inserted = sqlx::query(
        "INSERT INTO application_template (id, name, selection) VALUES (?, ?, ?)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(&template.id)
    .bind(&template.name)
    .bind(selection)
    .execute(get_database().get_pool())
    .await
    .map_err(database_error)?;
    if inserted.rows_affected() == 0 {
        return Err(error(
            StatusCode::CONFLICT,
            "An application template with this ID already exists.",
        ));
    }
    Ok((StatusCode::CREATED, Json(template)))
}

async fn update(
    State(state): State<Arc<AdminApiState>>,
    Path(id): Path<String>,
    Json(mut template): Json<ApplicationTemplate>,
) -> Result<Json<ApplicationTemplate>, ApiError> {
    if !state.realm_writes_enabled {
        return Err(realm_writes_disabled_error());
    }
    if id != template.id {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Template ID cannot be changed.",
        ));
    }
    template
        .validate()
        .map_err(|message| error(StatusCode::BAD_REQUEST, message))?;
    let selection = serde_json::to_string(&template.selection).map_err(selection_error)?;
    let updated =
        sqlx::query("UPDATE application_template SET name = ?, selection = ? WHERE id = ?")
            .bind(&template.name)
            .bind(selection)
            .bind(&id)
            .execute(get_database().get_pool())
            .await
            .map_err(database_error)?;
    if updated.rows_affected() == 0 {
        return Err(error(
            StatusCode::NOT_FOUND,
            "Application template not found.",
        ));
    }
    Ok(Json(template))
}

async fn remove(
    State(state): State<Arc<AdminApiState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !state.realm_writes_enabled {
        return Err(realm_writes_disabled_error());
    }
    let deleted = sqlx::query("DELETE FROM application_template WHERE id = ?")
        .bind(id)
        .execute(get_database().get_pool())
        .await
        .map_err(database_error)?;
    if deleted.rows_affected() == 0 {
        return Err(error(
            StatusCode::NOT_FOUND,
            "Application template not found.",
        ));
    }
    Ok(Json(json!({ "success": true })))
}

pub(super) fn routes() -> Router<Arc<AdminApiState>> {
    Router::new()
        .route("/admin/api/application-templates", get(list).post(create))
        .route(
            "/admin/api/application-templates/{id}",
            put(update).delete(remove),
        )
}
