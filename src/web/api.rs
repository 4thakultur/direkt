//! JSON API (`/api/v1`). The OpenAPI document is served at
//! `/api/openapi.json`.

use super::error::{ApiJson, ApiPath, ApiQuery};
use super::{ApiError, AppState, ErrorBody, admin_only, require};
use crate::auth::accounts::{IssuedPassword, NewAccount};
use crate::domain::{Download, DownloadError, DownloadEvent, MediaType, PostState, TransferState};
use crate::engine::LiveSnapshot;
use crate::error::{AppError, ErrorKind};
use crate::media::ActivitySnapshot;
use crate::service::Preview;
use crate::settings::{
    LibrarySettings, MiscSettings, MiscUpdate, OneFichierSettings, TmdbSettings,
};
use crate::store::{ApiToken, UserChanges};
use crate::users::{Permission, Role, User};
use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{IntoParams, Modify, OpenApi, ToSchema};
use uuid::Uuid;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 500;

pub fn routes() -> Router<AppState> {
    let tokens = Router::new()
        .route("/tokens", get(list_tokens).post(create_token))
        .route("/tokens/{id}", delete(revoke_token))
        .route_layer(middleware::from_fn_with_state(
            Permission::ApiTokens,
            require,
        ));
    let settings = Router::new()
        .route(
            "/settings/onefichier",
            get(get_onefichier)
                .put(put_onefichier)
                .delete(delete_onefichier),
        )
        .route(
            "/settings/onefichier/account",
            post(sign_in_onefichier).delete(sign_out_onefichier),
        )
        .route(
            "/settings/onefichier/cdn/refresh",
            post(refresh_onefichier_cdn),
        )
        .route("/settings/misc", get(get_misc).patch(patch_misc))
        .route("/settings/library", get(get_library))
        .route(
            "/settings/tmdb",
            get(get_tmdb).put(put_tmdb).delete(delete_tmdb),
        )
        .route_layer(middleware::from_fn_with_state(
            Permission::ManageSettings,
            require,
        ));
    let users = Router::new()
        .route("/users", get(list_users).post(create_user))
        .route(
            "/users/{id}",
            get(get_user).patch(update_user).delete(delete_user),
        )
        .route("/users/{id}/reset-password", post(reset_user_password))
        .route("/users/{id}/reset-two-factor", post(reset_user_two_factor))
        .route_layer(middleware::from_fn(admin_only));
    Router::new()
        .route("/downloads", get(list_downloads).post(create_download))
        .route("/downloads/cancelled", delete(delete_cancelled_downloads))
        .route("/downloads/completed", delete(delete_completed_downloads))
        .route("/downloads/{id}", get(get_download).delete(delete_download))
        .route("/downloads/{id}/events", get(download_events))
        .route("/downloads/{id}/pause", post(pause_download))
        .route("/downloads/{id}/resume", post(resume_download))
        .route("/downloads/{id}/cancel", post(cancel_download))
        .route("/downloads/{id}/retry", post(retry_download))
        .route("/downloads/{id}/organize", post(organize_download))
        .route("/previews", post(create_preview))
        .route("/previews/{id}", put(retype_preview))
        .route("/stats", get(get_stats))
        .route("/me", get(get_me))
        .merge(tokens)
        .merge(settings)
        .merge(users)
}

type ApiResult<T> = Result<T, ApiError>;

// ---------------------------------------------------------------------------
// Schemas
// ---------------------------------------------------------------------------

