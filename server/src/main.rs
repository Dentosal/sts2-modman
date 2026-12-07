use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    Form, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequestParts, Path, Query, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use clap::{Parser, Subcommand};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_MOD_SIZE: usize = 256 * 1024 * 1024;
const INVITE_TTL_SECS: i64 = 7 * 24 * 3600;

#[derive(Parser)]
struct Cli {
    /// Path to the SQLite database file
    #[arg(long, env = "MODMAN_DB", default_value = "modman.sqlite3", global = true)]
    db: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the web server
    Serve {
        #[arg(long, env = "MODMAN_LISTEN", default_value = "127.0.0.1:8080")]
        listen: SocketAddr,
    },
    /// Create a single-use signup link and print it
    Invite {
        /// Public URL of the server, used to build the link
        #[arg(long, env = "MODMAN_BASE_URL", default_value = "http://127.0.0.1:8080")]
        base_url: String,
    },
}

type Db = Arc<Mutex<Connection>>;

fn open_db(path: &std::path::Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.execute_batch(include_str!("schema.sql"))?;
    Ok(conn)
}

/// Tokens are 256 bits of randomness, so a plain SHA-256 is enough for storage.
fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random source failed");
    hex::encode(bytes)
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Usernames and mod names: 1-64 chars of [A-Za-z0-9_-].
fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

enum AppError {
    Status(StatusCode, &'static str),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for AppError {
    fn from(e: rusqlite::Error) -> Self {
        AppError::Db(e)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            AppError::Status(code, msg) => (code, format!("{msg}\n")).into_response(),
            AppError::Db(e) => {
                eprintln!("database error: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error\n").into_response()
            }
        }
    }
}

type AppResult<T> = Result<T, AppError>;

fn err<T>(code: StatusCode, msg: &'static str) -> AppResult<T> {
    Err(AppError::Status(code, msg))
}

/// The user identified by the `Authorization: Bearer <token>` header.
struct AuthUser {
    id: i64,
}

impl FromRequestParts<Db> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, db: &Db) -> AppResult<Self> {
        let unauthorized = AppError::Status(StatusCode::UNAUTHORIZED, "missing or invalid token");
        let Some(token) = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return Err(unauthorized);
        };
        let id = db
            .lock()
            .unwrap()
            .query_row(
                "SELECT id FROM users WHERE token_hash = ?1",
                [sha256_hex(token.as_bytes())],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|id| AuthUser { id }).ok_or(unauthorized)
    }
}

// ---- signup ----

fn invite_is_valid(conn: &Connection, invite: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM invites WHERE token_hash = ?1 AND expires_at > unixepoch())",
        [sha256_hex(invite.as_bytes())],
        |r| r.get(0),
    )
}

const INVALID_INVITE: AppError =
    AppError::Status(StatusCode::NOT_FOUND, "invalid or expired invite");

async fn signup_form(State(db): State<Db>, Path(invite): Path<String>) -> AppResult<Html<&'static str>> {
    if !invite_is_valid(&db.lock().unwrap(), &invite)? {
        return Err(INVALID_INVITE);
    }
    Ok(Html(
        r#"<!doctype html>
<meta charset="utf-8">
<title>sts2-modman signup</title>
<h1>sts2-modman signup</h1>
<form method="post">
  <label>Username <input name="username" pattern="[A-Za-z0-9_-]{1,64}" required autofocus></label>
  <button>Create account</button>
</form>
"#,
    ))
}

#[derive(Deserialize)]
struct SignupForm {
    username: String,
}

async fn signup(
    State(db): State<Db>,
    Path(invite): Path<String>,
    headers: HeaderMap,
    Form(form): Form<SignupForm>,
) -> AppResult<Response> {
    if !valid_name(&form.username) {
        return err(StatusCode::BAD_REQUEST, "username must be 1-64 chars of [A-Za-z0-9_-]");
    }
    let token = new_token();

    let mut conn = db.lock().unwrap();
    // Consume the invite and create the user atomically; if the username is
    // taken the transaction rolls back and the invite stays usable.
    let tx = conn.transaction()?;
    let consumed = tx.execute(
        "DELETE FROM invites WHERE token_hash = ?1 AND expires_at > unixepoch()",
        [sha256_hex(invite.as_bytes())],
    )?;
    if consumed == 0 {
        return Err(INVALID_INVITE);
    }
    match tx.execute(
        "INSERT INTO users (username, token_hash) VALUES (?1, ?2)",
        params![form.username, sha256_hex(token.as_bytes())],
    ) {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            return err(StatusCode::CONFLICT, "username already taken");
        }
        Err(e) => return Err(e.into()),
    }
    tx.commit()?;

    // Browsers get a page that stores the token in localStorage for the web UI;
    // everything else (curl) gets plain text. Both values are safe to embed:
    // the username passed `valid_name` and the token is hex.
    let username = form.username;
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    Ok(if wants_html {
        Html(format!(
            r#"<!doctype html>
<meta charset="utf-8">
<title>sts2-modman signup</title>
<h1>Account created: {username}</h1>
<p>Your API token:</p>
<p><code>{token}</code></p>
<p>It has been saved in this browser, and you can view it again from the <a href="/">mod list</a>.
The server only keeps a hash of it, so it cannot be recovered if you lose it.</p>
<script>localStorage.setItem("token", "{token}");</script>
"#
        ))
        .into_response()
    } else {
        format!("Account created: {username}\nAPI token (cannot be recovered, save it now):\n{token}\n")
            .into_response()
    })
}

