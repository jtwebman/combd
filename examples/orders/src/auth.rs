use crate::error::{Error, Result};
use crate::App;
use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct Login {
    email: String,
    password: String,
}

#[derive(Serialize)]
pub struct Session {
    token: Uuid,
    expires_at: DateTime<Utc>,
}

/// Who's asking, for handlers behind `require_user`.
#[derive(Clone, Copy)]
pub struct User(pub Uuid);

pub async fn sign_up(State(app): State<App>, Json(login): Json<Login>) -> Result<(StatusCode, Json<Session>)> {
    if !login.email.contains('@') || login.password.len() < 8 {
        return Err(Error::new(StatusCode::UNPROCESSABLE_ENTITY, "an email, and a password of 8 characters or more"));
    }
    // Hashing takes tens of ms of CPU: not on the threads that serve requests.
    let hash = tokio::task::spawn_blocking(move || {
        Argon2::default().hash_password(login.password.as_bytes(), &SaltString::generate(&mut OsRng)).map(|h| h.to_string())
    })
    .await
    .unwrap()
    .map_err(|_| Error::new(StatusCode::UNPROCESSABLE_ENTITY, "that password can't be used"))?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, email, password_hash) VALUES ($1, $2, $3)").bind(id).bind(&login.email).bind(hash).execute(&app.db).await?;
    tracing::info!(user = %id, "signed up");
    Ok((StatusCode::CREATED, Json(start_session(&app, id).await?)))
}

pub async fn log_in(State(app): State<App>, Json(login): Json<Login>) -> Result<Json<Session>> {
    let wrong = || Error::new(StatusCode::UNAUTHORIZED, "wrong email or password");
    let (id, hash): (Uuid, String) =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE email = $1").bind(&login.email).fetch_optional(&app.db).await?.ok_or_else(wrong)?;
    let right = tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|hash| Argon2::default().verify_password(login.password.as_bytes(), &hash).is_ok())
    })
    .await
    .unwrap();
    if !right {
        return Err(wrong());
    }
    Ok(Json(start_session(&app, id).await?))
}

async fn start_session(app: &App, user: Uuid) -> Result<Session> {
    let session = Session { token: Uuid::new_v4(), expires_at: Utc::now() + Duration::days(7) };
    sqlx::query("INSERT INTO sessions (token, user_id, expires_at) VALUES ($1, $2, $3)").bind(session.token).bind(user).bind(session.expires_at).execute(&app.db).await?;
    Ok(session)
}

/// Middleware: only with a session's token, `Authorization: Bearer <token>`.
pub async fn require_user(State(app): State<App>, mut req: Request, next: Next) -> Result<Response> {
    let token = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).and_then(|t| t.parse::<Uuid>().ok());
    let user: Option<Uuid> = match token {
        Some(token) => sqlx::query_scalar("SELECT user_id FROM sessions WHERE token = $1 AND expires_at > now()").bind(token).fetch_optional(&app.db).await?,
        None => None,
    };
    let user = user.ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, "log in first"))?;
    req.extensions_mut().insert(User(user));
    Ok(next.run(req).await)
}
