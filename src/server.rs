use std::collections::HashMap;
use std::io::SeekFrom;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, oneshot};
use tokio_util::io::ReaderStream;

use crate::config::{
    constant_time_eq, guess_mime_and_kind, new_item_id, now_ms, save_history, publish_part,
    DropItem, DropKind, DropSource, PublicDropItem, MAX_HISTORY_ITEMS,
};
use crate::net::MdnsAdvertiser;

const WEB_HTML: &str = include_str!("web/index.html");
const ICON_PNG: &[u8] = include_bytes!("../assets/icon_192.png");
const AUTH_COOKIE_NAME: &str = "monodrop_t";
const MAX_TEXT_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub struct UploadProgress {
    pub file_name: String,
    pub received_bytes: u64,
}

#[derive(Debug, Clone)]
pub enum ServerEvent {
    ItemAdded { from_phone: bool, summary: String },
    ItemsChanged,
    ClientsChanged(usize),
    UploadProgress(Option<UploadProgress>),
    StatusChanged(Option<String>),
}

pub struct DropHub {
    pub items: RwLock<Vec<DropItem>>,
    token: RwLock<String>,
    save_dir: RwLock<PathBuf>,
    host_name: String,
    theme_dark: AtomicBool,
    lang_ru: AtomicBool,
    auto_copy_text: AtomicBool,
    connected_clients: AtomicUsize,
    ws_tx: broadcast::Sender<String>,
    ui_tx: Mutex<mpsc::Sender<ServerEvent>>,
    on_notify: Box<dyn Fn() + Send + Sync>,
}

