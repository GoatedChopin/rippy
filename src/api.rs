//! A small HTTP API so other apps can link to Rippy, search, and download.
//!
//! Every request needs `Authorization: Bearer <key>`. The key and address are in Settings.
//!
//! GET  /api/status                  name, version, and the installed yt-dlp, deno and ffmpeg
//! GET  /api/search?q=…              search results
//! POST /api/downloads               {"url": "…", "media": "audio" | "video"} starts a download
//! GET  /api/downloads/{id}          {"status": "downloading" | "done" | "failed", …}
//! GET  /api/downloads/{id}/file     the downloaded file
//! GET  /api/audio/search?q=…        search results as {"results": [{id, title, artist, duration, artwork}]}
//! GET  /api/audio/download?id=…     a result's audio: 202 with Retry-After until it's ready, then the file
//! GET  /api/tabs/song?url=…         a Songsterr song's tracks and synced YouTube videos
//! POST /api/tabs                    {"url": "<Songsterr link>"} makes a Guitar Pro file of it
//! GET  /api/tabs/{id}               {"status": "converting" | "done" | "failed", …}
//! GET  /api/tabs/{id}/file          the .gp
//! GET  /api/tabs/search?q=…         Songsterr songs as {"results": [{id, title, artist, part, format}]}
//! GET  /api/tabs/download?id=…      a result's .gp: 202 with Retry-After until it's ready, then the file
//!
//! The /api/audio routes and the /api/tabs search and download follow the connector contract that
//! other apps' custom services speak: a search, a download that answers 202 until the file is
//! ready, the same key, and errors as {"error": "…"}. The other tabs routes take an optional
//! `revision` (a Songsterr revision id) and otherwise use the song's latest.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rustypipe::client::RustyPipe;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::songsterr::{self, Songsterr};
use crate::tools::{self, Tool};
use crate::youtube;
use crate::yourip::{Executor, Folder, Media};

pub const DEFAULT_ADDRESS: &str = "0.0.0.0:7479";

/// What Settings shows so people can link another app.
#[derive(Clone)]
pub struct Connection {
    pub address: Result<String, String>,
    pub key: String,
}

/// Listens on `address`. A copy that Restart launched waits for the old copy to let go of it.
fn bind(address: &str) -> std::io::Result<std::net::TcpListener> {
    let relaunched = std::env::var_os(crate::update::RELAUNCHED).is_some();
    let mut tries = if relaunched { 40 } else { 1 };
    loop {
        match std::net::TcpListener::bind(address) {
            Err(err) if tries > 1 && err.kind() == std::io::ErrorKind::AddrInUse => {
                tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            result => return result,
        }
    }
}

/// Starts the server on the Tokio runtime. A bind failure is reported, not fatal.
pub fn start(tokio: &tokio::runtime::Handle, youtube: RustyPipe, executor: Executor) -> Connection {
    let key = api_key();
    let address = std::env::var("RIPPY_API_ADDR").unwrap_or(DEFAULT_ADDRESS.to_string());
    let state = Arc::new(ApiState {
        key: key.clone(),
        youtube,
        executor,
        downloads: Mutex::new(HashMap::new()),
        audio: Mutex::new(HashMap::new()),
        songsterr: Songsterr::new(),
        tabs: Mutex::new(HashMap::new()),
        tab_songs: Mutex::new(HashMap::new()),
    });

    let listener = match bind(&address) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("API couldn't listen on {address}: {err}");
            return Connection {
                address: Err(format!("Couldn't listen on {address}. Is another Rippy running?")),
                key,
            };
        }
    };
    let local = listener.local_addr().ok();
    let _ = listener.set_nonblocking(true);
    let app = router(state);
    tokio.spawn(async move {
        match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => {
                if let Err(err) = axum::serve(listener, app).await {
                    eprintln!("API stopped: {err}");
                }
            }
            Err(err) => eprintln!("API couldn't start: {err}"),
        }
    });

    Connection {
        address: Ok(local.map(display_address).unwrap_or(address)),
        key,
    }
}

