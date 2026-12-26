use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What a request fails with, as the client sees it.
#[derive(Debug)]
pub enum Error {
    Status(StatusCode, String),
    Db(sqlx::Error),
}

impl Error {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Error {
        Error::Status(status, message.into())
    }

    pub fn not_found(what: &str) -> Error {
        Error::new(StatusCode::NOT_FOUND, format!("no such {what}"))
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Error {
        Error::Db(e)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Error::Status(status, message) => (status, message),
            Error::Db(sqlx::Error::RowNotFound) => (StatusCode::NOT_FOUND, "not found".into()),
            // A rule the database keeps: its name says which.
            Error::Db(sqlx::Error::Database(e)) if e.constraint().is_some() => match e.constraint().unwrap() {
                "users_email_taken" => (StatusCode::CONFLICT, "that email has an account".into()),
                "products_stock_left" => (StatusCode::CONFLICT, "not enough in stock".into()),
                "products_price_positive" => (StatusCode::UNPROCESSABLE_ENTITY, "a price is more than 0".into()),
                other => (StatusCode::UNPROCESSABLE_ENTITY, format!("breaks {other}")),
            },
            Error::Db(e) => {
                tracing::error!(error = %e, "database");
                (StatusCode::INTERNAL_SERVER_ERROR, "something broke".into())
            }
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}