/// A download and its current progress.
#[derive(Debug, Serialize, ToSchema)]
pub struct DownloadDto {
    pub id: Uuid,
    /// Submitted URL with the query string redacted.
    pub display_url: String,
    pub provider: String,
    pub state: TransferState,
    pub post_state: PostState,
    pub filename: Option<String>,
    pub total_bytes: Option<i64>,
    pub downloaded_bytes: i64,
    /// Current transfer speed; present only while downloading.
    pub bytes_per_sec: Option<u64>,
    pub retry_count: i64,
    /// When a `retrying` download will be attempted again.
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Last transfer error.
    pub error: Option<DownloadError>,
    /// Why post-processing failed, was skipped, or put the file in the
    /// fallback folder. Never affects the transfer state.
    pub post_error: Option<DownloadError>,
    /// What organizing is doing right now (extracting, copying…) and how
    /// far along it is; present only while `post_state` is `processing`.
    pub organizing: Option<ActivitySnapshot>,
    /// Location of the completed file: in the media library once organized.
    pub file_path: Option<String>,
    /// Chosen when the download was confirmed.
    pub media_type: Option<MediaType>,
    /// Title found by the metadata lookup.
    pub title: Option<String>,
    /// Release year found by the metadata lookup.
    pub year: Option<u16>,
    /// Cached artwork, served at `/artwork/{id}` (session login).
    pub artwork_id: Option<String>,
    /// The account that added it; absent once that account was deleted.
    pub owner_id: Option<i64>,
    /// That account's username.
    pub owner: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Usernames of the accounts whose downloads `actor` can see, by id.
pub(crate) async fn owner_names(
    state: &AppState,
    actor: &User,
) -> Result<HashMap<i64, String>, AppError> {
    if actor.can(Permission::ViewAllDownloads) {
        state.auth.usernames().await
    } else {
        Ok(HashMap::from([(actor.id, actor.username.clone())]))
    }
}

impl DownloadDto {
    pub fn new(
        d: Download,
        live: Option<LiveSnapshot>,
        organizing: Option<ActivitySnapshot>,
        owners: &HashMap<i64, String>,
    ) -> Self {
        let downloaded_bytes = live
            .map(|l| i64::try_from(l.downloaded_bytes).unwrap_or(i64::MAX))
            .unwrap_or(d.downloaded_bytes);
        Self {
            id: d.id,
            display_url: d.display_url,
            provider: d.provider,
            state: d.state,
            post_state: d.post_state,
            filename: d.filename,
            total_bytes: d.total_bytes,
            downloaded_bytes,
            bytes_per_sec: live.map(|l| l.bytes_per_sec),
            retry_count: d.retry_count,
            next_attempt_at: d.next_attempt_at,
            error: d.error,
            post_error: d.post_error,
            organizing,
            file_path: d.file_path,
            media_type: d.media_type,
            title: d.title,
            year: d.year,
            artwork_id: d.artwork_id,
            owner_id: d.owner_id,
            owner: d.owner_id.and_then(|id| owners.get(&id).cloned()),
            created_at: d.created_at,
            updated_at: d.updated_at,
            completed_at: d.completed_at,
        }
    }
}

/// Aggregate transfer throughput since the service started.
#[derive(Debug, Serialize, ToSchema)]
pub struct StatsDto {
    /// Bytes per second during the last second.
    pub current_bytes_per_sec: u64,
    /// Highest one-second rate since start.
    pub peak_bytes_per_sec: u64,
    /// Bytes transferred since start.
    pub total_bytes: u64,
    /// Free space in the download directory; absent until first checked.
    pub free_bytes: Option<u64>,
    /// Bytes per second for each of the last seconds (up to five minutes),
    /// oldest first.
    pub history: Vec<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DownloadList {
    pub items: Vec<DownloadDto>,
    pub limit: i64,
    pub offset: i64,
}

/// Either `url` (queue directly) or `preview_id` (queue a preview from
/// `POST /api/v1/previews`, with its lookup results and password).
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateDownload {
    /// An http or https URL.
    #[schema(example = "https://example.com/files/movie.mkv")]
    pub url: Option<String>,
    /// Password for a password-protected file (1fichier). Write-only: never
    /// returned or logged.
    pub password: Option<String>,
    /// A preview to confirm, instead of `url`. A `password` sent with it
    /// replaces the preview's.
    pub preview_id: Option<Uuid>,
    /// The download's type. With `preview_id`, defaults to the preview's.
    pub media_type: Option<MediaType>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePreview {
    /// An http or https URL.
    #[schema(example = "https://1fichier.com/?abcde12345")]
    pub url: String,
    /// Password for a password-protected file. Kept with the preview on the
    /// server and never returned.
    pub password: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RetypePreview {
    pub media_type: MediaType,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RetryDownload {
    /// New download password to use from this retry on.
    pub password: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListQuery {
    /// Comma-separated transfer states to include, e.g. `queued,downloading`.
    /// Omit for all states.
    pub state: Option<String>,
    /// Maximum number of items (1-500, default 50).
    pub limit: Option<i64>,
    /// Number of items to skip.
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateToken {
    /// A label to recognize the token by, e.g. the integration using it.
    #[schema(example = "phone shortcut")]
    pub name: String,
}

/// An account. Secrets are never returned.
#[derive(Debug, Serialize, ToSchema)]
pub struct UserDto {
    pub id: i64,
    pub username: String,
    pub role: Role,
    /// Everything the account may do: all of them for administrators.
    pub permissions: Vec<Permission>,
    /// An administrator requires two-factor authentication.
    pub require_two_factor: bool,
    pub two_factor_enabled: bool,
    /// The password is temporary: the next sign-in must replace it.
    pub must_change_password: bool,
    /// When the temporary password stops working.
    pub password_expires_at: Option<DateTime<Utc>>,
    pub disabled: bool,
    pub created_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
}

impl From<User> for UserDto {
    fn from(u: User) -> Self {
        Self {
            permissions: u.permissions(),
            id: u.id,
            username: u.username,
            role: u.role,
            require_two_factor: u.require_two_factor,
            two_factor_enabled: u.two_factor_enabled,
            must_change_password: u.must_change_password,
            password_expires_at: u.password_expires_at.filter(|_| u.must_change_password),
            disabled: u.disabled,
            created_at: u.created_at,
            last_login_at: u.last_login_at,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateUser {
    /// 1-64 characters, no spaces. Unique, ignoring case.
    #[schema(example = "alice")]
    pub username: String,
    /// Defaults to `user`.
    pub role: Option<Role>,
    /// For the `user` role. Defaults to `submit_downloads` and
    /// `premium_providers`. Ignored for administrators.
    pub permissions: Option<Vec<Permission>>,
    /// Require two-factor authentication: the first sign-in sets it up.
    #[serde(default)]
    pub require_two_factor: bool,
}

/// Fields left out keep their value.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateUser {
    pub role: Option<Role>,
    /// Replaces the granted permissions.
    pub permissions: Option<Vec<Permission>>,
    pub require_two_factor: Option<bool>,
    /// A disabled account cannot sign in, and its sessions and API tokens
    /// stop working until it is enabled again.
    pub disabled: Option<bool>,
}

/// A temporary password, shown only in this response. Give it to the
/// account's owner: their first sign-in must replace it.
#[derive(Debug, Serialize, ToSchema)]
pub struct TemporaryPassword {
    pub user: UserDto,
    pub temporary_password: String,
    pub expires_at: DateTime<Utc>,
}

impl From<IssuedPassword> for TemporaryPassword {
    fn from(i: IssuedPassword) -> Self {
        Self {
            user: i.user.into(),
            temporary_password: i.password,
            expires_at: i.expires_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedToken {
    #[serde(flatten)]
    pub token: ApiToken,
    /// The bearer token. Shown only once; store it securely.
    pub secret: String,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Submit a URL for download.
#[utoipa::path(
    post, path = "/api/v1/downloads", tag = "downloads",
    request_body = CreateDownload,
    responses(
        (status = 201, description = "Download queued", body = DownloadDto),
        (status = 400, description = "Invalid or forbidden URL", body = ErrorBody),
        (status = 401, description = "Not authenticated", body = ErrorBody),
        (status = 403, description = "The account may not add downloads, or not from this host", body = ErrorBody),
        (status = 422, description = "No provider supports the URL", body = ErrorBody),
    )
)]
async fn create_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiJson(body): ApiJson<CreateDownload>,
) -> ApiResult<impl IntoResponse> {
    let download = match (body.preview_id, body.url) {
        (Some(id), None) => {
            state
                .downloads
                .confirm(&user, id, body.media_type, body.password.as_deref())
                .await?
        }
        (None, Some(url)) => {
            state
                .downloads
                .submit(&user, &url, body.password.as_deref(), body.media_type)
                .await?
        }
        (Some(_), Some(_)) => {
            return Err(AppError::invalid("send either url or preview_id, not both").into());
        }
        (None, None) => return Err(AppError::invalid("url is required").into()),
    };
    let owners = owner_names(&state, &user).await?;
    Ok((
        StatusCode::CREATED,
        Json(DownloadDto::new(download, None, None, &owners)),
    ))
}

/// Look a link up before downloading it: provider, file name, size,
/// suggested type, and a title and artwork when found. Confirm it with
/// `POST /api/v1/downloads` and `preview_id` within an hour.
#[utoipa::path(
    post, path = "/api/v1/previews", tag = "downloads",
    request_body = CreatePreview,
    responses(
        (status = 200, body = Preview),
        (status = 400, description = "Invalid or forbidden URL", body = ErrorBody),
        (status = 403, description = "The account may not add downloads, or not from this host", body = ErrorBody),
        (status = 422, description = "No provider supports the URL", body = ErrorBody),
        (status = 502, description = "The file is gone", body = ErrorBody),
    )
)]
async fn create_preview(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiJson(body): ApiJson<CreatePreview>,
) -> ApiResult<Json<Preview>> {
    Ok(Json(
        state
            .downloads
            .preview(&user, &body.url, body.password.as_deref())
            .await?,
    ))
}

/// Change a preview's type; the title and artwork are looked up again.
#[utoipa::path(
    put, path = "/api/v1/previews/{id}", tag = "downloads",
    params(("id" = Uuid, Path, description = "Preview ID")),
    request_body = RetypePreview,
    responses(
        (status = 200, body = Preview),
        (status = 404, description = "Unknown or expired preview", body = ErrorBody),
    )
)]
async fn retype_preview(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<RetypePreview>,
) -> ApiResult<Json<Preview>> {
    Ok(Json(
        state.downloads.retype(&user, id, body.media_type).await?,
    ))
}

/// List downloads, newest first: the account's own, or everyone's with the
/// `view_all_downloads` permission.
#[utoipa::path(
    get, path = "/api/v1/downloads", tag = "downloads",
    params(ListQuery),
    responses(
        (status = 200, body = DownloadList),
        (status = 400, description = "Invalid filter", body = ErrorBody),
        (status = 401, description = "Not authenticated", body = ErrorBody),
    )
)]
async fn list_downloads(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> ApiResult<Json<DownloadList>> {
    let states = parse_states(query.state.as_deref())?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(AppError::invalid(format!("limit must be between 1 and {MAX_LIMIT}")).into());
    }
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return Err(AppError::invalid("offset must not be negative").into());
    }
    let owners = owner_names(&state, &user).await?;
    let items = state
        .downloads
        .list(&user, &states, limit, offset)
        .await?
        .into_iter()
        .map(|d| {
            let (live, organizing) = (state.downloads.live(d.id), state.downloads.organizing(d.id));
            DownloadDto::new(d, live, organizing, &owners)
        })
        .collect();
    Ok(Json(DownloadList {
        items,
        limit,
        offset,
    }))
}

pub(crate) fn parse_states(raw: Option<&str>) -> Result<Vec<TransferState>, AppError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(|s| {
            TransferState::parse(s.trim())
                .ok_or_else(|| AppError::invalid(format!("unknown state '{}'", s.trim())))
        })
        .collect()
}

/// Get one download.
#[utoipa::path(
    get, path = "/api/v1/downloads/{id}", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    responses(
        (status = 200, body = DownloadDto),
        (status = 404, body = ErrorBody),
    )
)]
async fn get_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<DownloadDto>> {
    let download = state.downloads.get(&user, id).await?;
    let owners = owner_names(&state, &user).await?;
    Ok(Json(DownloadDto::new(
        download,
        state.downloads.live(id),
        state.downloads.organizing(id),
        &owners,
    )))
}