struct ApiState {
    key: String,
    youtube: RustyPipe,
    executor: Executor,
    downloads: Mutex<HashMap<String, Download>>,
    /// Video id → download id, for /api/audio/download.
    audio: Mutex<HashMap<String, String>>,
    songsterr: Songsterr,
    tabs: Mutex<HashMap<String, TabJob>>,
    /// Songsterr song id → tab id, for /api/tabs/download. Lock it before `tabs`.
    tab_songs: Mutex<HashMap<u64, String>>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum TabJob {
    Converting,
    Done {
        file: String,
        #[serde(skip)]
        path: PathBuf,
        /// What made it into the file: notes written and read back, sections, lyrics, tracks.
        report: serde_json::Value,
    },
    Failed {
        error: String,
    },
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Download {
    Downloading,
    Done {
        file: String,
        #[serde(skip)]
        path: PathBuf,
    },
    Failed {
        error: String,
    },
}

fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/search", get(search))
        .route("/api/downloads", post(start_download))
        .route("/api/downloads/{id}", get(download_status))
        .route("/api/downloads/{id}/file", get(download_file))
        .route("/api/audio/search", get(audio_search))
        .route("/api/audio/download", get(audio_download))
        .route("/api/tabs/song", get(tab_song))
        .route("/api/tabs/search", get(tab_search))
        .route("/api/tabs/download", get(tab_download))
        .route("/api/tabs", post(start_tab))
        .route("/api/tabs/{id}", get(tab_status))
        .route("/api/tabs/{id}/file", get(tab_file))
        .layer(middleware::from_fn_with_state(state.clone(), require_key))
        .with_state(state)
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

async fn require_key(State(state): State<Arc<ApiState>>, request: Request, next: Next) -> Response {
    let given = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match given {
        Some(given) if same(given.as_bytes(), state.key.as_bytes()) => next.run(request).await,
        _ => error(StatusCode::UNAUTHORIZED, "Missing or wrong API key"),
    }
}

/// Compares without stopping at the first difference, so timing doesn't reveal the key.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

async fn status() -> Json<serde_json::Value> {
    Json(json!({
        "name": "Rippy",
        "version": env!("CARGO_PKG_VERSION"),
        "tools": Tool::ALL
            .iter()
            .map(|tool| {
                let version = tool.installed_version();
                (tool.name(), version.as_deref().map(tools::display_version).map(String::from))
            })
            .collect::<HashMap<_, _>>(),
    }))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

async fn search(State(state): State<Arc<ApiState>>, Query(query): Query<SearchQuery>) -> Response {
    if query.q.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "Add a search with ?q=");
    }
    match youtube::search(&state.youtube, &query.q).await {
        Ok(hits) => Json(hits).into_response(),
        Err(err) => {
            eprintln!("API search failed: {err}");
            error(StatusCode::BAD_GATEWAY, "Couldn't search YouTube")
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MediaParam {
    Audio,
    Video,
}

#[derive(Deserialize)]
struct DownloadRequest {
    url: String,
    media: MediaParam,
}

async fn start_download(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<DownloadRequest>,
) -> Response {
    if !is_web_link(&request.url) {
        return error(StatusCode::BAD_REQUEST, "url must be an http or https link");
    }
    let media = match request.media {
        MediaParam::Audio => Media::Audio,
        MediaParam::Video => Media::Video,
    };
    let id = spawn_download(&state, media, request.url);
    (
        StatusCode::ACCEPTED,
        Json(json!({ "id": id, "status": "downloading" })),
    )
        .into_response()
}

fn is_web_link(link: &str) -> bool {
    reqwest::Url::parse(link).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// Starts a download in the background and returns its id.
fn spawn_download(state: &Arc<ApiState>, media: Media, url: String) -> String {
    let id = Uuid::new_v4().simple().to_string();
    state
        .downloads
        .lock()
        .unwrap()
        .insert(id.clone(), Download::Downloading);

    let job = state.clone();
    let job_id = id.clone();
    tokio::spawn(async move {
        let executor = job.executor.clone();
        let result = tokio::task::spawn_blocking(move || executor.download(media, url)).await;
        let download = match result {
            Ok(Ok(path)) => Download::Done {
                file: file_name(&path),
                path,
            },
            Ok(Err(err)) => Download::Failed {
                error: err.to_string(),
            },
            Err(err) => Download::Failed {
                error: err.to_string(),
            },
        };
        job.downloads.lock().unwrap().insert(job_id, download);
    });
    id
}

/// Search results in the contract's shape. Live streams, which have no length, can't be
/// downloaded as a song and are left out.
async fn audio_search(State(state): State<Arc<ApiState>>, Query(query): Query<SearchQuery>) -> Response {
    if query.q.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "Add a search with ?q=");
    }
    match youtube::search(&state.youtube, &query.q).await {
        Ok(hits) => {
            let results: Vec<_> = hits
                .into_iter()
                .filter(|hit| hit.duration.is_some())
                .map(|hit| {
                    json!({
                        "id": hit.id,
                        "title": hit.title,
                        "artist": hit.channel,
                        "duration": hit.duration,
                        "artwork": hit.thumbnail,
                    })
                })
                .collect();
            Json(json!({ "results": results })).into_response()
        }
        Err(err) => {
            eprintln!("API search failed: {err}");
            error(StatusCode::BAD_GATEWAY, "Couldn't search YouTube")
        }
    }
}

#[derive(Deserialize)]
struct AudioDownloadQuery {
    id: String,
}

/// A search result's audio: starts the download, or joins the one already running, and answers
/// 202 with Retry-After until it's done, then the file. A failed download answers 502 once; asking
/// again starts over.
async fn audio_download(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<AudioDownloadQuery>,
) -> Response {
    // A video id from /api/audio/search, so the link is one Rippy makes.
    let is_video_id = !query.id.is_empty()
        && query.id.len() <= 64
        && query
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !is_video_id {
        return error(
            StatusCode::BAD_REQUEST,
            "id must be a video id from /api/audio/search",
        );
    }
    let path = {
        let mut audio = state.audio.lock().unwrap();
        let current = audio
            .get(&query.id)
            .and_then(|id| state.downloads.lock().unwrap().get(id).cloned());
        match current {
            Some(Download::Done { path, .. }) if path.exists() => path,
            Some(Download::Downloading) => return not_ready("downloading"),
            Some(Download::Failed { error: message }) => {
                audio.remove(&query.id);
                return error(StatusCode::BAD_GATEWAY, &message);
            }
            // Not asked for yet, or the file was moved since.
            _ => {
                let link = format!("https://www.youtube.com/watch?v={}", query.id);
                let id = spawn_download(&state, Media::Audio, link);
                audio.insert(query.id, id);
                return not_ready("downloading");
            }
        }
    };
    serve_file(&path).await
}

/// 202 with Retry-After, for the contract's downloads that aren't ready yet.
fn not_ready(status: &str) -> Response {
    let mut response = (StatusCode::ACCEPTED, Json(json!({ "status": status }))).into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
    response
}

async fn download_status(State(state): State<Arc<ApiState>>, Path(id): Path<String>) -> Response {
    match state.downloads.lock().unwrap().get(&id) {
        Some(download) => {
            let mut body = serde_json::to_value(download).unwrap_or_default();
            body["id"] = json!(id);
            Json(body).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "No download with that id"),
    }
}

async fn download_file(State(state): State<Arc<ApiState>>, Path(id): Path<String>) -> Response {
    let path = match state.downloads.lock().unwrap().get(&id) {
        Some(Download::Done { path, .. }) => path.clone(),
        Some(_) => return error(StatusCode::CONFLICT, "That download isn't finished"),
        None => return error(StatusCode::NOT_FOUND, "No download with that id"),
    };
    serve_file(&path).await
}

#[derive(Deserialize)]
struct TabQuery {
    url: String,
    revision: Option<u64>,
}

const NOT_A_SONGSTERR_LINK: &str =
    "url must be a Songsterr link, like https://www.songsterr.com/a/wsa/oasis-wonderwall-tab-s2";

/// A song's title, tracks and tunings, and the YouTube videos Songsterr syncs it with, each with
/// the time every bar starts.
async fn tab_song(State(state): State<Arc<ApiState>>, Query(query): Query<TabQuery>) -> Response {
    let Some(song) = songsterr::song_id(&query.url) else {
        return error(StatusCode::BAD_REQUEST, NOT_A_SONGSTERR_LINK);
    };
    match state.songsterr.song(song, query.revision).await {
        Ok(song) => Json(song).into_response(),
        Err(err) => {
            eprintln!("API Songsterr song {song} failed: {err:#}");
            error(StatusCode::BAD_GATEWAY, &format!("{err:#}"))
        }
    }
}

/// Fetches every track of a Songsterr song in the background, writes a Guitar Pro 7 file to the
/// tabs folder (chosen in Settings), and returns the job's id.
async fn start_tab(State(state): State<Arc<ApiState>>, Json(request): Json<TabQuery>) -> Response {
    let Some(song) = songsterr::song_id(&request.url) else {
        return error(StatusCode::BAD_REQUEST, NOT_A_SONGSTERR_LINK);
    };
    let id = spawn_tab(&state, song, request.revision);
    // The latest revision is what /api/tabs/download serves, so it can use this one.
    if request.revision.is_none() {
        state.tab_songs.lock().unwrap().insert(song, id.clone());
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({ "id": id, "status": "converting" })),
    )
        .into_response()
}

/// Converts a Songsterr song in the background, saves it to the tabs folder, and returns the tab's
/// id. Conversions take turns (see `songsterr::convert`).
fn spawn_tab(state: &Arc<ApiState>, song: u64, revision: Option<u64>) -> String {
    let id = Uuid::new_v4().simple().to_string();
    state.tabs.lock().unwrap().insert(id.clone(), TabJob::Converting);

    let job = state.clone();
    let job_id = id.clone();
    tokio::spawn(async move {
        let result = match job.songsterr.tab(song, revision).await {
            Ok(tab) => songsterr::save(&tab, &job.executor.folder(Folder::Tabs))
                .await
                .map(|path| (path, tab)),
            Err(err) => Err(err),
        };
        let done = match result {
            Ok((path, tab)) => TabJob::Done {
                file: tab.file_name,
                path,
                report: tab.report,
            },
            Err(err) => {
                eprintln!("API Songsterr tab {song} failed: {err:#}");
                TabJob::Failed {
                    error: format!("{err:#}"),
                }
            }
        };
        job.tabs.lock().unwrap().insert(job_id, done);
    });
    id
}

#[derive(Deserialize)]
struct TabSearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
}

/// One result of /api/tabs/search, in the contract's shape.
#[derive(Serialize)]
struct TabResult {
    id: String,
    title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    artist: String,
    part: String,
    format: &'static str,
}

/// Songsterr songs for a title and artist. Each result is a whole song with every track, so
/// `part` says which instruments are in it. Songsterr gives no ratings.
async fn tab_search(State(state): State<Arc<ApiState>>, Query(query): Query<TabSearchQuery>) -> Response {
    // `q` is "<title> <artist>"; a client that sends only `title` and `artist` gets the same search.
    let words = match query.q.trim() {
        "" => format!("{} {}", query.title.trim(), query.artist.trim()),
        q => q.to_string(),
    };
    let words = words.trim();
    if words.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Add a search with ?q=");
    }
    match state.songsterr.search(words).await {
        Ok(songs) => {
            let results: Vec<TabResult> = songs
                .into_iter()
                .map(|song| TabResult {
                    id: song.song_id.to_string(),
                    title: song.title,
                    artist: song.artist,
                    part: song.parts,
                    format: "gp",
                })
                .collect();
            Json(json!({ "results": results })).into_response()
        }
        Err(err) => {
            eprintln!("API Songsterr search failed: {err:#}");
            error(StatusCode::BAD_GATEWAY, "Couldn't search Songsterr")
        }
    }
}

