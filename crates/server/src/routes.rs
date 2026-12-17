//! HTTP and WebSocket routes.

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use dp832::{ChannelId, Protection, Setpoint};
use psu_core::{DeviceView, Supervisor, SystemState};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;

#[derive(Clone)]
pub struct AppState {
    pub supervisor: Arc<Supervisor>,
    pub store: Arc<psu_core::Store>,
    pub log: Arc<psu_core::LogControl>,
    #[cfg(feature = "simulation")]
    pub simulation: Option<Arc<crate::simulation::SimRegistry>>,
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/state", get(get_state))
        .route("/devices", get(get_devices))
        .route(
            "/devices/{slot}/channels/{channel}/setpoint",
            put(put_setpoint),
        )
        .route(
            "/devices/{slot}/channels/{channel}/protection",
            put(put_protection),
        )
        .route(
            "/devices/{slot}/channels/{channel}/output",
            post(post_output),
        )
        .route("/devices/{slot}/channels/{channel}/log", put(put_logging))
        .route(
            "/devices/{slot}/channels/{channel}/log/new-file",
            post(post_new_log_file),
        )
        .route("/log", get(get_log_settings).put(put_log_settings))
        .route("/log/files", get(get_log_files))
        .route("/log/files/{name}", get(download_log_file))
        .route(
            "/devices/{slot}/channels/{channel}/history",
            get(get_history),
        )
        .route("/stream", get(stream))
        .route("/openapi.json", get(openapi_json))
        .merge(crate::profiles::routes());

    #[cfg(feature = "simulation")]
    let api = api.merge(crate::simulation::routes());

    Router::new()
        .nest("/api", api)
        // The SPA is served from the same origin and port as the API, so there
        // is no CORS surface and nothing to configure per deployment.
        .merge(crate::assets::routes())
        .with_state(state)
}

#[utoipa::path(
    get, path = "/api/state", tag = "bench",
    responses((status = 200, description = "Everything the server knows right now. \
        Readings are null when a supply is not answering — that means unknown, never zero.",
        body = SystemState)))]
pub async fn get_state(State(state): State<AppState>) -> Json<SystemState> {
    Json(state.supervisor.snapshot())
}

#[utoipa::path(
    get, path = "/api/devices", tag = "bench",
    responses((status = 200, body = Vec<DeviceView>)))]
pub async fn get_devices(State(state): State<AppState>) -> Json<Vec<DeviceView>> {
    Json(state.supervisor.snapshot().devices)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SetpointBody {
    pub volt: f64,
    pub curr_limit: f64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ProtectionBody {
    pub ovp_level: f64,
    pub ovp_enabled: bool,
    pub ocp_level: f64,
    pub ocp_enabled: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct OutputBody {
    pub on: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LoggingBody {
    pub enabled: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Accepted {
    pub ok: bool,
}

#[utoipa::path(
    put, path = "/api/devices/{slot}/channels/{channel}/setpoint", tag = "bench",
    params(("slot" = String, Path,), ("channel" = String, Path, description = "CH1, CH2 or CH3")),
    request_body = SetpointBody,
    responses(
        (status = 200, body = Accepted),
        (status = 404, description = "No such supply or channel", body = ApiError),
        (status = 409, description = "The channel is frozen after a limit violation", body = ApiError),
        (status = 422, description = "Exceeds the operator-configured limit for this channel",
            body = ApiError),
        (status = 503, description = "The supply is not answering", body = ApiError)))]
pub async fn put_setpoint(
    State(state): State<AppState>,
    Path((slot, channel)): Path<(String, String)>,
    Json(body): Json<SetpointBody>,
) -> Result<Json<Accepted>, ApiError> {
    let channel = parse_channel(&channel)?;
    validate_finite(body.volt, "volt")?;
    validate_finite(body.curr_limit, "curr_limit")?;

    state
        .supervisor
        .set_setpoint(
            &slot,
            channel,
            Setpoint {
                volt: body.volt,
                curr_limit: body.curr_limit,
            },
        )
        .await
        .map_err(|e| ApiError::from_command(e).at(&slot, Some(channel.to_string())))?;

    // Whatever a profile wrote here is no longer what the channel holds, so its
    // ownership ends now rather than at the next verification sweep.
    if let Err(e) = state.store.release(&slot, channel) {
        tracing::warn!(error = %e, "could not release a channel claim");
    }

    Ok(Json(Accepted { ok: true }))
}

#[utoipa::path(
    put, path = "/api/devices/{slot}/channels/{channel}/protection", tag = "bench",
    params(("slot" = String, Path,), ("channel" = String, Path,)),
    request_body = ProtectionBody,
    responses(
        (status = 200, body = Accepted),
        (status = 422, description = "A threshold exceeds the channel's limit", body = ApiError)))]
pub async fn put_protection(
    State(state): State<AppState>,
    Path((slot, channel)): Path<(String, String)>,
    Json(body): Json<ProtectionBody>,
) -> Result<Json<Accepted>, ApiError> {
    let channel = parse_channel(&channel)?;
    validate_finite(body.ovp_level, "ovp_level")?;
    validate_finite(body.ocp_level, "ocp_level")?;

    state
        .supervisor
        .set_protection(
            &slot,
            channel,
            Protection {
                ovp_level: body.ovp_level,
                ovp_enabled: body.ovp_enabled,
                ocp_level: body.ocp_level,
                ocp_enabled: body.ocp_enabled,
            },
        )
        .await
        .map_err(|e| ApiError::from_command(e).at(&slot, Some(channel.to_string())))?;

    Ok(Json(Accepted { ok: true }))
}

#[utoipa::path(
    post, path = "/api/devices/{slot}/channels/{channel}/output", tag = "bench",
    params(("slot" = String, Path,), ("channel" = String, Path,)),
    request_body = OutputBody,
    responses(
        (status = 200, body = Accepted),
        (status = 409, description = "Switching on is refused — the supply is quarantined, \
            or the channel is frozen. Switching off is never refused.", body = ApiError),
        (status = 503, description = "The supply is not answering", body = ApiError)))]