/// A download after an action, as the account sees it.
async fn acted(state: &AppState, user: &User, download: Download) -> ApiResult<Json<DownloadDto>> {
    let owners = owner_names(state, user).await?;
    Ok(Json(DownloadDto::new(download, None, None, &owners)))
}

/// Event history of a download, oldest first.
#[utoipa::path(
    get, path = "/api/v1/downloads/{id}/events", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    responses(
        (status = 200, body = Vec<DownloadEvent>),
        (status = 404, body = ErrorBody),
    )
)]
async fn download_events(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<Vec<DownloadEvent>>> {
    Ok(Json(state.downloads.events(&user, id).await?))
}

/// Transfer throughput and free disk space.
#[utoipa::path(
    get, path = "/api/v1/stats", tag = "downloads",
    responses(
        (status = 200, body = StatsDto),
        (status = 401, description = "Not authenticated", body = ErrorBody),
    )
)]
async fn get_stats(State(state): State<AppState>) -> Json<StatsDto> {
    let t = state.downloads.throughput();
    Json(StatsDto {
        current_bytes_per_sec: t.current,
        peak_bytes_per_sec: t.peak,
        total_bytes: t.total,
        free_bytes: t.free_bytes,
        history: t.samples,
    })
}

/// Pause a queued, retrying, or running download. Partial data is kept.
#[utoipa::path(
    post, path = "/api/v1/downloads/{id}/pause", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    responses(
        (status = 200, body = DownloadDto),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Not pausable in its current state", body = ErrorBody),
    )
)]
async fn pause_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<DownloadDto>> {
    let download = state.downloads.pause(&user, id).await?;
    acted(&state, &user, download).await
}