#[derive(Deserialize)]
struct TabDownloadQuery {
    id: String,
}

/// A search result's Guitar Pro file: starts converting the song, or joins the conversion already
/// running or done, and answers 202 with Retry-After until it's ready, then the .gp. A failed
/// conversion answers 502 once; asking again starts over.
async fn tab_download(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<TabDownloadQuery>,
) -> Response {
    let Some(song) = songsterr::song_id(&query.id) else {
        return error(
            StatusCode::BAD_REQUEST,
            "id must be a song id from /api/tabs/search",
        );
    };
    let path = {
        let mut songs = state.tab_songs.lock().unwrap();
        let current = songs
            .get(&song)
            .and_then(|id| state.tabs.lock().unwrap().get(id).cloned());
        match current {
            Some(TabJob::Done { path, .. }) if path.exists() => path,
            Some(TabJob::Converting) => return not_ready("converting"),
            Some(TabJob::Failed { error: message }) => {
                songs.remove(&song);
                return error(StatusCode::BAD_GATEWAY, &message);
            }
            // Not asked for yet, or the file was moved since.
            _ => {
                let id = spawn_tab(&state, song, None);
                songs.insert(song, id);
                return not_ready("converting");
            }
        }
    };
    serve_file(&path).await
}

async fn tab_status(State(state): State<Arc<ApiState>>, Path(id): Path<String>) -> Response {
    match state.tabs.lock().unwrap().get(&id) {
        Some(job) => {
            let mut body = serde_json::to_value(job).unwrap_or_default();
            body["id"] = json!(id);
            Json(body).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "No tab with that id"),
    }
}

