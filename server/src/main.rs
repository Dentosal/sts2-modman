use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{FromRef, FromRequestParts, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, put},
};
use clap::{Parser, Subcommand};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, sync::broadcast};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};
use tokio_util::io::ReaderStream;

const INVITE_TTL_SECS: i64 = 7 * 24 * 3600;
/// Largest zip accepted for a mod. The client has the same limit.
const MAX_MOD_SIZE: u64 = 256 * 1024 * 1024;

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
        /// Directory the mods' zip files are kept in; created if missing
        #[arg(long, env = "MODMAN_MODS", default_value = "mods")]
        mods: PathBuf,
        /// Directory of client builds to offer for download and self-update,
        /// one file per platform, named modman-client-<os>-<arch>[.exe], e.g.
        /// modman-client-macos-aarch64 or modman-client-windows-x86_64.exe.
        /// A file of the same name with .app.zip added is offered for
        /// download in its place
        #[arg(long, env = "MODMAN_CLIENT_BUILDS", default_value = "builds")]
        client_builds: PathBuf,
    },
    /// Create a single-use signup link for a new user and print it
    Invite {
        /// Name of the account the link creates: 1-64 chars of [A-Za-z0-9_-]
        username: String,
        /// Public URL of the server, used to build the link
        #[arg(long, env = "MODMAN_BASE_URL", default_value = "http://127.0.0.1:8080")]
        base_url: String,
    },
    /// Make a user an admin, who can view everyone's clients on the web page
    Admin { username: String },
    /// Take a user's admin rights away
    Unadmin { username: String },
}

type Db = Arc<Mutex<Connection>>;

#[derive(Clone)]
struct AppState {
    db: Db,
    /// Where the current zip of each published mod is kept, as `<name>.zip`.
    mods_dir: Arc<PathBuf>,
    /// Signals open web pages that what they show is out of date.
    changes: broadcast::Sender<()>,
    /// What the web UI displayed as of the last signal; see [`visible_state`].
    shown: Arc<Mutex<String>>,
    /// Number of open presence connections per client id. A client is online
    /// exactly while it holds at least one.
    online: Arc<Mutex<HashMap<i64, usize>>>,
    client_builds: Arc<ClientBuilds>,
}

impl AppState {
    /// Ids of online clients as a JSON array, for use with SQLite's `json_each`.
    fn online_ids(&self) -> String {
        let ids: Vec<i64> = self.online.lock().unwrap().keys().copied().collect();
        serde_json::to_string(&ids).unwrap_or_default()
    }

    /// Signal open web pages if anything they display has changed. Comparing
    /// snapshots, rather than signalling from each handler, stays quiet for
    /// requests that change nothing visible, like a repeated announcement.
    fn notify_if_changed(&self) {
        let online = self.online_ids();
        let Ok(now) = visible_state(&self.db.lock().unwrap(), &online) else { return };
        let mut shown = self.shown.lock().unwrap();
        if *shown != now {
            *shown = now;
            let _ = self.changes.send(());
        }
    }
}

/// Everything the web UI displays, as one comparable string.
fn visible_state(conn: &Connection, online: &str) -> rusqlite::Result<String> {
    let mods = query_mods(conn)?;
    let mut clients = query_clients(conn, online)?;
    for client in clients.iter_mut().filter(|c| c.online) {
        // Shown only for offline clients, and it moves on every announcement.
        client.last_seen = 0;
    }
    Ok(serde_json::to_string(&(mods, clients)).unwrap_or_default())
}

async fn notify_after_writes(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let is_write = request.method() != Method::GET;
    let response = next.run(request).await;
    if is_write {
        state.notify_if_changed();
    }
    response
}

// ---- client builds ----

const BUILD_PREFIX: &str = "modman-client-";
/// Added to a build's file name, this names its package: the form to hand to
/// someone installing by hand, where that is not the bare executable. For
/// macOS it is the zipped application.
const PACKAGE_SUFFIX: &str = ".app.zip";