/// Resume a paused download.
#[utoipa::path(
    post, path = "/api/v1/downloads/{id}/resume", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    responses(
        (status = 200, body = DownloadDto),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Not paused", body = ErrorBody),
    )
)]
async fn resume_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<DownloadDto>> {
    let download = state.downloads.resume(&user, id).await?;
    acted(&state, &user, download).await
}

/// Cancel a download that has not completed and delete its partial data.
#[utoipa::path(
    post, path = "/api/v1/downloads/{id}/cancel", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    responses(
        (status = 200, body = DownloadDto),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Already completed or failed", body = ErrorBody),
    )
)]
async fn cancel_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<DownloadDto>> {
    let download = state.downloads.cancel(&user, id).await?;
    acted(&state, &user, download).await
}

#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeleteQuery {
    /// Also delete a completed download's file from disk. Without it the file
    /// stays and only the entry is removed.
    #[serde(default)]
    pub delete_file: bool,
}

/// Delete a cancelled or completed download and its event history.
#[utoipa::path(
    delete, path = "/api/v1/downloads/{id}", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID"), DeleteQuery),
    responses(
        (status = 204, description = "Deleted"),
        (status = 403, description = "Someone else's download, or deleting files is not allowed", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Not cancelled or completed, or being organized", body = ErrorBody),
        (status = 500, description = "The file could not be deleted; the download is kept", body = ErrorBody),
    )
)]
async fn delete_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(query): ApiQuery<DeleteQuery>,
) -> ApiResult<StatusCode> {
    state.downloads.delete(&user, id, query.delete_file).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, ToSchema)]