pub async fn post_output(
    State(state): State<AppState>,
    Path((slot, channel)): Path<(String, String)>,
    Json(body): Json<OutputBody>,
) -> Result<Json<Accepted>, ApiError> {
    let channel = parse_channel(&channel)?;

    state
        .supervisor
        .set_output(&slot, channel, body.on)
        .await
        .map_err(|e| ApiError::from_command(e).at(&slot, Some(channel.to_string())))?;

    Ok(Json(Accepted { ok: true }))
}

#[utoipa::path(
    put, path = "/api/devices/{slot}/channels/{channel}/log", tag = "bench",
    params(("slot" = String, Path,), ("channel" = String, Path,)),
    request_body = LoggingBody,
    responses(
        (status = 200, body = Accepted),
        (status = 404, description = "No such supply or channel", body = ApiError)))]
pub async fn put_logging(
    State(state): State<AppState>,
    Path((slot, channel)): Path<(String, String)>,
    Json(body): Json<LoggingBody>,
) -> Result<Json<Accepted>, ApiError> {
    let channel = parse_channel(&channel)?;
    // offline supplies can be switched too, they are logged as gaps
    if state.supervisor.snapshot().device(&slot).is_none() {
        return Err(ApiError::from_command(psu_core::CommandError::UnknownSlot).at(&slot, None));
    }

    state
        .store
        .set_logging(&slot, channel, body.enabled)
        .map_err(crate::profiles::store_error)?;
    let logged = state
        .store
        .logged_channels()
        .map_err(crate::profiles::store_error)?;
    state.supervisor.set_logging(&logged);
    tracing::info!(slot = %slot, channel = %channel, enabled = body.enabled, "CSV logging switched");

    Ok(Json(Accepted { ok: true }))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct NewLogFileBody {
    /// Optional name, letters, digits and `-`. The UTC start time is always
    /// part of the file name.
    pub label: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NewLogFile {
    /// The file the channel writes to from now on, today's part of it.
    pub file: String,
}

#[utoipa::path(
    post, path = "/api/devices/{slot}/channels/{channel}/log/new-file", tag = "bench",
    params(("slot" = String, Path,), ("channel" = String, Path,)),
    request_body = NewLogFileBody,
    responses(
        (status = 200, body = NewLogFile),
        (status = 400, description = "The name has characters a file name cannot carry",
            body = ApiError),
        (status = 404, description = "No such supply or channel", body = ApiError)))]