impl DropHub {
    pub fn new(
        initial_items: Vec<DropItem>,
        token: String,
        save_dir: PathBuf,
        theme_dark: bool,
        lang_ru: bool,
        auto_copy_text: bool,
        ui_tx: mpsc::Sender<ServerEvent>,
        on_notify: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        let (ws_tx, _) = broadcast::channel(64);
        let host_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string());
        Arc::new(Self {
            items: RwLock::new(initial_items),
            token: RwLock::new(token),
            save_dir: RwLock::new(save_dir),
            host_name,
            theme_dark: AtomicBool::new(theme_dark),
            lang_ru: AtomicBool::new(lang_ru),
            auto_copy_text: AtomicBool::new(auto_copy_text),
            connected_clients: AtomicUsize::new(0),
            ws_tx,
            ui_tx: Mutex::new(ui_tx),
            on_notify: Box::new(on_notify),
        })
    }

    fn emit_ui(&self, ev: ServerEvent) {
        if let Ok(tx) = self.ui_tx.lock() {
            let _ = tx.send(ev);
        }
        (self.on_notify)();
    }

    fn broadcast_json(&self, payload: serde_json::Value) {
        let _ = self.ws_tx.send(payload.to_string());
    }

    pub fn token(&self) -> String {
        self.token.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn set_token(&self, new_token: String) {
        if let Ok(mut g) = self.token.write() {
            *g = new_token;
        }
        self.broadcast_json(serde_json::json!({ "type": "auth_reset" }));
    }

    pub fn set_save_dir(&self, dir: PathBuf) {
        if let Ok(mut g) = self.save_dir.write() {
            *g = dir;
        }
    }

    pub fn save_dir(&self) -> PathBuf {
        self.save_dir
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| crate::config::AppConfig::default_save_dir())
    }

    pub fn set_theme_and_lang(&self, dark: bool, is_ru: bool) {
        let old_d = self.theme_dark.swap(dark, Ordering::Relaxed);
        let old_l = self.lang_ru.swap(is_ru, Ordering::Relaxed);
        if old_d != dark || old_l != is_ru {
            self.broadcast_json(serde_json::json!({
                "type": "theme",
                "theme": if dark { "dark" } else { "light" },
                "lang": if is_ru { "ru" } else { "en" },
            }));
        }
    }

    pub fn set_auto_copy_text(&self, enabled: bool) {
        self.auto_copy_text.store(enabled, Ordering::Relaxed);
    }

    pub fn snapshot_items(&self) -> Vec<DropItem> {
        self.items.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn push_item(&self, item: DropItem, persist: bool) {
        let pub_item = PublicDropItem::from(&item);
        let from_phone = item.source == DropSource::Phone;
        let summary = match item.kind {
            DropKind::Text => item
                .text
                .as_deref()
                .map(|t| mono_core::win::truncate_utf8(t.trim(), 48))
                .unwrap_or_default(),
            DropKind::Image | DropKind::File => {
                item.file_name.clone().unwrap_or_else(|| "file".to_string())
            }
        };

        let snapshot = if let Ok(mut list) = self.items.write() {
            list.insert(0, item);
            list.truncate(MAX_HISTORY_ITEMS);
            Some(list.clone())
        } else {
            None
        };

        if persist {
            if let Some(items) = snapshot {
                save_history(&items);
            }
        }

        self.broadcast_json(serde_json::json!({
            "type": "item_added",
            "item": pub_item,
        }));
        self.emit_ui(ServerEvent::ItemAdded {
            from_phone,
            summary,
        });
    }

    pub fn delete_item(&self, id: &str, persist: bool) -> bool {
        let (removed, snapshot) = if let Ok(mut list) = self.items.write() {
            let before = list.len();
            list.retain(|x| x.id != id);
            let changed = list.len() != before;
            (changed, if changed { Some(list.clone()) } else { None })
        } else {
            (false, None)
        };
        if removed {
            if persist {
                if let Some(items) = snapshot {
                    save_history(&items);
                }
            }
            self.broadcast_json(serde_json::json!({
                "type": "item_deleted",
                "id": id,
            }));
            self.emit_ui(ServerEvent::ItemsChanged);
        }
        removed
    }

    pub fn clear_all(&self, persist: bool) {
        if let Ok(mut list) = self.items.write() {
            list.clear();
        }
        if persist {
            save_history(&[]);
        }
        self.broadcast_json(serde_json::json!({ "type": "cleared" }));
        self.emit_ui(ServerEvent::ItemsChanged);
    }

    pub fn share_local_file(&self, path: PathBuf, persist: bool) -> Result<(), String> {
        let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
        if !meta.is_file() {
            return Err("Not a file".into());
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let (mime, kind) = guess_mime_and_kind(&file_name);
        let item = DropItem {
            id: new_item_id(),
            source: DropSource::Pc,
            kind,
            timestamp_ms: now_ms(),
            text: None,
            file_name: Some(file_name),
            file_path: Some(path),
            size_bytes: meta.len(),
            mime: Some(mime.to_string()),
        };
        self.push_item(item, persist);
        Ok(())
    }

    pub fn share_pc_text(&self, text: String, persist: bool) {
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let item = DropItem {
            id: new_item_id(),
            source: DropSource::Pc,
            kind: DropKind::Text,
            timestamp_ms: now_ms(),
            text: Some(trimmed),
            file_name: None,
            file_path: None,
            size_bytes: 0,
            mime: None,
        };
        self.push_item(item, persist);
    }

    pub fn share_pc_png_bytes(&self, png_bytes: &[u8], persist: bool) -> Result<(), String> {
        let dir = self.save_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let base_name = format!("clipboard_{}.png", now_ms());
        let part = dir.join(format!(".{}.part", new_item_id()));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&part)
            .map_err(|e| e.to_string())?;
        let write_result = std::io::Write::write_all(&mut file, png_bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = write_result.and_then(|_| publish_part(&part, &dir, &base_name));
        let (name, path) = match result {
            Ok(final_file) => final_file,
            Err(e) => { let _ = std::fs::remove_file(&part); return Err(e.to_string()); }
        };
        let item = DropItem {
            id: new_item_id(),
            source: DropSource::Pc,
            kind: DropKind::Image,
            timestamp_ms: now_ms(),
            text: None,
            file_name: Some(name),
            file_path: Some(path),
            size_bytes: png_bytes.len() as u64,
            mime: Some("image/png".to_string()),
        };
        self.push_item(item, persist);
        Ok(())
    }
}

pub struct ServerController {
    rt: tokio::runtime::Runtime,
    hub: Arc<DropHub>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    mdns: Option<MdnsAdvertiser>,
    running: bool,
    bound_port: Option<u16>,
    last_error: Option<String>,
}

impl ServerController {
    pub fn new(hub: Arc<DropHub>) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {}", e))?;
        Ok(Self {
            rt,
            hub,
            shutdown_tx: None,
            mdns: None,
            running: false,
            bound_port: None,
            last_error: None,
        })
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn start(&mut self, port: u16, mdns_ip: Option<Ipv4Addr>) {
        if self.running && self.bound_port == Some(port) {
            self.refresh_mdns(port, mdns_ip);
            return;
        }
        self.stop();

        let bind_addr = SocketAddr::from(([0, 0, 0, 0], port));
        let listener_res = self.rt.block_on(tokio::net::TcpListener::bind(bind_addr));
        let listener = match listener_res {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("Port {} bind failed: {}", port, e);
                self.last_error = Some(msg.clone());
                self.running = false;
                self.hub.emit_ui(ServerEvent::StatusChanged(Some(msg)));
                return;
            }
        };

        let (tx, rx) = oneshot::channel::<()>();
        let router = build_router(self.hub.clone());
        self.rt.spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });

        self.shutdown_tx = Some(tx);
        self.running = true;
        self.bound_port = Some(port);
        self.last_error = None;
        self.refresh_mdns(port, mdns_ip);

        self.hub.emit_ui(ServerEvent::StatusChanged(None));
    }

    pub fn refresh_mdns(&mut self, port: u16, mdns_ip: Option<Ipv4Addr>) {
        self.mdns = None;
        if self.running {
            if let Some(ip) = mdns_ip {
                self.mdns = MdnsAdvertiser::start(ip, port).ok();
            }
        }
    }

    pub fn stop(&mut self) {
        self.mdns = None;
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if self.running {
            self.running = false;
            self.bound_port = None;
            self.hub.emit_ui(ServerEvent::StatusChanged(None));
        }
    }
}