#[derive(Serialize, Clone)]
struct BuildInfo {
    /// `<os>-<arch>`, as the client reports its own platform.
    platform: String,
    /// File name to save a download as.
    file: String,
    sha256: String,
    size: u64,
    /// File name of the build's package, if there is one in the directory.
    package: Option<String>,
}

/// Client executables the admin has placed in a directory on the server.
struct ClientBuilds {
    dir: PathBuf,
    /// Hashes by path, valid while the file's size and modification time stay
    /// the same, so a build is hashed once and not on every request.
    hashes: Mutex<HashMap<PathBuf, (u64, std::time::SystemTime, String)>>,
}

impl ClientBuilds {
    /// The builds currently in the directory. A missing directory means none.
    fn list(&self) -> Vec<BuildInfo> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut builds: Vec<BuildInfo> = entries.flatten().filter_map(|e| self.describe(&e.path())).collect();
        builds.sort_by(|a, b| a.platform.cmp(&b.platform));
        builds
    }

    fn describe(&self, path: &std::path::Path) -> Option<BuildInfo> {
        let file = path.file_name()?.to_str()?;
        let platform = file.strip_prefix(BUILD_PREFIX)?;
        let platform = platform.strip_suffix(".exe").unwrap_or(platform);
        if !valid_name(platform) {
            return None;
        }
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        let (size, modified) = (meta.len(), meta.modified().ok()?);
        let mut hashes = self.hashes.lock().unwrap();
        let sha256 = match hashes.get(path) {
            Some((s, m, sha256)) if (*s, *m) == (size, modified) => sha256.clone(),
            _ => {
                let sha256 = sha256_hex(&std::fs::read(path).ok()?);
                hashes.insert(path.to_path_buf(), (size, modified, sha256.clone()));
                sha256
            }
        };
        let package = Some(format!("{file}{PACKAGE_SUFFIX}")).filter(|p| path.with_file_name(p).is_file());
        Some(BuildInfo { platform: platform.to_string(), file: file.to_string(), sha256, size, package })
    }
}

async fn list_client_builds(_: AuthUser, State(state): State<AppState>) -> Json<Vec<BuildInfo>> {
    Json(state.client_builds.list())
}

/// The executable itself, which is what a client updates to.
async fn download_client_build(
    _: AuthUser,
    State(state): State<AppState>,
    Path(platform): Path<String>,
) -> AppResult<Response> {
    send_client_build(&state, &platform, |build| Some(build.file))
}

async fn download_client_package(
    _: AuthUser,
    State(state): State<AppState>,
    Path(platform): Path<String>,
) -> AppResult<Response> {
    send_client_build(&state, &platform, |build| build.package)
}

/// Send the file that `pick` names from the platform's build.
fn send_client_build(
    state: &AppState,
    platform: &str,
    pick: impl Fn(BuildInfo) -> Option<String>,
) -> AppResult<Response> {
    const MISSING: &str = "no client build for that platform";
    let build = state.client_builds.list().into_iter().find(|b| b.platform == platform);
    let Some(file) = build.and_then(pick) else {
        return err(StatusCode::NOT_FOUND, MISSING);
    };
    // The name came from a directory listing, so it cannot point elsewhere.
    let Ok(data) = std::fs::read(state.client_builds.dir.join(&file)) else {
        return err(StatusCode::NOT_FOUND, MISSING);
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file}\"")),
        ],
        data,
    )
        .into_response())
}

/// Marks a client online for as long as it is alive.
struct OnlineGuard {
    state: AppState,
    client_id: i64,
}

impl OnlineGuard {
    fn new(state: AppState, client_id: i64) -> Self {
        *state.online.lock().unwrap().entry(client_id).or_default() += 1;
        state.notify_if_changed();
        OnlineGuard { state, client_id }
    }
}