struct Deleted {
    deleted: usize,
}

/// Delete every cancelled download the account manages, and its event
/// history.
#[utoipa::path(
    delete, path = "/api/v1/downloads/cancelled", tag = "downloads",
    responses((status = 200, body = Deleted))
)]
async fn delete_cancelled_downloads(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Deleted>> {
    let deleted = state
        .downloads
        .delete_all(&user, TransferState::Cancelled)
        .await?;
    Ok(Json(Deleted { deleted }))
}

/// Remove every completed download the account manages from the list.
/// Files stay on disk.
#[utoipa::path(
    delete, path = "/api/v1/downloads/completed", tag = "downloads",
    responses((status = 200, body = Deleted))
)]
async fn delete_completed_downloads(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Deleted>> {
    let deleted = state
        .downloads
        .delete_all(&user, TransferState::Completed)
        .await?;
    Ok(Json(Deleted { deleted }))
}

/// Re-queue a failed, blocked, or cancelled download. The optional body sets
/// a new download password first (e.g. after "password required").
#[utoipa::path(
    post, path = "/api/v1/downloads/{id}/retry", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    request_body(content = Option<RetryDownload>, description = "Optional"),
    responses(
        (status = 200, body = DownloadDto),
        (status = 400, body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Not retryable in its current state", body = ErrorBody),
    )
)]
async fn retry_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
    body: axum::body::Bytes,
) -> ApiResult<Json<DownloadDto>> {
    let body: RetryDownload = if body.iter().all(u8::is_ascii_whitespace) {
        RetryDownload::default()
    } else {
        serde_json::from_slice::<Option<RetryDownload>>(&body)
            .map_err(|e| AppError::invalid(format!("invalid JSON body: {e}")))?
            .unwrap_or_default()
    };
    let download = state
        .downloads
        .retry(&user, id, body.password.as_deref())
        .await?;
    acted(&state, &user, download).await
}

/// Organize a completed download again, after organizing failed or was
/// skipped (for example before a library folder was set).
#[utoipa::path(
    post, path = "/api/v1/downloads/{id}/organize", tag = "downloads",
    params(("id" = Uuid, Path, description = "Download ID")),
    responses(
        (status = 200, description = "Waiting to be organized", body = DownloadDto),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Not completed, or already organized or waiting", body = ErrorBody),
    )
)]
async fn organize_download(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<DownloadDto>> {
    let download = state.downloads.organize(&user, id).await?;
    acted(&state, &user, download).await
}

/// List the account's API tokens (secrets are never returned). Needs the
/// `api_tokens` permission.
#[utoipa::path(
    get, path = "/api/v1/tokens", tag = "tokens",
    responses(
        (status = 200, body = Vec<ApiToken>),
        (status = 403, description = "The account may not use API tokens", body = ErrorBody),
    )
)]
async fn list_tokens(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Vec<ApiToken>>> {
    Ok(Json(state.auth.list_api_tokens(&user).await?))
}

/// Create an API token for the account; it acts with the account's
/// permissions. The secret is in the response only.
#[utoipa::path(
    post, path = "/api/v1/tokens", tag = "tokens",
    request_body = CreateToken,
    responses(
        (status = 201, body = CreatedToken),
        (status = 400, body = ErrorBody),
    )
)]
async fn create_token(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiJson(body): ApiJson<CreateToken>,
) -> ApiResult<impl IntoResponse> {
    let (token, secret) = state.auth.create_api_token(&user, &body.name).await?;
    Ok((StatusCode::CREATED, Json(CreatedToken { token, secret })))
}