// ---- mods ----

#[derive(Serialize)]
struct ModInfo {
    user: String,
    name: String,
    version: Option<String>,
    sha256: String,
    size: i64,
    updated_at: i64,
}

async fn list_mods(_: AuthUser, State(db): State<Db>) -> AppResult<Json<Vec<ModInfo>>> {
    let conn = db.lock().unwrap();
    let mut stmt = conn.prepare(
        "SELECT u.username, m.name, m.version, m.sha256, length(m.data), m.updated_at
         FROM mods m JOIN users u ON u.id = m.user_id
         ORDER BY u.username, m.name",
    )?;
    let mods = stmt
        .query_map([], |r| {
            Ok(ModInfo {
                user: r.get(0)?,
                name: r.get(1)?,
                version: r.get(2)?,
                sha256: r.get(3)?,
                size: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Json(mods))
}

async fn download_mod(
    _: AuthUser,
    State(db): State<Db>,
    Path((user, name)): Path<(String, String)>,
) -> AppResult<Response> {
    let row: Option<(String, Vec<u8>)> = db
        .lock()
        .unwrap()
        .query_row(
            "SELECT m.sha256, m.data FROM mods m JOIN users u ON u.id = m.user_id
             WHERE u.username = ?1 AND m.name = ?2",
            [&user, &name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((sha256, data)) = row else {
        return err(StatusCode::NOT_FOUND, "no such mod");
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::ETAG, format!("\"{sha256}\"")),
        ],
        data,
    )
        .into_response())
}

#[derive(Deserialize)]
struct UploadParams {
    version: Option<String>,
}

/// Upload (or replace) one of the caller's own mods. The body is the raw mod file.
async fn upload_mod(
    user: AuthUser,
    State(db): State<Db>,
    Path(name): Path<String>,
    Query(q): Query<UploadParams>,
    body: Bytes,
) -> AppResult<Json<serde_json::Value>> {
    if !valid_name(&name) {
        return err(StatusCode::BAD_REQUEST, "mod name must be 1-64 chars of [A-Za-z0-9_-]");
    }
    if q.version.as_ref().is_some_and(|v| v.len() > 64) {
        return err(StatusCode::BAD_REQUEST, "version too long");
    }
    if body.is_empty() {
        return err(StatusCode::BAD_REQUEST, "empty body");
    }
    let sha256 = sha256_hex(&body);
    db.lock().unwrap().execute(
        "INSERT INTO mods (user_id, name, version, sha256, data) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (user_id, name) DO UPDATE SET
             version = excluded.version, sha256 = excluded.sha256,
             data = excluded.data, updated_at = unixepoch()",
        params![user.id, name, q.version, sha256, &body[..]],
    )?;
    Ok(Json(serde_json::json!({
        "name": name, "version": q.version, "sha256": sha256, "size": body.len(),
    })))
}

async fn delete_mod(
    user: AuthUser,
    State(db): State<Db>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    let deleted = db.lock().unwrap().execute(
        "DELETE FROM mods WHERE user_id = ?1 AND name = ?2",
        params![user.id, name],
    )?;
    if deleted == 0 {
        return err(StatusCode::NOT_FOUND, "no such mod");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let conn = open_db(&cli.db)?;

    match cli.cmd {
        Cmd::Invite { base_url } => {
            let token = new_token();
            conn.execute(
                "INSERT INTO invites (token_hash, expires_at) VALUES (?1, unixepoch() + ?2)",
                params![sha256_hex(token.as_bytes()), INVITE_TTL_SECS],
            )?;
            println!("{}/signup/{token}", base_url.trim_end_matches('/'));
        }
        Cmd::Serve { listen } => {
            let app = Router::new()
                .route("/", get(async || Html(include_str!("index.html"))))
                .route("/signup/{invite}", get(signup_form).post(signup))
                .route("/api/mods", get(list_mods))
                .route("/api/mods/{name}", axum::routing::put(upload_mod).delete(delete_mod))
                .route("/api/mods/{user}/{name}", get(download_mod))
                .layer(DefaultBodyLimit::max(MAX_MOD_SIZE))
                .with_state(Arc::new(Mutex::new(conn)));
            let listener = tokio::net::TcpListener::bind(listen).await?;
            eprintln!("listening on http://{listen}");
            axum::serve(listener, app).await?;
        }
    }
    Ok(())
}