impl Drop for ServerController {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Axum Router & Handlers
// ---------------------------------------------------------------------------

pub fn build_router(hub: Arc<DropHub>) -> Router {
    let upload_route = Router::new()
        .route("/api/upload", post(handle_upload))
        .layer(DefaultBodyLimit::disable());

    Router::new()
        .route("/", get(handle_index))
        .route("/manifest.webmanifest", get(handle_manifest))
        .route("/icon.png", get(handle_icon))
        .route("/api/auth", post(handle_auth))
        .route("/api/items", get(handle_list_items))
        .route("/api/text", post(handle_post_text))
        .route("/api/items/{id}", delete(handle_delete_item))
        .route("/api/file/{id}", get(handle_get_file))
        .route("/ws", get(handle_ws))
        .merge(upload_route)
        .with_state(hub)
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn is_authorized(hub: &DropHub, headers: &HeaderMap, query: &HashMap<String, String>) -> bool {
    let expected = hub.token();
    if expected.is_empty() {
        return false;
    }
    if let Some(t) = query.get("t") {
        if constant_time_eq(t, &expected) {
            return true;
        }
    }
    if let Some(h) = headers.get("x-drop-token").and_then(|v| v.to_str().ok()) {
        if constant_time_eq(h.trim(), &expected) {
            return true;
        }
    }
    if let Some(c) = extract_cookie(headers, AUTH_COOKIE_NAME) {
        if constant_time_eq(&c, &expected) {
            return true;
        }
    }
    false
}

fn auth_cookie_header(token: &str) -> String {
    format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000",
        AUTH_COOKIE_NAME, token
    )
}

async fn handle_index(
    State(hub): State<Arc<DropHub>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(t) = query.get("t") {
        let expected = hub.token();
        if constant_time_eq(t, &expected) {
            let mut resp = Redirect::to("/").into_response();
            if let Ok(val) = HeaderValue::from_str(&auth_cookie_header(&expected)) {
                resp.headers_mut().insert(header::SET_COOKIE, val);
            }
            return resp;
        }
    }
    Html(WEB_HTML).into_response()
}

async fn handle_manifest() -> Response {
    let body = serde_json::json!({
        "name": "mono.drop",
        "short_name": "mono.drop",
        "start_url": "/",
        "display": "standalone",
        "background_color": "#121212",
        "theme_color": "#121212",
        "icons": [{
            "src": "/icon.png",
            "sizes": "192x192",
            "type": "image/png"
        }]
    })
    .to_string();
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/manifest+json"),
        )],
        body,
    )
        .into_response()
}