async fn tab_file(State(state): State<Arc<ApiState>>, Path(id): Path<String>) -> Response {
    let path = match state.tabs.lock().unwrap().get(&id) {
        Some(TabJob::Done { path, .. }) => path.clone(),
        Some(TabJob::Failed { error: message }) => return error(StatusCode::CONFLICT, message),
        Some(TabJob::Converting) => return error(StatusCode::CONFLICT, "That tab isn't finished"),
        None => return error(StatusCode::NOT_FOUND, "No tab with that id"),
    };
    serve_file(&path).await
}

async fn serve_file(path: &std::path::Path) -> Response {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return error(StatusCode::GONE, "The file was moved or deleted"),
    };

    let mut response = Body::from_stream(tokio_util::io::ReaderStream::new(file)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(path)),
    );
    // `filename` for clients that only read plain ASCII names, `filename*` for the real one.
    let name = file_name(path);
    let ascii = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' })
        .collect::<String>();
    if let Ok(disposition) = HeaderValue::from_str(&format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        percent_encode(&name)
    )) {
        headers.insert(header::CONTENT_DISPOSITION, disposition);
    }
    response
}

/// Guitar Pro files say what they are; anything else goes as plain bytes, named by its file name.
fn content_type(path: &std::path::Path) -> &'static str {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("gp" | "gpx" | "gp5" | "gp4" | "gp3") => "application/x-guitar-pro",
        _ => "application/octet-stream",
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The saved key, or a new one on first run. `RIPPY_API_KEY` overrides it.
fn api_key() -> String {
    if let Ok(key) = std::env::var("RIPPY_API_KEY") {
        return key;
    }
    let path = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Rippy")
        .join("api-key");
    if let Ok(key) = std::fs::read_to_string(&path) {
        if !key.trim().is_empty() {
            return key.trim().to_string();
        }
    }
    let key = Uuid::new_v4().simple().to_string();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&path, &key).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    key
}