/// Revoke one of the account's API tokens.
#[utoipa::path(
    delete, path = "/api/v1/tokens/{id}", tag = "tokens",
    params(("id" = Uuid, Path, description = "Token ID")),
    responses(
        (status = 204, description = "Revoked"),
        (status = 404, body = ErrorBody),
    )
)]
async fn revoke_token(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<StatusCode> {
    state.auth.revoke_api_token(&user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The signed-in account and its permissions.
#[utoipa::path(
    get, path = "/api/v1/me", tag = "users",
    responses((status = 200, body = UserDto))
)]
async fn get_me(Extension(user): Extension<User>) -> Json<UserDto> {
    Json(user.into())
}

/// List every account. Administrators only.
#[utoipa::path(
    get, path = "/api/v1/users", tag = "users",
    responses(
        (status = 200, body = Vec<UserDto>),
        (status = 403, description = "Not an administrator", body = ErrorBody),
    )
)]
async fn list_users(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Vec<UserDto>>> {
    let users = state.auth.list_users(&user).await?;
    Ok(Json(users.into_iter().map(UserDto::from).collect()))
}

/// Create an account. Direkt generates a temporary password, returned only
/// here, that expires after 72 hours. The first sign-in must replace it with
/// a strong password, then set up two-factor authentication if required.
/// Administrators only.
#[utoipa::path(
    post, path = "/api/v1/users", tag = "users",
    request_body = CreateUser,
    responses(
        (status = 201, body = TemporaryPassword),
        (status = 400, description = "Invalid username", body = ErrorBody),
        (status = 403, description = "Not an administrator", body = ErrorBody),
        (status = 409, description = "The username is taken", body = ErrorBody),
    )
)]
async fn create_user(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiJson(body): ApiJson<CreateUser>,
) -> ApiResult<impl IntoResponse> {
    let issued = state
        .auth
        .create_user(
            &user,
            NewAccount {
                username: body.username,
                role: body.role.unwrap_or(Role::User),
                permissions: body
                    .permissions
                    .unwrap_or_else(|| Permission::DEFAULT.to_vec()),
                require_two_factor: body.require_two_factor,
            },
        )
        .await?;
    Ok((StatusCode::CREATED, Json(TemporaryPassword::from(issued))))
}

/// Get one account. Administrators only.
#[utoipa::path(
    get, path = "/api/v1/users/{id}", tag = "users",
    params(("id" = i64, Path, description = "Account ID")),
    responses(
        (status = 200, body = UserDto),
        (status = 403, description = "Not an administrator", body = ErrorBody),
        (status = 404, body = ErrorBody),
    )
)]
async fn get_user(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<i64>,
) -> ApiResult<Json<UserDto>> {
    Ok(Json(state.auth.get_user(&user, id).await?.into()))
}

/// Change an account's role, permissions, two-factor requirement, or
/// whether it is disabled. Takes effect on its next request. Administrators
/// cannot demote or disable themselves, and one enabled administrator must
/// remain. Administrators only.
#[utoipa::path(
    patch, path = "/api/v1/users/{id}", tag = "users",
    params(("id" = i64, Path, description = "Account ID")),
    request_body = UpdateUser,
    responses(
        (status = 200, body = UserDto),
        (status = 403, description = "Not an administrator", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Would demote or disable yourself, or leave no administrator", body = ErrorBody),
    )
)]
async fn update_user(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<i64>,
    ApiJson(body): ApiJson<UpdateUser>,
) -> ApiResult<Json<UserDto>> {
    let changes = UserChanges {
        role: body.role,
        permissions: body.permissions,
        require_two_factor: body.require_two_factor,
        disabled: body.disabled,
    };
    Ok(Json(
        state.auth.update_user(&user, id, changes).await?.into(),
    ))
}

/// Delete an account, its sessions and API tokens. Its downloads stay,
/// without an owner. Administrators only, and not their own account.
#[utoipa::path(
    delete, path = "/api/v1/users/{id}", tag = "users",
    params(("id" = i64, Path, description = "Account ID")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 403, description = "Not an administrator", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Your own account, or the last administrator", body = ErrorBody),
    )
)]
async fn delete_user(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<i64>,
) -> ApiResult<StatusCode> {
    state.auth.delete_user(&user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Give an account a new temporary password, for a forgotten password. Its
/// sessions end. Administrators only, and not for their own account.
#[utoipa::path(
    post, path = "/api/v1/users/{id}/reset-password", tag = "users",
    params(("id" = i64, Path, description = "Account ID")),
    responses(
        (status = 200, body = TemporaryPassword),
        (status = 403, description = "Not an administrator", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Your own account", body = ErrorBody),
    )
)]
async fn reset_user_password(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<i64>,
) -> ApiResult<Json<TemporaryPassword>> {
    Ok(Json(
        state.auth.reset_user_password(&user, id).await?.into(),
    ))
}

/// Turn off an account's two-factor authentication, for a lost phone. If it
/// is required, the next sign-in sets it up again. Administrators only.
#[utoipa::path(
    post, path = "/api/v1/users/{id}/reset-two-factor", tag = "users",
    params(("id" = i64, Path, description = "Account ID")),
    responses(
        (status = 200, body = UserDto),
        (status = 403, description = "Not an administrator", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Already off, or your own account", body = ErrorBody),
    )
)]
async fn reset_user_two_factor(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    ApiPath(id): ApiPath<i64>,
) -> ApiResult<Json<UserDto>> {
    Ok(Json(
        state.auth.reset_user_two_factor(&user, id).await?.into(),
    ))
}