async fn handle_icon() -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        ICON_PNG,
    )
        .into_response()
}

#[derive(Deserialize)]
struct AuthReq {
    token: String,
}

async fn handle_auth(State(hub): State<Arc<DropHub>>, Json(body): Json<AuthReq>) -> Response {
    let expected = hub.token();
    if !constant_time_eq(body.token.trim(), &expected) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut resp = StatusCode::OK.into_response();
    if let Ok(val) = HeaderValue::from_str(&auth_cookie_header(&expected)) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

#[derive(Serialize)]
struct ItemsResp {
    host: String,
    theme: &'static str,
    lang: &'static str,
    items: Vec<PublicDropItem>,
}

async fn handle_list_items(
    State(hub): State<Arc<DropHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&hub, &headers, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let items: Vec<PublicDropItem> = hub
        .snapshot_items()
        .iter()
        .map(PublicDropItem::from)
        .collect();
    Json(ItemsResp {
        host: hub.host_name.clone(),
        theme: if hub.theme_dark.load(Ordering::Relaxed) {
            "dark"
        } else {
            "light"
        },
        lang: if hub.lang_ru.load(Ordering::Relaxed) {
            "ru"
        } else {
            "en"
        },
        items,
    })
    .into_response()
}

#[derive(Deserialize)]
struct TextReq {
    text: String,
}

async fn handle_post_text(
    State(hub): State<Arc<DropHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Json(body): Json<TextReq>,
) -> Response {
    if !is_authorized(&hub, &headers, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let text = body.text.trim().to_string();
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return StatusCode::BAD_REQUEST.into_response();
    }

    if hub.auto_copy_text.load(Ordering::Relaxed) {
        let _ = crate::win::write_clipboard_text(&text);
    }

    let item = DropItem {
        id: new_item_id(),
        source: DropSource::Phone,
        kind: DropKind::Text,
        timestamp_ms: now_ms(),
        text: Some(text),
        file_name: None,
        file_path: None,
        size_bytes: 0,
        mime: None,
    };
    let pub_item = PublicDropItem::from(&item);
    hub.push_item(item, true);
    (StatusCode::CREATED, Json(pub_item)).into_response()
}

async fn handle_upload(
    State(hub): State<Arc<DropHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if !is_authorized(&hub, &headers, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let save_dir = hub.save_dir();
    if let Err(e) = tokio::fs::create_dir_all(&save_dir).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }

    let mut created: Vec<PublicDropItem> = Vec::new();

    loop {
        let next = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                hub.emit_ui(ServerEvent::UploadProgress(None));
                return (e.status(), e.body_text()).into_response();
            }
        };

        let raw_name = next
            .file_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("upload_{}", now_ms()));
        let mut field = next;
        let id = new_item_id();
        let part_path = save_dir.join(format!(".{}.part", id));

        let mut file = match tokio::fs::OpenOptions::new().write(true).create_new(true).open(&part_path).await {
            Ok(f) => f,
            Err(e) => {
                hub.emit_ui(ServerEvent::UploadProgress(None));
                return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
            }
        };

        let mut total_written: u64 = 0;
        let mut last_emit = Instant::now();
        hub.emit_ui(ServerEvent::UploadProgress(Some(UploadProgress {
            file_name: raw_name.clone(),
            received_bytes: 0,
        })));

        let stream_res: Result<(), (StatusCode, String)> = async {
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| (e.status(), e.body_text()))?
            {
                file.write_all(&chunk)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                total_written += chunk.len() as u64;
                if last_emit.elapsed() >= Duration::from_millis(120) {
                    last_emit = Instant::now();
                    hub.emit_ui(ServerEvent::UploadProgress(Some(UploadProgress {
                        file_name: raw_name.clone(),
                        received_bytes: total_written,
                    })));
                }
            }
            file.flush()
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok(())
        }
        .await;

        drop(file);

        if let Err((code, msg)) = stream_res {
            let _ = tokio::fs::remove_file(&part_path).await;
            hub.emit_ui(ServerEvent::UploadProgress(None));
            return (code, msg).into_response();
        }

        let (final_name, final_path) = match publish_part(&part_path, &save_dir, &raw_name) {
            Ok(final_file) => final_file,
            Err(e) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                hub.emit_ui(ServerEvent::UploadProgress(None));
                return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
            }
        };

        let (mime, kind) = guess_mime_and_kind(&final_name);
        let item = DropItem {
            id,
            source: DropSource::Phone,
            kind,
            timestamp_ms: now_ms(),
            text: None,
            file_name: Some(final_name),
            file_path: Some(final_path),
            size_bytes: total_written,
            mime: Some(mime.to_string()),
        };
        created.push(PublicDropItem::from(&item));
        hub.push_item(item, true);
    }

    hub.emit_ui(ServerEvent::UploadProgress(None));
    (StatusCode::CREATED, Json(created)).into_response()
}