/// A listener on every interface is shown with this Mac's address on the local network.
fn display_address(local: SocketAddr) -> String {
    let host = if local.ip().is_unspecified() {
        lan_ip().unwrap_or_else(|| "localhost".to_string())
    } else {
        local.ip().to_string()
    };
    format!("http://{host}:{}", local.port())
}

fn lan_ip() -> Option<String> {
    // Connecting a UDP socket sends nothing; it only asks the OS which interface it would use.
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "test-key";

    /// Rippy's API on a free local port, saving into `folder`. Returns its address and state.
    async fn serve(folder: &std::path::Path) -> (String, Arc<ApiState>) {
        let state = Arc::new(ApiState {
            key: KEY.to_string(),
            youtube: RustyPipe::builder().no_storage().no_reporter().build().unwrap(),
            executor: Executor::in_folder(folder),
            downloads: Mutex::new(HashMap::new()),
            audio: Mutex::new(HashMap::new()),
            songsterr: Songsterr::new(),
            tabs: Mutex::new(HashMap::new()),
            tab_songs: Mutex::new(HashMap::new()),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (address, state)
    }

    fn get(url: String) -> reqwest::RequestBuilder {
        reqwest::Client::new().get(url).bearer_auth(KEY)
    }

    async fn error_of(response: reqwest::Response) -> String {
        let body: serde_json::Value = response.json().await.unwrap();
        body["error"].as_str().unwrap_or_default().to_string()
    }

    fn scratch() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("rippy-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[tokio::test]
    async fn tab_routes_need_the_key() {
        let folder = scratch();
        let (address, _) = serve(&folder).await;
        let client = reqwest::Client::new();
        for route in ["/api/tabs/search?q=test", "/api/tabs/download?id=2"] {
            let none = client.get(format!("{address}{route}")).send().await.unwrap();
            assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
            let wrong = client
                .get(format!("{address}{route}"))
                .bearer_auth("wrong")
                .send()
                .await
                .unwrap();
            assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(error_of(wrong).await, "Missing or wrong API key");
        }
        let _ = std::fs::remove_dir_all(folder);
    }

    #[tokio::test]
    async fn tab_routes_check_what_they_are_given() {
        let folder = scratch();
        let (address, _) = serve(&folder).await;
        for query in ["", "?q=%20", "?title=&artist="] {
            let response = get(format!("{address}/api/tabs/search{query}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(error_of(response).await, "Add a search with ?q=");
        }
        for id in ["", "0", "abc", "https://example.com/a/wsa/oasis-wonderwall-tab-s2"] {
            let response = get(format!("{address}/api/tabs/download?id={id}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{id}");
            assert_eq!(error_of(response).await, "id must be a song id from /api/tabs/search");
        }
        let _ = std::fs::remove_dir_all(folder);
    }

    /// While a song converts, the download answers 202; then it's the file; a failure is reported
    /// once and forgotten.
    #[tokio::test]
    async fn tab_download_waits_for_the_file() {
        let folder = scratch();
        let (address, state) = serve(&folder).await;
        let download = || get(format!("{address}/api/tabs/download?id=2")).send();
        state.tab_songs.lock().unwrap().insert(2, "job".to_string());

        state.tabs.lock().unwrap().insert("job".to_string(), TabJob::Converting);
        let waiting = download().await.unwrap();
        assert_eq!(waiting.status(), StatusCode::ACCEPTED);
        assert_eq!(waiting.headers()[header::RETRY_AFTER], "3");
        let body: serde_json::Value = waiting.json().await.unwrap();
        assert_eq!(body["status"], "converting");

        let path = folder.join("Oasis - Wonderwall.gp");
        std::fs::write(&path, b"PK\x03\x04 a Guitar Pro file").unwrap();
        state.tabs.lock().unwrap().insert(
            "job".to_string(),
            TabJob::Done {
                file: "Oasis - Wonderwall.gp".to_string(),
                path,
                report: json!({}),
            },
        );
        let done = download().await.unwrap();
        assert_eq!(done.status(), StatusCode::OK);
        assert_eq!(done.headers()[header::CONTENT_TYPE], "application/x-guitar-pro");
        assert_eq!(
            done.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"Oasis - Wonderwall.gp\"; filename*=UTF-8''Oasis%20-%20Wonderwall.gp"
        );
        assert_eq!(done.bytes().await.unwrap().as_ref(), b"PK\x03\x04 a Guitar Pro file");

        state.tabs.lock().unwrap().insert(
            "job".to_string(),
            TabJob::Failed {
                error: "Songsterr has no tab for this song".to_string(),
            },
        );
        let failed = download().await.unwrap();
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(error_of(failed).await, "Songsterr has no tab for this song");
        assert!(state.tab_songs.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn names_guitar_pro_files() {
        assert_eq!(content_type(std::path::Path::new("a/Song.gp")), "application/x-guitar-pro");
        assert_eq!(content_type(std::path::Path::new("Song.GP5")), "application/x-guitar-pro");
        assert_eq!(content_type(std::path::Path::new("Song.mp3")), "application/octet-stream");
        assert_eq!(content_type(std::path::Path::new("Song")), "application/octet-stream");
    }

    /// Searches Songsterr for Wonderwall and downloads the first result's .gp, as another app would:
    /// `cargo test -- --ignored songsterr`.
    #[tokio::test]
    #[ignore = "uses the network"]
    async fn songsterr_tab_search_then_download() {
        let folder = scratch();
        let (address, _) = serve(&folder).await;
        let search = get(format!(
            "{address}/api/tabs/search?q=Wonderwall%20Oasis&title=Wonderwall&artist=Oasis"
        ))
        .send()
        .await
        .unwrap();
        assert_eq!(search.status(), StatusCode::OK);
        let body: serde_json::Value = search.json().await.unwrap();
        let first = &body["results"][0];
        assert_eq!(first["id"], "2");
        assert_eq!(first["title"], "Wonderwall");
        assert_eq!(first["artist"], "Oasis");
        assert_eq!(first["format"], "gp");

        let url = format!("{address}/api/tabs/download?id={}", first["id"].as_str().unwrap());
        let mut tries = 0;
        let file = loop {
            let response = get(url.clone()).send().await.unwrap();
            if response.status() == StatusCode::OK {
                break response.bytes().await.unwrap();
            }
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            tries += 1;
            assert!(tries < 40, "no file after two minutes");
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        };
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(file.as_ref())).unwrap();
        assert!(zip.by_name("Content/score.gpif").is_ok());
        assert!(folder.join("tabs").join("Oasis - Wonderwall.gp").exists());
        let _ = std::fs::remove_dir_all(folder);
    }
}