pub async fn post_new_log_file(
    State(state): State<AppState>,
    Path((slot, channel)): Path<(String, String)>,
    Json(body): Json<NewLogFileBody>,
) -> Result<Json<NewLogFile>, ApiError> {
    let channel = parse_channel(&channel)?;
    if state.supervisor.snapshot().device(&slot).is_none() {
        return Err(ApiError::from_command(psu_core::CommandError::UnknownSlot).at(&slot, None));
    }
    let now = std::time::SystemTime::now();
    let suffix = psu_core::new_suffix(now, body.label.as_deref())
        .map_err(|msg| ApiError::bad_request("VALIDATION_FAILED", msg))?;

    state
        .store
        .start_log_file(&slot, channel, &suffix)
        .map_err(crate::profiles::store_error)?;
    let logged = state
        .store
        .logged_channels()
        .map_err(crate::profiles::store_error)?;
    state.supervisor.set_logging(&logged);

    let day = psu_core::csvlog::utc_day(now);
    let file = psu_core::file_name(&slot, channel, &day, Some(&suffix));
    tracing::info!(slot = %slot, channel = %channel, file = %file, "CSV logging to a new file");
    Ok(Json(NewLogFile { file }))
}

/// The CSV log settings, as the UI shows them.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LogSettings {
    /// Where the files go. Set in the config file only.
    pub dir: String,
    pub interval_secs: f64,
    /// One measurement poll; faster would only repeat readings.
    pub min_interval_secs: f64,
    pub max_interval_secs: f64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LogSettingsBody {
    pub interval_secs: f64,
}

fn log_settings(log: &psu_core::LogControl) -> LogSettings {
    LogSettings {
        dir: log.dir().display().to_string(),
        interval_secs: log.interval().as_secs_f64(),
        min_interval_secs: log.min_interval().as_secs_f64(),
        max_interval_secs: psu_core::csvlog::MAX_INTERVAL.as_secs_f64(),
    }
}

#[utoipa::path(
    get, path = "/api/log", tag = "bench",
    responses((status = 200, body = LogSettings)))]
pub async fn get_log_settings(State(state): State<AppState>) -> Json<LogSettings> {
    Json(log_settings(&state.log))
}

#[utoipa::path(
    put, path = "/api/log", tag = "bench",
    request_body = LogSettingsBody,
    responses(
        (status = 200, body = LogSettings),
        (status = 400, description = "The interval is out of range", body = ApiError)))]
pub async fn put_log_settings(
    State(state): State<AppState>,
    Json(body): Json<LogSettingsBody>,
) -> Result<Json<LogSettings>, ApiError> {
    let interval = state
        .log
        .set_interval(body.interval_secs)
        .map_err(|msg| ApiError::bad_request("VALIDATION_FAILED", msg))?;
    state
        .store
        .set_setting(
            psu_core::csvlog::INTERVAL_KEY,
            &interval.as_secs_f64().to_string(),
        )
        .map_err(crate::profiles::store_error)?;
    tracing::info!(
        interval_secs = interval.as_secs_f64(),
        "CSV log interval changed"
    );
    Ok(Json(log_settings(&state.log)))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct HistoryQuery {
    /// Unix seconds, the start of the stretch.
    pub since: f64,
    /// At most this many points, longer stretches are averaged down. Default
    /// 2000, at most 20000.
    pub points: Option<usize>,
}

#[utoipa::path(
    get, path = "/api/devices/{slot}/channels/{channel}/history", tag = "bench",
    params(("slot" = String, Path,), ("channel" = String, Path,), HistoryQuery),
    responses(
        (status = 200, description = "What the CSV log holds for this channel from `since` \
            until now. Empty when it was not logging.", body = psu_core::History),
        (status = 404, description = "No such supply or channel", body = ApiError)))]
pub async fn get_history(
    State(state): State<AppState>,
    Path((slot, channel)): Path<(String, String)>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<psu_core::History>, ApiError> {
    let channel = parse_channel(&channel)?;
    if state.supervisor.snapshot().device(&slot).is_none() {
        return Err(ApiError::from_command(psu_core::CommandError::UnknownSlot).at(&slot, None));
    }
    validate_finite(query.since, "since")?;
    let points = query.points.unwrap_or(2000).clamp(1, 20_000);
    let now = std::time::SystemTime::now();
    // a window starting before the epoch or in the future just reads nothing
    let since =
        std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(query.since.clamp(0.0, 1e11));

    let dir = state.log.dir().to_path_buf();
    // a day of 2 Hz rows is some MB to parse, keep it off the async workers
    let history = tokio::task::spawn_blocking(move || {
        psu_core::read_history(&dir, &slot, channel, since, now, points)
    })
    .await
    .map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "LOG_READ_FAILED",
            e.to_string(),
        )
    })?
    .map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "LOG_READ_FAILED",
            e.to_string(),
        )
    })?;

    Ok(Json(history))
}