/// 1fichier settings. The API key itself is never returned, only a mask.
#[utoipa::path(
    get, path = "/api/v1/settings/onefichier", tag = "settings",
    responses((status = 200, body = OneFichierSettings))
)]
async fn get_onefichier(State(state): State<AppState>) -> Json<OneFichierSettings> {
    Json(state.settings.onefichier())
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetOneFichierKey {
    /// Premium API key from 1fichier.com (My account → Settings).
    #[schema(example = "YOUR_1FICHIER_API_KEY")]
    pub api_key: String,
}

/// Set the 1fichier API key. It applies to the next download attempt.
#[utoipa::path(
    put, path = "/api/v1/settings/onefichier", tag = "settings",
    request_body = SetOneFichierKey,
    responses(
        (status = 200, body = OneFichierSettings),
        (status = 400, description = "Not a valid API key", body = ErrorBody),
        (status = 409, description = "Set by environment variable", body = ErrorBody),
    )
)]
async fn put_onefichier(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<SetOneFichierKey>,
) -> ApiResult<Json<OneFichierSettings>> {
    Ok(Json(
        state.settings.set_onefichier_key(&body.api_key).await?,
    ))
}

/// Remove the stored 1fichier API key.
#[utoipa::path(
    delete, path = "/api/v1/settings/onefichier", tag = "settings",
    responses(
        (status = 200, body = OneFichierSettings),
        (status = 409, description = "Set by environment variable", body = ErrorBody),
    )
)]
async fn delete_onefichier(State(state): State<AppState>) -> ApiResult<Json<OneFichierSettings>> {
    Ok(Json(state.settings.clear_onefichier_key().await?))
}

/// Miscellaneous settings: speed unit, speed limit, simultaneous downloads,
/// and the web UI's download confirmation.
#[utoipa::path(
    get, path = "/api/v1/settings/misc", tag = "settings",
    responses((status = 200, body = MiscSettings))
)]
async fn get_misc(State(state): State<AppState>) -> Json<MiscSettings> {
    Json(state.settings.misc())
}

/// Change miscellaneous settings. Fields left out keep their value; changes
/// apply to running downloads immediately.
#[utoipa::path(
    patch, path = "/api/v1/settings/misc", tag = "settings",
    request_body = MiscUpdate,
    responses(
        (status = 200, body = MiscSettings),
        (status = 400, description = "A value is out of range", body = ErrorBody),
    )
)]
async fn patch_misc(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<MiscUpdate>,
) -> ApiResult<Json<MiscSettings>> {
    Ok(Json(state.settings.update_misc(body).await?))
}

/// Media library folders that completed movies and episodes are organized
/// into. Read-only: they are set with environment variables at launch.
#[utoipa::path(
    get, path = "/api/v1/settings/library", tag = "settings",
    responses((status = 200, body = LibrarySettings))
)]
async fn get_library(State(state): State<AppState>) -> Json<LibrarySettings> {
    Json(state.settings.library())
}

/// TMDB settings (artwork lookup). The key itself is never returned.
#[utoipa::path(
    get, path = "/api/v1/settings/tmdb", tag = "settings",
    responses((status = 200, body = TmdbSettings))
)]
async fn get_tmdb(State(state): State<AppState>) -> Json<TmdbSettings> {
    Json(state.settings.tmdb())
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetTmdbKey {
    /// TMDB API key (32 hex digits) or API read access token, from
    /// themoviedb.org (Settings → API).
    #[schema(example = "YOUR_TMDB_KEY")]
    pub api_key: String,
}

/// Set the TMDB key. Artwork lookups use it immediately, and names that found
/// nothing without it are looked up again.
#[utoipa::path(
    put, path = "/api/v1/settings/tmdb", tag = "settings",
    request_body = SetTmdbKey,
    responses(
        (status = 200, body = TmdbSettings),
        (status = 400, description = "Not a valid TMDB key", body = ErrorBody),
        (status = 409, description = "Set by environment variable", body = ErrorBody),
    )
)]
async fn put_tmdb(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<SetTmdbKey>,
) -> ApiResult<Json<TmdbSettings>> {
    Ok(Json(state.settings.set_tmdb_key(&body.api_key).await?))
}

