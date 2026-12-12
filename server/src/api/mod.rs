mod admin;
mod public;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

use crate::auth::LoginLimiter;
use crate::config::Config;
use crate::db::{self, Db};
use crate::hub::Hub;
use crate::sfu::{SfuError, SfuHandle};

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub config: Arc<Config>,
    pub sfu: SfuHandle,
    pub hub: Arc<Hub>,
    pub limiter: Arc<LoginLimiter>,
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .merge(public::routes())
        .merge(admin::routes())
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(CompressionLayer::new());

    // Without Caddy (development, single binary) the server serves /media itself and
    // applies the same check Caddy asks for through /api/media-access.
    let media = Router::new()
        .fallback_service(ServeDir::new(state.config.public_dir()))
        .layer(axum::middleware::from_fn_with_state(state.clone(), media_guard))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        ));

    let mut app = Router::new().nest("/api", api).nest("/media", media);

    // Production normally serves the web app from Caddy; this keeps a single binary usable too.
    // Media segments are already compressed, so only the API and the app get gzip/br.
    if let Some(web) = &state.config.web_dir {
        let index = web.join("index.html");
        let spa = Router::new()
            .fallback_service(ServeDir::new(web).fallback(ServeFile::new(index)))
            .layer(CompressionLayer::new());
        app = app.merge(spa);
    }

    app.with_state(state)
}

async fn media_guard(
    axum::extract::State(s): axum::extract::State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    match media_allowed(&s, req.uri().path(), req.headers()).await {
        Ok(true) => next.run(req).await,
        Ok(false) => ApiError::NotFound.into_response(),
        Err(e) => e.into_response(),
    }
}

/// Whether a file under `/media` may be served. Archive files (`/rec/<id>/...`) are
/// public only while their recording is ready and not hidden; an admin sees them all
/// (the admin page shows thumbnails of hidden recordings). Posters are always public.
/// `path` is the request path with or without the `/media` prefix, still URL-encoded.
pub(crate) async fn media_allowed(s: &AppState, path: &str, headers: &axum::http::HeaderMap) -> ApiResult<bool> {
    let Some(segments) = media_segments(path) else {
        return Ok(false);
    };
    let Some(id) = recording_of(&segments) else {
        return Ok(true);
    };
    Ok(db::recording_visible(&s.db, id).await? || crate::auth::is_admin(&s.db, headers).await?)
}

/// The recording id if the path points into `rec/<id>/`.
fn recording_of(segments: &[String]) -> Option<&str> {
    match segments {
        [first, ..] if first != "rec" => None,
        [_, id, ..] => Some(id),
        // `/rec` or `/rec/` alone: no recording, and nothing to serve either.
        _ => Some(""),
    }
}

/// Splits a request path the way a file server resolves it: percent-decoded, empty and
/// `.` segments dropped, `..` applied, an optional leading `media` removed. `None` for
/// anything that cannot be decoded or climbs above the root, so the check never sees
/// a different file than the one that would be served.
fn media_segments(path: &str) -> Option<Vec<String>> {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode(path)?;
    let mut out: Vec<String> = Vec::new();
    for seg in decoded.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s => out.push(s.to_string()),
        }
    }
    if out.first().is_some_and(|s| s == "media") {
        out.remove(0);
    }
    Some(out)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Client IP: the socket peer, or `X-Forwarded-For` from the trusted reverse proxy.
pub struct ClientIp(pub IpAddr);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip())
            .unwrap_or(IpAddr::from([127, 0, 0, 1]));
        let forwarded = parts.headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
        Ok(ClientIp(client_ip(peer, forwarded, state.config.trust_proxy)))
    }
}