impl Drop for OnlineGuard {
    fn drop(&mut self) {
        {
            let mut online = self.state.online.lock().unwrap();
            if let Some(count) = online.get_mut(&self.client_id) {
                *count -= 1;
                if *count == 0 {
                    online.remove(&self.client_id);
                }
            }
        }
        let _ = self.state.db.lock().unwrap().execute(
            "UPDATE clients SET last_seen = unixepoch() WHERE id = ?1",
            [self.client_id],
        );
        self.state.notify_if_changed();
    }
}

/// An event stream that never yields; it exists to be held open. Dropping it,
/// which happens when the connection closes, takes the client offline.
struct PresenceStream(#[allow(dead_code)] OnlineGuard);

impl tokio_stream::Stream for PresenceStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Pending
    }
}

/// A running client keeps this request open to show as online. Only
/// keep-alive comments are sent, which also let both ends notice a dead link.
async fn presence(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<impl IntoResponse> {
    let owned: bool = state.db.lock().unwrap().query_row(
        "SELECT EXISTS (SELECT 1 FROM clients WHERE id = ?1 AND user_id = ?2)",
        params![id, user.id],
        |r| r.get(0),
    )?;
    if !owned {
        return err(StatusCode::NOT_FOUND, "no such client of yours");
    }
    let stream = PresenceStream(OnlineGuard::new(state, id));
    Ok(([("x-accel-buffering", "no")], Sse::new(stream).keep_alive(KeepAlive::default())))
}

/// Server-sent events: one `change` event whenever the page should reload its data.
async fn events(_: AuthUser, State(state): State<AppState>) -> impl IntoResponse {
    // A subscriber that fell behind gets an error item; that too means "reload".
    let changes = BroadcastStream::new(state.changes.subscribe())
        .map(|_| Ok::<_, Infallible>(Event::default().event("change").data("")));
    // Something to send at once: without it the response, headers included,
    // is held back until the first change or keep-alive.
    let stream = tokio_stream::once(Ok(Event::default().comment("connected"))).chain(changes);
    // The header stops nginx from buffering the stream.
    ([("x-accel-buffering", "no")], Sse::new(stream).keep_alive(KeepAlive::default()))
}

impl FromRef<AppState> for Db {
    fn from_ref(state: &AppState) -> Db {
        state.db.clone()
    }
}

/// Applied in order; `PRAGMA user_version` records how many have run.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/1_init.sql"),
    include_str!("migrations/2_p2p.sql"),
    include_str!("migrations/3_copies.sql"),
    include_str!("migrations/4_named_invites.sql"),
    include_str!("migrations/5_admin.sql"),
    include_str!("migrations/6_hosted.sql"),
];

fn open_db(path: &std::path::Path) -> rusqlite::Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let done: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as u32 + 1)?;
        tx.commit()?;
    }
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

/// 32 bytes as lowercase hex: the shape of both SHA-256 hashes and client keys.
fn valid_hex32(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
    Io(std::io::Error),
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::Io(e)
    }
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
            AppError::Io(e) => {
                eprintln!("file error: {e}");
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
    username: String,
    admin: bool,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        let unauthorized = AppError::Status(StatusCode::UNAUTHORIZED, "missing or invalid token");
        let Some(token) = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return Err(unauthorized);
        };
        let user = state
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT id, username, admin FROM users WHERE token_hash = ?1",
                [sha256_hex(token.as_bytes())],
                |r| Ok(AuthUser { id: r.get(0)?, username: r.get(1)?, admin: r.get(2)? }),
            )
            .optional()?;
        user.ok_or(unauthorized)
    }
}

// ---- signup ----

/// The username a signup link is for, if the link is valid.
fn invited_username(conn: &Connection, invite: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT username FROM invites WHERE token_hash = ?1 AND expires_at > unixepoch()",
        [sha256_hex(invite.as_bytes())],
        |r| r.get(0),
    )
    .optional()
}

const INVALID_INVITE: AppError =
    AppError::Status(StatusCode::NOT_FOUND, "invalid or expired invite");