/// Remove the stored TMDB key. Cached artwork stays.
#[utoipa::path(
    delete, path = "/api/v1/settings/tmdb", tag = "settings",
    responses(
        (status = 200, body = TmdbSettings),
        (status = 409, description = "Set by environment variable", body = ErrorBody),
    )
)]
async fn delete_tmdb(State(state): State<AppState>) -> ApiResult<Json<TmdbSettings>> {
    Ok(Json(state.settings.clear_tmdb_key().await?))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OneFichierSignIn {
    /// Email address of the 1fichier account.
    #[schema(example = "you@example.com")]
    pub email: String,
    /// Account password. Send `************************` to reuse the stored
    /// password of the same account.
    pub password: String,
    /// Two-factor code (6 digits), for accounts that use 2FA. Can be sent with
    /// the first request, or in a second request after
    /// `two_factor_required` was returned.
    pub code: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OneFichierSignInResult {
    /// The sign-in is waiting for a two-factor code: repeat the request with
    /// `code` within 10 minutes.
    pub two_factor_required: bool,
    pub settings: OneFichierSettings,
}

/// Sign in to 1fichier with email and password. Downloads then use the
/// account instead of the API key. The password is stored so Direkt can sign
/// in again when the session ends; it is never returned.
#[utoipa::path(
    post, path = "/api/v1/settings/onefichier/account", tag = "settings",
    request_body = OneFichierSignIn,
    responses(
        (status = 200, body = OneFichierSignInResult),
        (status = 400, description = "Missing or malformed input", body = ErrorBody),
        (status = 422, description = "1fichier rejected the credentials or code", body = ErrorBody),
        (status = 503, description = "1fichier is rate limiting sign-ins", body = ErrorBody),
    )
)]
async fn sign_in_onefichier(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<OneFichierSignIn>,
) -> ApiResult<Json<OneFichierSignInResult>> {
    let two_factor_required = state
        .settings
        .sign_in_onefichier(&body.email, &body.password, body.code.as_deref())
        .await?;
    Ok(Json(OneFichierSignInResult {
        two_factor_required,
        settings: state.settings.onefichier(),
    }))
}

/// Read the 1fichier CDN credit balance again, from the signed-in account or
/// with the API key. Allowed once every 5 minutes (1fichier's limit).
#[utoipa::path(
    post, path = "/api/v1/settings/onefichier/cdn/refresh", tag = "settings",
    responses(
        (status = 200, body = OneFichierSettings),
        (status = 409, description = "Neither signed in nor an API key configured", body = ErrorBody),
        (status = 429, description = "Checked less than 5 minutes ago", body = ErrorBody),
        (status = 503, description = "1fichier refused the request (e.g. flood protection)", body = ErrorBody),
    )
)]
async fn refresh_onefichier_cdn(
    State(state): State<AppState>,
) -> ApiResult<Json<OneFichierSettings>> {
    Ok(Json(state.settings.refresh_onefichier_cdn().await?))
}

/// Sign out of 1fichier and forget the stored email, password and session.
#[utoipa::path(
    delete, path = "/api/v1/settings/onefichier/account", tag = "settings",
    responses((status = 200, body = OneFichierSettings))
)]
async fn sign_out_onefichier(State(state): State<AppState>) -> ApiResult<Json<OneFichierSettings>> {
    Ok(Json(state.settings.sign_out_onefichier().await?))
}

// ---------------------------------------------------------------------------
// OpenAPI
// ---------------------------------------------------------------------------

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Direkt API",
        description = "Submit and manage downloads. Authenticate with an API token \
            (`Authorization: Bearer dkt_...`), created in the web UI under Settings. \
            A token acts as the account that created it, with its permissions; \
            a request the account is not allowed to make gets `403 forbidden`. \
            Errors use the body `{\"error\": {\"kind\": ..., \"message\": ...}}`."
    ),
    paths(
        create_download, create_preview, retype_preview, list_downloads, get_download, download_events,
        pause_download, resume_download, cancel_download, retry_download, organize_download,
        delete_download, delete_cancelled_downloads, delete_completed_downloads, get_stats,
        list_tokens, create_token, revoke_token,
        get_me, list_users, create_user, get_user, update_user, delete_user,
        reset_user_password, reset_user_two_factor,
        get_onefichier, put_onefichier, delete_onefichier,
        sign_in_onefichier, sign_out_onefichier, refresh_onefichier_cdn,
        get_tmdb, put_tmdb, delete_tmdb, get_misc, patch_misc, get_library,
    ),
    components(schemas(ErrorBody, ErrorKind)),
    modifiers(&SecuritySchemes),
    security(("bearer" = []), ("session" = [])),
    tags(
        (name = "downloads", description = "Download queue"),
        (name = "tokens", description = "The account's API tokens (`api_tokens` permission)"),
        (name = "users", description = "Accounts (administrators only, except `/me`)"),
        (name = "settings", description = "Runtime settings (`manage_settings` permission)"),
    )
)]
pub struct ApiDoc;

struct SecuritySchemes;

impl Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build()),
        );
        components.add_security_scheme(
            "session",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(super::SESSION_COOKIE))),
        );
    }
}

pub async fn openapi_json() -> impl IntoResponse {
    match ApiDoc::openapi().to_json() {
        Ok(json) => (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            json,
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "failed to serialize OpenAPI document");
            ApiError::from(AppError::new(
                ErrorKind::Internal,
                "OpenAPI document unavailable",
            ))
            .into_response()
        }
    }
}
