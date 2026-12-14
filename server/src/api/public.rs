use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

use super::{ApiError, ApiResult, AppState, ClientIp, RecordingDto, StreamDto};
use crate::db;
use crate::sfu::LayerPref;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/streams", get(list_streams))
        .route("/streams/{id}", get(get_stream))
        .route("/streams/{id}/whep", post(whep))
        .route("/whep/{session}", delete(whep_delete))
        .route("/whep/{session}/layer", post(whep_layer))
        .route("/recordings", get(list_recordings))
        .route("/recordings/{id}", get(get_recording))
        .route("/recordings/{id}/view", post(add_view))
        .route("/events", get(events))
        .route("/media-access", get(media_access))
}

async fn list_streams(State(s): State<AppState>) -> ApiResult<Json<Vec<StreamDto>>> {
    let streams = db::active_streams(&s.db).await?;
    Ok(Json(streams.into_iter().map(|st| StreamDto::new(st, &s.hub, None)).collect()))
}

async fn get_stream(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<StreamDto>> {
    let stream = db::get_stream(&s.db, &id).await?.ok_or(ApiError::NotFound)?;
    // After the broadcast the page can offer the recording.
    let recording: Option<(String,)> = if stream.status == "ended" {
        sqlx::query_as("SELECT id FROM recordings WHERE stream_id = ? AND status = 'ready' AND hidden = 0")
            .bind(&id)
            .fetch_optional(&s.db)
            .await?
    } else {
        None
    };
    Ok(Json(StreamDto::new(stream, &s.hub, recording.map(|r| r.0))))
}

/// WHEP: the viewer posts an SDP offer and gets the answer back in one round trip.
async fn whep(
    State(s): State<AppState>,
    Path(id): Path<String>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    body: String,
) -> ApiResult<Response> {
    check_sdp(&headers, &body)?;
    let answer = s.sfu.view(id, body, ip).await?;
    Ok(sdp_created(answer.sdp, format!("/api/whep/{}", answer.session)))
}

async fn whep_delete(State(s): State<AppState>, Path(session): Path<String>) -> StatusCode {
    s.sfu.close_session(session);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct LayerBody {
    layer: LayerPref,
}

async fn whep_layer(
    State(s): State<AppState>,
    Path(session): Path<String>,
    Json(body): Json<LayerBody>,
) -> StatusCode {
    s.sfu.set_layer(session, body.layer);
    StatusCode::NO_CONTENT
}

async fn list_recordings(
    State(s): State<AppState>,
    Query(q): Query<db::RecordingQuery>,
) -> ApiResult<Json<Value>> {
    let (items, total) = db::list_recordings(&s.db, &q, false).await?;
    let years = db::recording_years(&s.db).await?;
    let items: Vec<RecordingDto> = items.into_iter().map(Into::into).collect();
    Ok(Json(json!({ "items": items, "total": total, "years": years })))
}

async fn get_recording(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<RecordingDto>> {
    let rec = db::get_recording(&s.db, &id).await?.ok_or(ApiError::NotFound)?;
    if rec.hidden || rec.status != "ready" {
        return Err(ApiError::NotFound);
    }
    Ok(Json(rec.into()))
}

/// Upper bound for each of the in-memory "already counted today" tables (~30 MB together).
const MAX_SEEN_VIEWS: usize = 200_000;
/// Views of one recording counted per address and day. Behind one school address
/// every device counts; this only limits inflation by sending made-up viewer ids.
const MAX_VIEWS_PER_ADDRESS: u32 = 500;

/// Counts a view once per device and recording per day (Moscow time).
/// The device is the random `X-Viewer-Id` the browser keeps; without it the address
/// counts, as before. Only real, public recordings are remembered and the tables are
/// bounded, so made-up ids or rotating addresses cannot grow memory.
async fn add_view(
    State(s): State<AppState>,
    Path(id): Path<String>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    static COUNTER: LazyLock<Mutex<ViewCounter>> =
        LazyLock::new(|| Mutex::new(ViewCounter::new(MAX_SEEN_VIEWS, MAX_VIEWS_PER_ADDRESS)));
    if id.len() > 64 || !db::recording_visible(&s.db, &id).await? {
        return Err(ApiError::NotFound);
    }
    let address = crate::util::ip_bucket(ip);
    let viewer = headers
        .get("x-viewer-id")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_viewer_id)
        .map_or(Viewer::Address(address), Viewer::Device);
    let day = (crate::util::now_ms() + 3 * 3_600_000) / 86_400_000;
    let first = COUNTER.lock().unwrap().count(day, &id, viewer, address);
    if first {
        db::add_view(&s.db, &id).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Who watched: the browser's random id, or its address when it sends none.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Viewer {
    Device([u8; 16]),
    Address(std::net::IpAddr),
}

/// 32 hex characters, as generated by the web app (`web/src/lib/viewer.ts`).
fn parse_viewer_id(s: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    (s.len() == 32).then_some(())?;
    hex::decode_to_slice(s, &mut out).ok()?;
    Some(out)
}

/// Views already counted today, per recording.
struct ViewCounter {
    day: i64,
    seen: HashSet<(String, Viewer)>,
    per_address: HashMap<(String, std::net::IpAddr), u32>,
    max_seen: usize,
    max_per_address: u32,
}

impl ViewCounter {
    fn new(max_seen: usize, max_per_address: u32) -> Self {
        ViewCounter { day: 0, seen: HashSet::new(), per_address: HashMap::new(), max_seen, max_per_address }
    }

    /// `true` if this view is new and should be counted. When a table is full,
    /// nothing more is counted until the next day.
    fn count(&mut self, day: i64, id: &str, viewer: Viewer, address: std::net::IpAddr) -> bool {
        if self.day != day {
            self.day = day;
            self.seen.clear();
            self.per_address.clear();
        }
        let key = (id.to_string(), viewer);
        if self.seen.contains(&key) {
            return false;
        }
        let address_key = (id.to_string(), address);
        let from_address = self.per_address.get(&address_key).copied().unwrap_or(0);
        let full = self.seen.len() >= self.max_seen || (from_address == 0 && self.per_address.len() >= self.max_seen);
        if full || from_address >= self.max_per_address {
            return false;
        }
        self.seen.insert(key);
        self.per_address.insert(address_key, from_address + 1);
        true
    }
}

/// Asked by Caddy (`forward_auth`) before it serves a file under `/media` from disk.
/// Caddy sets `X-Forwarded-Uri` to the requested path; 2xx lets the file through.
async fn media_access(State(s): State<AppState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let uri = headers.get("x-forwarded-uri").and_then(|v| v.to_str().ok()).unwrap_or("");
    if super::media_allowed(&s, uri, &headers).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

async fn events(State(s): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = s.hub.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(text) => Some(Ok(Event::default().data(text.as_ref()))),
        // A lagging client just refetches everything.
        Err(_) => Some(Ok(Event::default().data(r#"{"type":"streams"}"#))),
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20)))
}

pub(super) fn check_sdp(headers: &HeaderMap, body: &str) -> ApiResult<()> {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !ct.starts_with("application/sdp") {
        return Err(ApiError::BadRequest("Ожидается Content-Type: application/sdp".into()));
    }
    if body.len() > 64 * 1024 || !body.starts_with("v=0") {
        return Err(ApiError::BadRequest("Некорректное SDP".into()));
    }
    Ok(())
}

pub(super) fn sdp_created(sdp: String, location: String) -> Response {
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, "application/sdp".to_string()), (header::LOCATION, location)],
        sdp,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> std::net::IpAddr {
        s.parse().unwrap()
    }

    fn device(n: u8) -> Viewer {
        Viewer::Device([n; 16])
    }

    #[test]
    fn views_count_per_device_behind_one_address() {
        let mut c = ViewCounter::new(100, 10);
        let school = ip("198.51.100.1");
        assert!(c.count(1, "rec", device(1), school));
        assert!(c.count(1, "rec", device(2), school), "another phone in the same school counts");
        assert!(!c.count(1, "rec", device(1), school), "the same phone counts once a day");
        assert!(c.count(1, "other", device(1), school), "another recording counts");
        assert!(c.count(2, "rec", device(1), school), "the next day counts again");
    }

    #[test]
    fn made_up_ids_are_capped_per_address() {
        let mut c = ViewCounter::new(100, 3);
        let attacker = ip("203.0.113.7");
        for n in 0..3 {
            assert!(c.count(1, "rec", device(n), attacker));
        }
        assert!(!c.count(1, "rec", device(9), attacker), "cap per address and recording");
        assert!(c.count(1, "rec", device(9), ip("203.0.113.8")), "other addresses are not affected");
    }

    #[test]
    fn without_an_id_the_address_counts() {
        let mut c = ViewCounter::new(100, 10);
        let home = ip("203.0.113.7");
        assert!(c.count(1, "rec", Viewer::Address(home), home));
        assert!(!c.count(1, "rec", Viewer::Address(home), home));
    }

    #[test]
    fn view_tables_are_bounded() {
        let mut c = ViewCounter::new(2, 10);
        assert!(c.count(1, "a", device(1), ip("203.0.113.1")));
        assert!(c.count(1, "b", device(1), ip("203.0.113.1")));
        assert!(!c.count(1, "c", device(1), ip("203.0.113.1")), "full table must not grow");
        assert_eq!(c.seen.len(), 2);
    }

    #[test]
    fn viewer_ids() {
        assert_eq!(parse_viewer_id("00ff00ff00ff00ff00ff00ff00ff00ff"), Some([0x00, 0xff].repeat(8).try_into().unwrap()));
        assert_eq!(parse_viewer_id("00ff"), None);
        assert_eq!(parse_viewer_id("zzff00ff00ff00ff00ff00ff00ff00ff"), None);
    }
}