async fn handle_delete_item(
    State(hub): State<Arc<DropHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Response {
    if !is_authorized(&hub, &headers, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if hub.delete_item(&id, true) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn handle_get_file(
    State(hub): State<Arc<DropHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Response {
    if !is_authorized(&hub, &headers, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let item = hub
        .items
        .read()
        .ok()
        .and_then(|list| list.iter().find(|x| x.id == id).cloned());
    let Some(item) = item else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(path) = item.file_path else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let total_len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let file_name = item.file_name.as_deref().unwrap_or("file");
    let mime = item
        .mime
        .as_deref()
        .unwrap_or("application/octet-stream");
    let inline = query.get("inline").map(|v| v == "1").unwrap_or(false);
    let disp = content_disposition(file_name, inline);

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some((start, end)) = parse_byte_range(range_hdr, total_len) {
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let chunk_len = end - start + 1;
            let stream = ReaderStream::new(file.take(chunk_len));
            let mut resp = Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, mime)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, chunk_len.to_string())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", start, end, total_len),
                )
                .header(header::CONTENT_DISPOSITION, disp)
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            if inline {
                resp.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=3600"),
                );
            }
            return resp;
        } else if total_len > 0 {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{}", total_len))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        }
    }

    let stream = ReaderStream::new(file);
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total_len.to_string())
        .header(header::CONTENT_DISPOSITION, disp)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if inline {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=3600"),
        );
    }
    resp
}

fn parse_byte_range(header_val: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header_val.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (s, e) = spec.split_once('-')?;
    if s.is_empty() {
        let suffix: u64 = e.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: u64 = s.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if e.is_empty() {
            total - 1
        } else {
            e.parse::<u64>().ok()?.min(total - 1)
        };
        (start <= end).then_some((start, end))
    }
}

fn content_disposition(name: &str, inline: bool) -> String {
    let kind = if inline { "inline" } else { "attachment" };
    let ascii_fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::with_capacity(name.len() * 3);
    for b in name.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'~');
        if keep {
            encoded.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{:02X}", b);
        }
    }
    format!(
        "{}; filename=\"{}\"; filename*=UTF-8''{}",
        kind, ascii_fallback, encoded
    )
}

struct WsClientGuard {
    hub: Arc<DropHub>,
}