/// The proxy (Caddy on the same host) connects over loopback; a header from anyone
/// else is ignored. The last entry is the one the proxy itself added, earlier ones
/// may come from the client.
fn client_ip(peer: IpAddr, forwarded: Option<&str>, trust_proxy: bool) -> IpAddr {
    if !trust_proxy || !peer.is_loopback() {
        return peer;
    }
    forwarded
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(path: &str) -> Option<Option<String>> {
        media_segments(path).map(|s| recording_of(&s).map(str::to_string))
    }

    #[test]
    fn media_paths_resolve_like_the_file_server() {
        let some = |id: &str| Some(Some(id.to_string()));
        assert_eq!(rec("/rec/abc/v0/index.m3u8"), some("abc"));
        assert_eq!(rec("/media/rec/abc/master.m3u8?x=1"), some("abc"));
        // Tricks that a file server would still resolve into rec/abc.
        assert_eq!(rec("/media//rec/abc/thumb.jpg"), some("abc"));
        assert_eq!(rec("/media/./rec/./abc/thumb.jpg"), some("abc"));
        assert_eq!(rec("/media/posters/../rec/abc/thumb.jpg"), some("abc"));
        assert_eq!(rec("/media/%72ec/%61bc/thumb.jpg"), some("abc"));
        assert_eq!(rec("/media/rec%2Fabc/thumb.jpg"), some("abc"));
        assert_eq!(rec("/media/rec/"), some(""));
        // Not archive files.
        assert_eq!(rec("/media/posters/s1.jpg"), Some(None));
        assert_eq!(rec("/posters/s1.jpg"), Some(None));
        // Undecodable or climbing out of the root: refused.
        assert_eq!(rec("/media/../../etc/passwd"), None);
        assert_eq!(rec("/media/rec/%zz/x"), None);
        assert_eq!(rec("/media/rec/%ff/x"), None);
    }

    #[test]
    fn forwarded_for_only_from_local_proxy() {
        let proxy: IpAddr = "127.0.0.1".parse().unwrap();
        let outsider: IpAddr = "203.0.113.7".parse().unwrap();
        let real: IpAddr = "198.51.100.2".parse().unwrap();
        assert_eq!(client_ip(proxy, Some("198.51.100.2"), true), real);
        // Spoofed entries before the proxy's own one are ignored.
        assert_eq!(client_ip(proxy, Some("10.0.0.1, 198.51.100.2"), true), real);
        assert_eq!(client_ip(outsider, Some("10.0.0.1"), true), outsider);
        assert_eq!(client_ip(proxy, Some("198.51.100.2"), false), proxy);
        assert_eq!(client_ip(proxy, Some("garbage"), true), proxy);
        assert_eq!(client_ip(proxy, None, true), proxy);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("Требуется вход для администрации")]
    Unauthorized,
    #[error("{0}")]
    Forbidden(&'static str),
    #[error("Не найдено")]
    NotFound,
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Conflict(String),
    #[error("Слишком много попыток. Попробуйте через {0} с")]
    TooManyAttempts(u64),
    #[error("{0}")]
    Sfu(#[from] SfuError),
    #[error("Внутренняя ошибка сервера")]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self {
            ApiError::Unauthorized => StatusCode::UNAUTHORIZED,
            ApiError::Forbidden(_) => StatusCode::FORBIDDEN,
            ApiError::NotFound => StatusCode::NOT_FOUND,
            ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ApiError::Conflict(_) => StatusCode::CONFLICT,
            ApiError::TooManyAttempts(_) => StatusCode::TOO_MANY_REQUESTS,
            ApiError::Sfu(SfuError::NotLive) => StatusCode::NOT_FOUND,
            ApiError::Sfu(SfuError::Busy) => StatusCode::CONFLICT,
            ApiError::Sfu(SfuError::TooManyViewers) => StatusCode::TOO_MANY_REQUESTS,
            ApiError::Sfu(SfuError::BadOffer(_)) => StatusCode::BAD_REQUEST,
            ApiError::Sfu(SfuError::Unavailable | SfuError::Overloaded) => StatusCode::SERVICE_UNAVAILABLE,
            ApiError::Internal(e) => {
                tracing::error!("internal error: {e:#}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let code = match &self {
            ApiError::Sfu(SfuError::Busy) => "busy",
            ApiError::Sfu(SfuError::NotLive) => "not_live",
            _ => "error",
        };
        (status, axum::Json(json!({ "error": self.to_string(), "code": code }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

// ---------------------------------------------------------------------------
// Response shapes

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDto {
    pub id: String,
    pub title: String,
    pub description: String,
    pub category: String,
    /// scheduled | live | reconnecting | ended
    pub status: &'static str,
    pub scheduled_at: Option<i64>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub viewers: u32,
    pub poster_url: Option<String>,
    pub recording_id: Option<String>,
}

impl StreamDto {
    pub fn new(s: db::Stream, hub: &Hub, recording_id: Option<String>) -> Self {
        let rt = hub.runtime(&s.id);
        let status = match s.status.as_str() {
            "live" => match rt {
                Some(r) if r.publisher => "live",
                _ => "reconnecting",
            },
            "scheduled" => "scheduled",
            _ => "ended",
        };
        StreamDto {
            poster_url: s.poster_at.map(|v| format!("/media/posters/{}.jpg?v={v}", s.id)),
            viewers: rt.map(|r| r.viewers).unwrap_or(0),
            id: s.id,
            title: s.title,
            description: s.description,
            category: s.category,
            status,
            scheduled_at: s.scheduled_at,
            started_at: s.started_at,
            ended_at: s.ended_at,
            recording_id,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingDto {
    pub id: String,
    pub stream_id: Option<String>,
    pub title: String,
    pub description: String,
    pub category: String,
    pub status: String,
    pub hidden: bool,
    pub recorded_at: i64,
    pub duration_ms: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub thumbnail_url: Option<String>,
    pub playlist_url: Option<String>,
    pub qualities: Vec<u32>,
    pub views: i64,
    pub error: Option<String>,
}

impl From<db::Recording> for RecordingDto {
    fn from(r: db::Recording) -> Self {
        let renditions: Vec<db::Rendition> = serde_json::from_str(&r.renditions).unwrap_or_default();
        let ready = r.status == "ready";
        let mut qualities: Vec<u32> = renditions.iter().map(|x| x.height).collect();
        qualities.sort_unstable_by(|a, b| b.cmp(a));
        RecordingDto {
            thumbnail_url: r.has_thumb.then(|| format!("/media/rec/{}/thumb.jpg", r.id)),
            playlist_url: ready.then(|| format!("/media/rec/{}/master.m3u8", r.id)),
            qualities,
            id: r.id,
            stream_id: r.stream_id,
            title: r.title,
            description: r.description,
            category: r.category,
            status: r.status,
            hidden: r.hidden,
            recorded_at: r.recorded_at,
            duration_ms: r.duration_ms,
            width: r.width,
            height: r.height,
            views: r.views,
            error: r.error,
        }
    }
}