/// A confirmation page rather than creating the account outright, because
/// chat apps fetch links to preview them, which would use the invite up.
async fn signup_form(State(db): State<Db>, Path(invite): Path<String>) -> AppResult<Html<String>> {
    let Some(username) = invited_username(&db.lock().unwrap(), &invite)? else {
        return Err(INVALID_INVITE);
    };
    // The username passed `valid_name` when the invite was made, so it is safe to embed.
    Ok(Html(format!(
        r#"<!doctype html>
<meta charset="utf-8">
<title>sts2-modman signup</title>
<h1>sts2-modman signup</h1>
<p>You have been invited as <b>{username}</b>.</p>
<form method="post">
  <button autofocus>Create account</button>
</form>
"#
    )))
}

async fn signup(
    State(db): State<Db>,
    Path(invite): Path<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let token = new_token();

    let mut conn = db.lock().unwrap();
    // Consume the invite and create the user atomically.
    let tx = conn.transaction()?;
    let username: Option<String> = tx
        .query_row(
            "DELETE FROM invites WHERE token_hash = ?1 AND expires_at > unixepoch() RETURNING username",
            [sha256_hex(invite.as_bytes())],
            |r| r.get(0),
        )
        .optional()?;
    let Some(username) = username else {
        return Err(INVALID_INVITE);
    };
    // Cannot clash: invites are only issued for free names, one per name.
    tx.execute(
        "INSERT INTO users (username, token_hash) VALUES (?1, ?2)",
        params![username, sha256_hex(token.as_bytes())],
    )?;
    tx.commit()?;

    // Browsers are sent on to the main page, already signed in: the token
    // rides in the URL fragment, which the page stores and which never reaches
    // a server or its logs. Everything else (curl) gets plain text.
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    Ok(if wants_html {
        Redirect::to(&format!("/#token={token}")).into_response()
    } else {
        format!("Account created: {username}\nAPI token (cannot be recovered, save it now):\n{token}\n")
            .into_response()
    })
}

// ---- clients ----

#[derive(Deserialize)]
struct Announce {
    /// Random, made up by the client, and how it is recognised from then on.
    key: String,
    name: String,
    /// Mods this client holds right now: name -> sha256 of its copy.
    #[serde(default)]
    have: HashMap<String, String>,
}

/// Called by a client when it starts and whenever its details change:
/// registers it on first contact and records which mods it holds. Being
/// online is separate; see [`presence`].
async fn announce(
    user: AuthUser,
    State(db): State<Db>,
    Json(hb): Json<Announce>,
) -> AppResult<Json<serde_json::Value>> {
    if !valid_hex32(&hb.key) {
        return err(StatusCode::BAD_REQUEST, "key must be 64 lowercase hex chars");
    }
    if hb.name.is_empty() || hb.name.len() > 64 || hb.name.chars().any(char::is_control) {
        return err(StatusCode::BAD_REQUEST, "name must be 1-64 printable chars");
    }

    let mut conn = db.lock().unwrap();
    let tx = conn.transaction()?;
    // The WHERE clause makes this a no-op if the key belongs to another user.
    let id: Option<i64> = tx
        .query_row(
            "INSERT INTO clients (user_id, key, name, last_seen) VALUES (?1, ?2, ?3, unixepoch())
             ON CONFLICT (key) DO UPDATE SET name = excluded.name, last_seen = unixepoch()
             WHERE clients.user_id = excluded.user_id
             RETURNING id",
            params![user.id, hb.key, hb.name],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        return err(StatusCode::CONFLICT, "client key is registered to another user");
    };
    tx.execute("DELETE FROM copies WHERE client_id = ?1", [id])?;
    for (name, sha256) in hb.have.iter().filter(|(_, sha256)| valid_hex32(sha256)) {
        // Selects nothing, and so inserts nothing, for names that are not registered.
        tx.execute(
            "INSERT INTO copies (client_id, mod_id, sha256) SELECT ?1, id, ?3 FROM mods WHERE name = ?2",
            params![id, name, sha256],
        )?;
    }
    tx.commit()?;
    Ok(Json(serde_json::json!({ "id": id, "username": user.username })))
}