impl WsClientGuard {
    fn enter(hub: Arc<DropHub>) -> Self {
        let n = hub.connected_clients.fetch_add(1, Ordering::SeqCst) + 1;
        hub.emit_ui(ServerEvent::ClientsChanged(n));
        Self { hub }
    }
}

impl Drop for WsClientGuard {
    fn drop(&mut self) {
        let prev = self.hub.connected_clients.fetch_sub(1, Ordering::SeqCst);
        self.hub
            .emit_ui(ServerEvent::ClientsChanged(prev.saturating_sub(1)));
    }
}

async fn handle_ws(
    State(hub): State<Arc<DropHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_authorized(&hub, &headers, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| run_ws_session(hub, socket))
}

async fn run_ws_session(hub: Arc<DropHub>, socket: WebSocket) {
    let _guard = WsClientGuard::enter(hub.clone());
    let mut rx = hub.ws_tx.subscribe();
    let (mut sender, mut receiver) = socket.split();

    let send_task = tokio::spawn(async move {
        while let Ok(msg) = rx.recv().await {
            let is_reset = msg.contains("\"auth_reset\"");
            if sender.send(Message::Text(msg.into())).await.is_err() {
                break;
            }
            if is_reset {
                let _ = sender.close().await;
                break;
            }
        }
    });

    while let Some(Ok(frame)) = receiver.next().await {
        if matches!(frame, Message::Close(_)) {
            break;
        }
    }
    send_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    fn make_test_hub() -> (Arc<DropHub>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("monodrop_test_{}", new_item_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::channel();
        let hub = DropHub::new(
            Vec::new(),
            "deadbeef12345678".into(),
            dir.clone(),
            true,
            true,
            false,
            tx,
            || {},
        );
        (hub, dir)
    }


    #[test]
    fn concurrent_publication_preserves_both_files() {
        let dir = std::env::temp_dir().join(format!("monodrop_collision_{}", new_item_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.part");
        let b = dir.join("b.part");
        std::fs::write(&a, b"first").unwrap();
        std::fs::write(&b, b"second").unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let jobs = [(a, b"first".as_slice()), (b, b"second".as_slice())];
        let handles: Vec<_> = jobs.into_iter().map(|(part, data)| {
            let dir = dir.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let (_, path) = publish_part(&part, &dir, "photo.jpg").unwrap();
                (path, data)
            })
        }).collect();
        let mut paths = Vec::new();
        for handle in handles {
            let (path, expected) = handle.join().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), expected);
            paths.push(path);
        }
        assert_ne!(paths[0], paths[1]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        for path in paths { std::fs::remove_file(path).unwrap(); }
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn auth_text_upload_range_download_and_delete_roundtrip() {
        let (hub, dir) = make_test_hub();
        let app = build_router(hub.clone());

        // 1. Unauthenticated API request -> 401
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // 2. Post text with token header -> 201
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/text")
                    .header("x-drop-token", "deadbeef12345678")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"https://example.com"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);

        // 3. Multipart upload with traversal filename -> sanitized inside save_dir
        let boundary = "BOUNDARY123";
        let payload = concat!(
            "--BOUNDARY123\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"../../привет.txt\"\r\n",
            "Content-Type: text/plain\r\n\r\n",
            "0123456789ABCDEF",
            "\r\n--BOUNDARY123--\r\n"
        );
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/upload")
                    .header("x-drop-token", "deadbeef12345678")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={}", boundary),
                    )
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let uploaded_path = dir.join("привет.txt");
        assert!(uploaded_path.is_file());

        let file_id = hub.snapshot_items()[0].id.clone();

        // 4. Range download bytes=4-9 -> "456789"
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/file/{}", file_id))
                    .header("x-drop-token", "deadbeef12345678")
                    .header(header::RANGE, "bytes=4-9")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        let body_bytes = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body_bytes[..], b"456789");

        // 5. Delete item -> 204
        let res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/items/{}", file_id))
                    .header("x-drop-token", "deadbeef12345678")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