#[utoipa::path(
    get, path = "/api/log/files", tag = "bench",
    responses((status = 200, description = "Every CSV log file, newest day first, \
        with its rows and time span.", body = Vec<psu_core::LogFile>)))]
pub async fn get_log_files(
    State(state): State<AppState>,
) -> Result<Json<Vec<psu_core::LogFile>>, ApiError> {
    let log = Arc::clone(&state.log);
    // counting rows reads files, keep it off the async workers
    let files = tokio::task::spawn_blocking(move || log.files())
        .await
        .map_err(|e| log_error(e.to_string()))?
        .map_err(|e| log_error(e.to_string()))?;
    Ok(Json(files))
}

#[utoipa::path(
    get, path = "/api/log/files/{name}", tag = "bench",
    params(("name" = String, Path, description = "As `/api/log/files` lists it")),
    responses(
        (status = 200, description = "The CSV file, as a download", content_type = "text/csv"),
        (status = 404, description = "No such log file", body = ApiError)))]
pub async fn download_log_file(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let dir = state.log.dir().to_path_buf();
    let wanted = name.clone();
    let bytes = tokio::task::spawn_blocking(move || psu_core::read_file(&dir, &wanted))
        .await
        .map_err(|e| log_error(e.to_string()))?
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ApiError::not_found(format!("no log file `{name}`")),
            _ => log_error(e.to_string()),
        })?;
    // the name passed parse_file_name, so it is safe inside the header
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/csv; charset=utf-8".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

fn log_error(message: String) -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "LOG_READ_FAILED",
        message,
    )
}

/// Full state snapshots, pushed on every publish tick.
///
/// Snapshots rather than deltas: nine channels is a couple of kilobytes, which
/// makes reconnection stateless and removes any possibility of a client drifting
/// out of sync with the server.
async fn stream(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| push_snapshots(socket, state))
}

async fn push_snapshots(mut socket: WebSocket, state: AppState) {
    let mut updates = state.supervisor.subscribe();

    // Send immediately on connect so a new client is never staring at an empty
    // dashboard until the next tick.
    let initial = updates.borrow_and_update().clone();
    if send_snapshot(&mut socket, &initial).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            changed = updates.changed() => {
                if changed.is_err() {
                    return;
                }
                let snapshot = updates.borrow_and_update().clone();
                if send_snapshot(&mut socket, &snapshot).await.is_err() {
                    return;
                }
            }
            // Drain client frames so a close is noticed promptly rather than at
            // the next publish tick.
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    _ => {}
                }
            }
        }
    }
}

async fn send_snapshot(socket: &mut WebSocket, state: &SystemState) -> Result<(), ()> {
    let payload = serde_json::to_string(state).map_err(|e| {
        tracing::error!(error = %e, "could not serialise state");
    })?;
    socket
        .send(Message::Text(payload.into()))
        .await
        .map_err(|_| ())
}

fn parse_channel(raw: &str) -> Result<ChannelId, ApiError> {
    raw.parse::<ChannelId>().map_err(|_| {
        ApiError::not_found(format!(
            "`{raw}` is not a channel; expected CH1, CH2 or CH3"
        ))
    })
}

/// Rejects NaN and infinity before they reach a clamp comparison, where every
/// comparison against NaN is false and the limit would silently not bind.
fn validate_finite(value: f64, field: &str) -> Result<(), ApiError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "VALIDATION_FAILED",
            format!("`{field}` must be a finite number"),
        ))
    }
}

/// The generated OpenAPI description of this API.
async fn openapi_json() -> impl IntoResponse {
    use utoipa::OpenApi;
    Json(crate::openapi::ApiDoc::openapi())
}

pub async fn fallback() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "code": "NOT_FOUND",
            "message": "no such endpoint"
        })),
    )
}