#[derive(Serialize)]
struct ClientInfo {
    id: i64,
    user: String,
    name: String,
    last_seen: i64,
    online: bool,
}

/// The caller's own clients; everyone's for an admin.
async fn list_clients(user: AuthUser, State(state): State<AppState>) -> AppResult<Json<Vec<ClientInfo>>> {
    let online = state.online_ids();
    let mut clients = query_clients(&state.db.lock().unwrap(), &online)?;
    clients.retain(|c| user.admin || c.user == user.username);
    Ok(Json(clients))
}

/// `online` is a JSON array of client ids.
fn query_clients(conn: &Connection, online: &str) -> rusqlite::Result<Vec<ClientInfo>> {
    let mut stmt = conn.prepare(
        "SELECT c.id, u.username, c.name, c.last_seen, c.id IN (SELECT value FROM json_each(?1))
         FROM clients c JOIN users u ON u.id = c.user_id
         ORDER BY u.username, c.name, c.id",
    )?;
    stmt.query_map([online], |r| {
            Ok(ClientInfo {
                id: r.get(0)?,
                user: r.get(1)?,
                name: r.get(2)?,
                last_seen: r.get(3)?,
                online: r.get(4)?,
            })
        })?
        .collect()
}

/// Forget one of the caller's own clients. Mods it hosted are left without a host.
async fn delete_client(
    user: AuthUser,
    State(db): State<Db>,
    Path(id): Path<i64>,
) -> AppResult<StatusCode> {
    let deleted = db.lock().unwrap().execute(
        "DELETE FROM clients WHERE id = ?1 AND user_id = ?2",
        params![id, user.id],
    )?;
    if deleted == 0 {
        return err(StatusCode::NOT_FOUND, "no such client");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---- mods ----

#[derive(Serialize)]
struct ModInfo {
    name: String,
    user: String,
    /// Client id of the computer that publishes the mod, if one is designated.
    host: Option<i64>,
    /// Ids of the clients that hold the current version.
    holders: Vec<i64>,
    version: Option<String>,
    /// Hash of the zip the server holds; null until first published.
    sha256: Option<String>,
    size: Option<i64>,
    updated_at: i64,
}

async fn list_mods(_: AuthUser, State(db): State<Db>) -> AppResult<Json<Vec<ModInfo>>> {
    Ok(Json(query_mods(&db.lock().unwrap())?))
}

fn query_mods(conn: &Connection) -> rusqlite::Result<Vec<ModInfo>> {
    let mut stmt = conn.prepare(
        "SELECT m.name, u.username, m.host_client_id, m.version, m.sha256, m.size, m.updated_at,
                (SELECT json_group_array(cp.client_id)
                 FROM copies cp
                 WHERE cp.mod_id = m.id AND cp.sha256 = m.sha256)
         FROM mods m JOIN users u ON u.id = m.user_id
         ORDER BY m.name",
    )?;
    stmt.query_map([], |r| {
            let holders: String = r.get(7)?;
            Ok(ModInfo {
                name: r.get(0)?,
                user: r.get(1)?,
                host: r.get(2)?,
                holders: serde_json::from_str(&holders).unwrap_or_default(),
                version: r.get(3)?,
                sha256: r.get(4)?,
                size: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?
        .collect()
}

/// Register a mod name for the caller. Idempotent for the owner.
async fn register_mod(
    user: AuthUser,
    State(db): State<Db>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    if !valid_name(&name) {
        return err(StatusCode::BAD_REQUEST, "mod name must be 1-64 chars of [A-Za-z0-9_-]");
    }
    let conn = db.lock().unwrap();
    let created = conn.execute(
        "INSERT INTO mods (user_id, name) VALUES (?1, ?2) ON CONFLICT (name) DO NOTHING",
        params![user.id, name],
    )?;
    if created == 1 {
        return Ok(StatusCode::CREATED);
    }
    let owner: i64 = conn.query_row("SELECT user_id FROM mods WHERE name = ?1", [&name], |r| r.get(0))?;
    if owner != user.id {
        return err(StatusCode::CONFLICT, "mod name is taken by another user");
    }
    Ok(StatusCode::OK)
}

async fn delete_mod(
    user: AuthUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<StatusCode> {
    // Held until the file is gone too, so an upload cannot slip in between.
    let conn = state.db.lock().unwrap();
    let deleted = conn.execute("DELETE FROM mods WHERE user_id = ?1 AND name = ?2", params![user.id, name])?;
    if deleted == 0 {
        return err(StatusCode::NOT_FOUND, "no such mod of yours");
    }
    // A name in the database passed `valid_name`, so it is safe in a path.
    let _ = std::fs::remove_file(zip_path(&state.mods_dir, &name));
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SetHost {
    /// One of the caller's clients, or null to leave the mod without a host.
    /// What is published stays available either way.
    client_id: Option<i64>,
}

/// Designate which of the owner's clients publishes a mod.
async fn set_host(
    user: AuthUser,
    State(db): State<Db>,
    Path(name): Path<String>,
    Json(body): Json<SetHost>,
) -> AppResult<StatusCode> {
    let updated = db.lock().unwrap().execute(
        "UPDATE mods SET host_client_id = ?1
         WHERE name = ?2 AND user_id = ?3
           AND (?1 IS NULL OR EXISTS (SELECT 1 FROM clients WHERE id = ?1 AND user_id = ?3))",
        params![body.client_id, name, user.id],
    )?;
    if updated == 0 {
        return err(StatusCode::NOT_FOUND, "no such mod or client of yours");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Where the current zip of the mod called `name` is kept. Only for names
/// that passed [`valid_name`], which cannot lead out of the directory.
fn zip_path(mods_dir: &std::path::Path, name: &str) -> PathBuf {
    mods_dir.join(format!("{name}.zip"))
}

/// Uploads in progress are written under this prefix, which no mod's file has.
const UPLOAD_PREFIX: &str = ".upload-";

#[derive(Deserialize)]
struct Upload {
    /// The uploading client, which must be the mod's host.
    client_id: i64,
    /// What the body should hash to.
    sha256: String,
    version: Option<String>,
}

/// Write `body` to `path`, returning its SHA-256 and size. It goes to disk
/// piece by piece: a mod can be larger than the memory this server may use.
async fn receive(body: Body, path: &std::path::Path) -> AppResult<(String, u64)> {
    let mut file = tokio::fs::File::create(path).await?;
    let mut chunks = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = chunks.next().await {
        let Ok(chunk) = chunk else {
            return err(StatusCode::BAD_REQUEST, "the upload was cut short");
        };
        size += chunk.len() as u64;
        if size > MAX_MOD_SIZE {
            return err(StatusCode::PAYLOAD_TOO_LARGE, "mod is too large");
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok((hex::encode(hasher.finalize()), size))
}

/// The hosting client publishes a new version: the body is the mod's zip,
/// which replaces the one held so far.
async fn upload_mod(
    user: AuthUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(upload): Query<Upload>,
    body: Body,
) -> AppResult<StatusCode> {
    const NOT_HOST: AppError = AppError::Status(StatusCode::CONFLICT, "that client is not the host of this mod");
    if !valid_name(&name) {
        return err(StatusCode::NOT_FOUND, "no such mod");
    }
    if !valid_hex32(&upload.sha256) {
        return err(StatusCode::BAD_REQUEST, "sha256 must be 64 lowercase hex chars");
    }
    if upload.version.as_ref().is_some_and(|v| v.len() > 64) {
        return err(StatusCode::BAD_REQUEST, "version too long");
    }
    // Turn away what cannot be accepted before receiving all of it.
    let is_host: bool = state.db.lock().unwrap().query_row(
        "SELECT EXISTS (SELECT 1 FROM mods WHERE name = ?1 AND user_id = ?2 AND host_client_id = ?3)",
        params![name, user.id, upload.client_id],
        |r| r.get(0),
    )?;
    if !is_host {
        return Err(NOT_HOST);
    }

    let incoming = state.mods_dir.join(format!("{UPLOAD_PREFIX}{}", new_token()));
    let stored = match receive(body, &incoming).await {
        Ok((sha256, size)) => (|| {
            if sha256 != upload.sha256 {
                return err(StatusCode::BAD_REQUEST, "the upload does not match its sha256");
            }
            if size == 0 {
                return err(StatusCode::BAD_REQUEST, "the upload is empty");
            }
            let mut conn = state.db.lock().unwrap();
            let tx = conn.transaction()?;
            // Checked again: the mod may have changed hands during the upload.
            let updated = tx.execute(
                "UPDATE mods SET version = ?1, sha256 = ?2, size = ?3, updated_at = unixepoch()
                 WHERE name = ?4 AND user_id = ?5 AND host_client_id = ?6",
                params![upload.version, sha256, size as i64, name, user.id, upload.client_id],
            )?;
            if updated == 0 {
                return Err(NOT_HOST);
            }
            // The host holds what it just published; don't wait for its next announcement.
            tx.execute(
                "INSERT OR REPLACE INTO copies (client_id, mod_id, sha256)
                 SELECT ?1, id, ?2 FROM mods WHERE name = ?3",
                params![upload.client_id, sha256, name],
            )?;
            // The file and the row change together, under the database lock,
            // which downloads take too: they never see one without the other.
            std::fs::rename(&incoming, zip_path(&state.mods_dir, &name))?;
            tx.commit()?;
            Ok(StatusCode::NO_CONTENT)
        })(),
        Err(e) => Err(e),
    };
    if stored.is_err() {
        let _ = std::fs::remove_file(&incoming);
    }
    stored
}

#[derive(Deserialize)]
struct Wanted {
    /// The version the caller expects, so that it is told if there is a newer
    /// one, rather than receiving something else than it asked for.
    sha256: Option<String>,
}

/// The mod's current zip.
async fn download_mod(
    _: AuthUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(wanted): Query<Wanted>,
) -> AppResult<Response> {
    let (file, size) = {
        let conn = state.db.lock().unwrap();
        let published: Option<(Option<String>, Option<i64>)> = conn
            .query_row("SELECT sha256, size FROM mods WHERE name = ?1", [&name], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((Some(sha256), Some(size))) = published else {
            return err(StatusCode::NOT_FOUND, "no such mod, or it is not published yet");
        };
        if wanted.sha256.is_some_and(|wanted| wanted != sha256) {
            return err(StatusCode::CONFLICT, "that is no longer the current version");
        }
        // Opened under the lock: this stays the version just looked up even
        // if an upload replaces the file a moment later.
        (std::fs::File::open(zip_path(&state.mods_dir, &name))?, size)
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.zip\"")),
        ],
        Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file))),
    )
        .into_response())
}

async fn me(user: AuthUser) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "username": user.username, "admin": user.admin }))
}

/// Grant or revoke `username`'s admin rights, or say why not.
fn set_admin(conn: &Connection, username: &str, admin: bool) -> Result<(), String> {
    match conn.execute("UPDATE users SET admin = ?1 WHERE username = ?2", params![admin, username]) {
        Ok(0) => Err(format!("there is no user named {username}")),
        Ok(_) => Ok(()),
        Err(e) => Err(format!("database error: {e}")),
    }
}

/// Issue a signup link token for `username`, or say why not.
fn create_invite(mut conn: Connection, username: &str) -> Result<String, String> {
    if !valid_name(username) {
        return Err("username must be 1-64 chars of [A-Za-z0-9_-]".into());
    }
    let token = new_token();
    let attempt = (|| -> rusqlite::Result<Result<bool, String>> {
        let tx = conn.transaction()?;
        let taken: bool =
            tx.query_row("SELECT EXISTS (SELECT 1 FROM users WHERE username = ?1)", [username], |r| r.get(0))?;
        if taken {
            return Ok(Err(format!("there is already a user named {username}")));
        }
        // A name can have one pending invite. Issuing another, say because the
        // link was lost, replaces it; an expired one just goes.
        let replaced = tx.execute(
            "DELETE FROM invites WHERE username = ?1 AND expires_at > unixepoch()",
            [username],
        )? > 0;
        tx.execute("DELETE FROM invites WHERE expires_at <= unixepoch()", [])?;
        tx.execute(
            "INSERT INTO invites (token_hash, username, expires_at) VALUES (?1, ?2, unixepoch() + ?3)",
            params![sha256_hex(token.as_bytes()), username, INVITE_TTL_SECS],
        )?;
        tx.commit()?;
        Ok(Ok(replaced))
    })();
    match attempt {
        Ok(Ok(replaced)) => {
            if replaced {
                eprintln!("note: this replaces the earlier invite for {username}, whose link no longer works");
            }
            Ok(token)
        }
        Ok(Err(message)) => Err(message),
        Err(e) => Err(format!("database error: {e}")),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let conn = open_db(&cli.db)?;

    match cli.cmd {
        Cmd::Invite { username, base_url } => match create_invite(conn, &username) {
            Ok(token) => println!("{}/signup/{token}", base_url.trim_end_matches('/')),
            Err(message) => {
                eprintln!("error: {message}");
                std::process::exit(1);
            }
        },
        cmd @ (Cmd::Admin { .. } | Cmd::Unadmin { .. }) => {
            let admin = matches!(cmd, Cmd::Admin { .. });
            let (Cmd::Admin { username } | Cmd::Unadmin { username }) = cmd else { unreachable!() };
            if let Err(message) = set_admin(&conn, &username, admin) {
                eprintln!("error: {message}");
                std::process::exit(1);
            }
            println!("{username} is {} an admin", if admin { "now" } else { "no longer" });
        }
        Cmd::Serve { listen, mods, client_builds } => {
            std::fs::create_dir_all(&mods)?;
            // Left behind if the server stopped in the middle of an upload.
            for entry in std::fs::read_dir(&mods)?.flatten() {
                if entry.file_name().to_string_lossy().starts_with(UPLOAD_PREFIX) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            let state = AppState {
                shown: Arc::new(Mutex::new(visible_state(&conn, "[]")?)),
                db: Arc::new(Mutex::new(conn)),
                mods_dir: Arc::new(mods),
                changes: broadcast::channel(16).0,
                online: Arc::default(),
                client_builds: Arc::new(ClientBuilds { dir: client_builds, hashes: Mutex::default() }),
            };
            let app = Router::new()
                .route("/", get(async || Html(include_str!("index.html"))))
                .route("/signup/{invite}", get(signup_form).post(signup))
                .route("/api/me", get(me))
                .route("/api/events", get(events))
                .route("/api/clients", get(list_clients).put(announce))
                .route("/api/clients/{id}", delete(delete_client))
                .route("/api/clients/{id}/presence", get(presence))
                .route("/api/client-builds", get(list_client_builds))
                .route("/api/client-builds/{platform}", get(download_client_build))
                .route("/api/client-builds/{platform}/package", get(download_client_package))
                .route("/api/mods", get(list_mods))
                .route("/api/mods/{name}", put(register_mod).delete(delete_mod))
                .route("/api/mods/{name}/host", put(set_host))
                .route("/api/mods/{name}/zip", get(download_mod).put(upload_mod))
                .layer(middleware::from_fn_with_state(state.clone(), notify_after_writes))
                .with_state(state);
            let listener = tokio::net::TcpListener::bind(listen).await?;
            eprintln!("listening on http://{listen}");
            axum::serve(listener, app).await?;
        }
    }
    Ok(())
}
