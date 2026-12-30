use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use dashmap::DashMap;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tower_http::cors::{Any, CorsLayer};

use crate::error::CoreError;
use crate::export::build_account_export_zip;
use crate::ids::{now_epoch_ms, EntityId16, InviteToken, QrToken6, UserId};
use crate::media::{normalize_photo_webp, prepare_ai_jpeg};
use crate::pdf::{generate_labels_pdf, template_geometry, PdfLabelItem};
use crate::traits::{AppServices, MediaFetch};
use crate::types::{
    validate_description_text, validate_single_line_text, AuthIdentity, AuthMethod, AuthSession,
    BridgeWsQuery, Capabilities, ClaimStickerCmd, CreateContainerCmd, CreateObjectCmd,
    CreateTagCmd, LabelLayout, LabelPdfRequest, LabelSizeMm, MediaUploadReceipt, PdfMode,
    PlanTier, PrintDispatchCmd, ReplaceContainerCmd, ReplaceObjectCmd, ReplaceTagCmd,
    TagPromptItem, TargetType, WorkspaceRole,
};

const QR_RATE_LIMIT_PER_MIN: u32 = 60;
const AUTH_RATE_LIMIT_PER_MIN: u32 = 30;
const AI_RATE_LIMIT_PER_MIN: u32 = 30;

#[derive(Clone)]
struct AppState {
    services: AppServices,
    limiter: Arc<RateLimiter>,
}

struct WindowBucket {
    window_start: Instant,
    count: u32,
}

struct RateLimiter {
    buckets: DashMap<String, WindowBucket>,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            buckets: DashMap::new(),
        }
    }

    fn check(&self, key: String, max_per_min: u32) -> Result<(), CoreError> {
        let now = Instant::now();
        let window = Duration::from_secs(60);

        // Bound memory by pruning expired entries when table grows.
        if self.buckets.len() > 4096 {
            self.buckets
                .retain(|_, v| now.duration_since(v.window_start) < window);
        }

        let mut entry = self.buckets.entry(key).or_insert_with(|| WindowBucket {
            window_start: now,
            count: 0,
        });

        let elapsed = now.duration_since(entry.window_start);
        if elapsed >= window {
            entry.window_start = now;
            entry.count = 1;
            return Ok(());
        }

        if entry.count >= max_per_min {
            let remaining = window
                .checked_sub(elapsed)
                .map(|d| d.as_secs().max(1))
                .unwrap_or(1);
            return Err(CoreError::rate_limited(
                remaining,
                "Too many requests; please retry shortly",
            ));
        }

        entry.count += 1;
        Ok(())
    }
}

/// Custom JSON extractor returning canonical `CoreError` JSON envelopes on parse errors.
struct ApiJson<T>(T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = CoreError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(val)) => Ok(Self(val)),
            Err(JsonRejection::JsonDataError(e)) => {
                Err(CoreError::validation(format!("Invalid JSON payload: {}", e)))
            }
            Err(JsonRejection::JsonSyntaxError(e)) => {
                Err(CoreError::invalid_request(format!("Malformed JSON: {}", e)))
            }
            Err(JsonRejection::MissingJsonContentType(_)) => Err(CoreError::invalid_request(
                "Missing Content-Type: application/json header",
            )),
            Err(e) => Err(CoreError::invalid_request(format!(
                "Invalid request body: {}",
                e
            ))),
        }
    }
}

/// Builds the core `GET`/`POST`-only Axum router from `AppServices`.
pub fn build_router(services: AppServices) -> Router {
    let has_invites = services.workspace_invites.is_some();
    let has_ai = services.vision_ai.is_some();
    let has_bridge = services.print_bridge.is_some();
    let auth_methods = services.auth.supported_methods();
    let has_password_auth = auth_methods.contains(&AuthMethod::Password);
    let has_google_auth = auth_methods.contains(&AuthMethod::Google);

    let state = AppState {
        services,
        limiter: Arc::new(RateLimiter::new()),
    };

    let mut router = Router::new()
        // Public health
        .route("/v1/health", get(health_handler))
        // Auth refresh & logout
        .route("/v1/auth/refresh", post(auth_refresh_handler))
        .route("/v1/auth/logout", post(auth_logout_handler))
        // Core & Sync
        .route("/v1/me", get(me_handler))
        .route("/v1/sync", get(sync_handler))
        // Containers
        .route("/v1/workspaces/{wsId}/containers", post(create_container_handler))
        .route(
            "/v1/workspaces/{wsId}/containers/{id}/update",
            post(update_container_handler),
        )
        .route(
            "/v1/workspaces/{wsId}/containers/{id}/delete",
            post(delete_container_handler),
        )
        // Objects
        .route("/v1/workspaces/{wsId}/objects", post(create_object_handler))
        .route(
            "/v1/workspaces/{wsId}/objects/{id}/update",
            post(update_object_handler),
        )
        .route(
            "/v1/workspaces/{wsId}/objects/{id}/delete",
            post(delete_object_handler),
        )
        // Tags
        .route("/v1/workspaces/{wsId}/tags", post(create_tag_handler))
        .route(
            "/v1/workspaces/{wsId}/tags/{id}/update",
            post(update_tag_handler),
        )
        .route(
            "/v1/workspaces/{wsId}/tags/{id}/delete",
            post(delete_tag_handler),
        )
        // QR & Claimable Stickers
        .route("/v1/qr/{qrToken}", get(lookup_qr_handler))
        .route(
            "/v1/workspaces/{wsId}/stickers/claim",
            post(claim_sticker_handler),
        )
        // Media (chunk-guarded against 10 MiB limit inside handler for canonical JSON 413)
        .route(
            "/v1/workspaces/{wsId}/media/{itemId}",
            post(upload_media_handler).get(get_media_handler),
        )
        // Vector PDF Labels
        .route("/v1/workspaces/{wsId}/labels/pdf", post(labels_pdf_handler))
        // Account Management & GDPR Export / Delete
        .route("/v1/account/update", post(account_update_handler))
        .route("/v1/account/export", get(account_export_handler))
        .route("/v1/account/delete", post(account_delete_handler));

    if has_password_auth {
        router = router
            .route("/v1/auth/register", post(auth_register_handler))
            .route("/v1/auth/login", post(auth_login_handler));
    }

    if has_google_auth {
        router = router.route("/v1/auth/google", post(auth_google_handler));
    }

    if has_invites {
        router = router
            .route("/v1/workspaces", post(create_workspace_handler))
            .route(
                "/v1/workspaces/{wsId}/invites",
                post(create_invite_handler),
            )
            .route("/v1/invites/{inviteToken}/accept", post(accept_invite_handler))
            .route(
                "/v1/workspaces/{wsId}/members/{targetUid}/remove",
                post(remove_member_handler),
            );
    }

    if has_ai {
        router = router.route("/v1/workspaces/{wsId}/ai/describe", post(ai_describe_handler));
    }

    if has_bridge {
        router = router
            .route("/v1/bridge/ws", get(bridge_ws_handler))
            .route(
                "/v1/workspaces/{wsId}/bridge/pair",
                post(bridge_pair_handler),
            )
            .route("/v1/workspaces/{wsId}/print", post(bridge_print_handler));
    }

    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_origin(Any)
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("x-bridge-secret"),
        ])
        .expose_headers([
            HeaderName::from_static("x-qrstorage-batch-id"),
            header::RETRY_AFTER,
            header::ETAG,
            header::CONTENT_DISPOSITION,
        ]);

    router
        .fallback(fallback_not_found)
        .method_not_allowed_fallback(method_not_allowed_handler)
        .layer(DefaultBodyLimit::disable())
        .layer(cors)
        .with_state(state)
}

async fn fallback_not_found() -> CoreError {
    CoreError::NotFound
}

async fn method_not_allowed_handler() -> CoreError {
    CoreError::invalid_request("HTTP method not allowed; only GET and POST are supported")
}

// ============================================================================
// Auth & Request Helpers
// ============================================================================

fn extract_client_ip(headers: &HeaderMap, connect_info: Option<ConnectInfo<SocketAddr>>) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff.split(',').next() {
            let trimmed = first.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let trimmed = real_ip.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    connect_info
        .map(|ConnectInfo(addr)| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

async fn authenticate_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<AuthIdentity, CoreError> {
    state.services.auth.authenticate(headers).await
}

#[derive(Debug, Clone, Copy)]
enum MinRole {
    Viewer,
    Editor,
    Owner,
}

async fn require_workspace_role(
    state: &AppState,
    ws_id: &EntityId16,
    uid: &UserId,
    min: MinRole,
) -> Result<WorkspaceRole, CoreError> {
    let role = state
        .services
        .store
        .get_member_role(ws_id, uid)
        .await?
        .ok_or(CoreError::NotFound)?;

    let allowed = match min {
        MinRole::Viewer => true,
        MinRole::Editor => role.can_edit(),
        MinRole::Owner => role.is_owner(),
    };

    if !allowed {
        return Err(CoreError::forbidden(
            "Insufficient workspace role for this action",
        ));
    }

    Ok(role)
}

fn parse_entity_id(raw: &str, field: &str) -> Result<EntityId16, CoreError> {
    EntityId16::new(raw)
        .map_err(|_| CoreError::validation(format!("Invalid {} '{}'", field, raw)))
}

async fn read_multipart_file_field(
    mut multipart: Multipart,
    max_bytes: usize,
) -> Result<Bytes, CoreError> {
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| CoreError::invalid_request(format!("Invalid multipart payload: {}", e)))?
    {
        if field.name() == Some("file") {
            let mut buf = Vec::new();
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| CoreError::invalid_request(format!("Multipart read error: {}", e)))?
            {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(CoreError::PayloadTooLarge {
                        max_bytes,
                        actual_bytes: Some(buf.len().saturating_add(chunk.len())),
                    });
                }
                buf.extend_from_slice(&chunk);
            }
            return Ok(Bytes::from(buf));
        }
    }
    Err(CoreError::invalid_request(
        "Missing multipart form field 'file'",
    ))
}

// ============================================================================
// Health & Auth Handlers
// ============================================================================

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: &'static str,
    version: String,
    server_time: u64,
    capabilities: Capabilities,
}

async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: state.services.config.version.clone(),
        server_time: now_epoch_ms(),
        capabilities: state.services.capabilities(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterRequest {
    email: String,
    password: String,
    #[serde(default)]
    display_name: Option<String>,
}

async fn auth_register_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<RegisterRequest>,
) -> Result<impl IntoResponse, CoreError> {
    let ip = extract_client_ip(&headers, None);
    state
        .limiter
        .check(format!("auth:reg:{}", ip), AUTH_RATE_LIMIT_PER_MIN)?;

    let email = validate_single_line_text("email", &req.email, 3, 254)?;
    if !email.contains('@') {
        return Err(CoreError::validation("Invalid email address"));
    }
    if req.password.chars().count() < 8 {
        return Err(CoreError::validation(
            "Password must be at least 8 characters",
        ));
    }
    let display_name = match req.display_name {
        Some(dn) => Some(validate_single_line_text("displayName", &dn, 1, 80)?),
        None => None,
    };

    let pair = state
        .services
        .auth
        .register_password(&email, &req.password, display_name.as_deref())
        .await?;
    let user = state
        .services
        .store
        .ensure_user_and_default_workspace(&pair.identity)
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(AuthSession {
            access_token: pair.access_token,
            refresh_token: pair.refresh_token,
            expires_at: pair.expires_at,
            user,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginRequest {
    email: String,
    password: String,
}

async fn auth_login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<LoginRequest>,
) -> Result<Json<AuthSession>, CoreError> {
    let ip = extract_client_ip(&headers, None);
    state
        .limiter
        .check(format!("auth:login:{}", ip), AUTH_RATE_LIMIT_PER_MIN)?;

    let email = validate_single_line_text("email", &req.email, 3, 254)?;
    let pair = state
        .services
        .auth
        .login_password(&email, &req.password)
        .await?;
    let user = state
        .services
        .store
        .ensure_user_and_default_workspace(&pair.identity)
        .await?;

    Ok(Json(AuthSession {
        access_token: pair.access_token,
        refresh_token: pair.refresh_token,
        expires_at: pair.expires_at,
        user,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleLoginRequest {
    google_id_token: String,
}

async fn auth_google_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<GoogleLoginRequest>,
) -> Result<Json<AuthSession>, CoreError> {
    let ip = extract_client_ip(&headers, None);
    state
        .limiter
        .check(format!("auth:google:{}", ip), AUTH_RATE_LIMIT_PER_MIN)?;

    if req.google_id_token.trim().is_empty() {
        return Err(CoreError::validation("googleIdToken must not be empty"));
    }

    let pair = state
        .services
        .auth
        .login_google(req.google_id_token.trim())
        .await?;
    let user = state
        .services
        .store
        .ensure_user_and_default_workspace(&pair.identity)
        .await?;

    Ok(Json(AuthSession {
        access_token: pair.access_token,
        refresh_token: pair.refresh_token,
        expires_at: pair.expires_at,
        user,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshRequest {
    refresh_token: String,
}

async fn auth_refresh_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<RefreshRequest>,
) -> Result<Json<AuthSession>, CoreError> {
    let ip = extract_client_ip(&headers, None);
    state
        .limiter
        .check(format!("auth:refresh:{}", ip), AUTH_RATE_LIMIT_PER_MIN)?;

    if req.refresh_token.trim().is_empty() {
        return Err(CoreError::validation("refreshToken must not be empty"));
    }

    let pair = state
        .services
        .auth
        .refresh_session(req.refresh_token.trim())
        .await?;
    let user = state
        .services
        .store
        .ensure_user_and_default_workspace(&pair.identity)
        .await?;

    Ok(Json(AuthSession {
        access_token: pair.access_token,
        refresh_token: pair.refresh_token,
        expires_at: pair.expires_at,
        user,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogoutRequest {
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogoutResponse {
    logged_out: bool,
}

async fn auth_logout_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<LogoutRequest>,
) -> Result<Json<LogoutResponse>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    state
        .services
        .auth
        .logout(&identity.uid, req.refresh_token.as_deref())
        .await?;
    Ok(Json(LogoutResponse { logged_out: true }))
}

// ============================================================================
// Me & Sync Handlers
// ============================================================================

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MeResponse {
    user: crate::types::UserProfile,
    workspaces: Vec<crate::types::WorkspaceSummary>,
    capabilities: Capabilities,
}

async fn me_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<MeResponse>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let user = state
        .services
        .store
        .ensure_user_and_default_workspace(&identity)
        .await?;
    let workspaces = state
        .services
        .store
        .list_user_workspaces(&identity.uid)
        .await?;
    Ok(Json(MeResponse {
        user,
        workspaces,
        capabilities: state.services.capabilities(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncQuery {
    workspace_id: String,
    #[serde(default)]
    since: Option<u64>,
    #[serde(default)]
    limit: Option<u32>,
}

async fn sync_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SyncQuery>,
) -> Result<Json<crate::types::SyncPage>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&query.workspace_id, "workspaceId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Viewer).await?;

    let since = query.since.unwrap_or(0);
    let limit = query.limit.unwrap_or(500);
    if limit == 0 || limit > 1000 {
        return Err(CoreError::validation("Query param 'limit' must be 1..=1000"));
    }

    let page = state.services.store.sync_since(&ws_id, since, limit).await?;
    Ok(Json(page))
}

// ============================================================================
// Inventory CRUD Handlers
// ============================================================================

async fn create_container_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(mut req): ApiJson<CreateContainerCmd>,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    req.name = validate_single_line_text("name", &req.name, 1, 120)?;
    req.description = validate_description_text("description", req.description, 2000)?;

    let limits = state
        .services
        .entitlements
        .resolve_limits(&ws_id, &identity.uid)
        .await?;
    let cap = limits.item_limit.map(|l| l.saturating_add(limits.bonus_slots));

    let outcome = state
        .services
        .store
        .create_container_checked(&ws_id, req, cap)
        .await?;

    let status = if outcome.is_created() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(outcome.into_inner())).into_response())
}

async fn update_container_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, id_raw)): Path<(String, String)>,
    ApiJson(mut req): ApiJson<ReplaceContainerCmd>,
) -> Result<Json<crate::types::Container>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let id = parse_entity_id(&id_raw, "id")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    req.name = validate_single_line_text("name", &req.name, 1, 120)?;
    req.description = validate_description_text("description", req.description, 2000)?;
    if req.parent_container_id.as_ref() == Some(&id) {
        return Err(CoreError::validation("Container cannot be its own parent"));
    }

    let updated = state
        .services
        .store
        .replace_container(&ws_id, &id, req)
        .await?;
    Ok(Json(updated))
}

async fn delete_container_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, id_raw)): Path<(String, String)>,
    ApiJson(_body): ApiJson<serde_json::Value>,
) -> Result<Json<crate::types::DeleteReceipt>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let id = parse_entity_id(&id_raw, "id")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    let receipt = state
        .services
        .store
        .soft_delete_container(&ws_id, &id)
        .await?;
    let _ = state.services.media.delete_webp(&ws_id, &id).await;
    Ok(Json(receipt))
}

async fn create_object_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(mut req): ApiJson<CreateObjectCmd>,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    req.name = validate_single_line_text("name", &req.name, 1, 120)?;
    req.description = validate_description_text("description", req.description, 2000)?;
    req.tag_ids = dedup_and_bound_tags(req.tag_ids)?;

    let limits = state
        .services
        .entitlements
        .resolve_limits(&ws_id, &identity.uid)
        .await?;
    let cap = limits.item_limit.map(|l| l.saturating_add(limits.bonus_slots));

    let outcome = state
        .services
        .store
        .create_object_checked(&ws_id, req, cap)
        .await?;

    let status = if outcome.is_created() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(outcome.into_inner())).into_response())
}

async fn update_object_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, id_raw)): Path<(String, String)>,
    ApiJson(mut req): ApiJson<ReplaceObjectCmd>,
) -> Result<Json<crate::types::ItemObject>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let id = parse_entity_id(&id_raw, "id")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    req.name = validate_single_line_text("name", &req.name, 1, 120)?;
    req.description = validate_description_text("description", req.description, 2000)?;
    req.tag_ids = dedup_and_bound_tags(req.tag_ids)?;

    let updated = state.services.store.replace_object(&ws_id, &id, req).await?;
    Ok(Json(updated))
}

async fn delete_object_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, id_raw)): Path<(String, String)>,
    ApiJson(_body): ApiJson<serde_json::Value>,
) -> Result<Json<crate::types::DeleteReceipt>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let id = parse_entity_id(&id_raw, "id")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    let receipt = state.services.store.soft_delete_object(&ws_id, &id).await?;
    let _ = state.services.media.delete_webp(&ws_id, &id).await;
    Ok(Json(receipt))
}

async fn create_tag_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(mut req): ApiJson<CreateTagCmd>,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    req.name = validate_single_line_text("name", &req.name, 1, 48)?;
    req.description = validate_description_text("description", req.description, 500)?;

    let outcome = state.services.store.create_tag(&ws_id, req).await?;
    let status = if outcome.is_created() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(outcome.into_inner())).into_response())
}

async fn update_tag_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, id_raw)): Path<(String, String)>,
    ApiJson(mut req): ApiJson<ReplaceTagCmd>,
) -> Result<Json<crate::types::Tag>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let id = parse_entity_id(&id_raw, "id")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    req.name = validate_single_line_text("name", &req.name, 1, 48)?;
    req.description = validate_description_text("description", req.description, 500)?;
    if req.parent_tag_id.as_ref() == Some(&id) {
        return Err(CoreError::validation("Tag cannot be its own parent"));
    }

    let updated = state.services.store.replace_tag(&ws_id, &id, req).await?;
    Ok(Json(updated))
}

async fn delete_tag_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, id_raw)): Path<(String, String)>,
    ApiJson(_body): ApiJson<serde_json::Value>,
) -> Result<Json<crate::types::DeleteReceipt>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let id = parse_entity_id(&id_raw, "id")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    let receipt = state.services.store.soft_delete_tag(&ws_id, &id).await?;
    Ok(Json(receipt))
}

fn dedup_and_bound_tags(tags: Vec<EntityId16>) -> Result<Vec<EntityId16>, CoreError> {
    let mut seen = HashSet::with_capacity(tags.len());
    let mut deduped = Vec::with_capacity(tags.len());
    for t in tags {
        if seen.insert(t.clone()) {
            deduped.push(t);
        }
    }
    if deduped.len() > 20 {
        return Err(CoreError::validation("Maximum of 20 tags per object"));
    }
    Ok(deduped)
}

// ============================================================================
// QR Lookup & Sticker Claim Handlers
// ============================================================================

async fn lookup_qr_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(qr_raw): Path<String>,
) -> Result<Json<crate::types::QrLookupResult>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ip = extract_client_ip(&headers, None);
    state.limiter.check(
        format!("qr:{}:{}", identity.uid, ip),
        QR_RATE_LIMIT_PER_MIN,
    )?;

    let qr_token = QrToken6::new(&qr_raw)
        .map_err(|_| CoreError::validation(format!("Invalid qrToken '{}'", qr_raw)))?;

    let result = state
        .services
        .store
        .lookup_qr(&qr_token, &identity.uid)
        .await?
        .ok_or(CoreError::NotFound)?;

    Ok(Json(result))
}

async fn claim_sticker_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(mut cmd): ApiJson<ClaimStickerCmd>,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    let is_create = matches!(cmd, ClaimStickerCmd::CreateNew { .. });
    if let ClaimStickerCmd::CreateNew {
        ref mut name,
        ref mut description,
        ref mut tag_ids,
        target_type,
        ..
    } = cmd
    {
        *name = validate_single_line_text("name", name, 1, 120)?;
        *description = validate_description_text("description", description.take(), 2000)?;
        if target_type == TargetType::Container {
            tag_ids.clear();
        } else {
            *tag_ids = dedup_and_bound_tags(std::mem::take(tag_ids))?;
        }
    }

    let limits = state
        .services
        .entitlements
        .resolve_limits(&ws_id, &identity.uid)
        .await?;
    let cap = limits.item_limit.map(|l| l.saturating_add(limits.bonus_slots));

    let before_ms = now_epoch_ms();
    let res = state
        .services
        .store
        .claim_sticker_atomic(&ws_id, cmd, cap)
        .await?;

    let status = if is_create && res.sticker.claimed_at.is_none_or(|t| t >= before_ms) {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(res)).into_response())
}

// ============================================================================
// Media Upload & Download Handlers
// ============================================================================

async fn upload_media_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, item_raw)): Path<(String, String)>,
    multipart: Multipart,
) -> Result<Json<MediaUploadReceipt>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let item_id = parse_entity_id(&item_raw, "itemId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    // Verify target item exists & is active before decoding/storing bytes.
    state
        .services
        .store
        .get_photo_rev(&ws_id, &item_id)
        .await?
        .ok_or(CoreError::NotFound)?;

    let max_bytes = state.services.config.max_upload_bytes;
    let raw_bytes = read_multipart_file_field(multipart, max_bytes).await?;
    let webp_bytes = normalize_photo_webp(&raw_bytes, max_bytes)?;
    let byte_len = webp_bytes.len();

    state
        .services
        .media
        .put_webp(&ws_id, &item_id, webp_bytes)
        .await?;

    let (photo_rev, updated_at) = state
        .services
        .store
        .bump_photo_rev(&ws_id, &item_id)
        .await?;

    Ok(Json(MediaUploadReceipt {
        item_id,
        photo_rev,
        content_type: "image/webp".to_string(),
        bytes: byte_len,
        updated_at,
    }))
}

#[derive(Deserialize)]
struct MediaQuery {
    rev: Option<u32>,
}

async fn get_media_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, item_raw)): Path<(String, String)>,
    Query(query): Query<MediaQuery>,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let item_id = parse_entity_id(&item_raw, "itemId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Viewer).await?;

    let actual_rev = state
        .services
        .store
        .get_photo_rev(&ws_id, &item_id)
        .await?
        .ok_or(CoreError::NotFound)?;
    if actual_rev == 0 || query.rev == Some(0) {
        return Err(CoreError::NotFound);
    }

    let fetch = state
        .services
        .media
        .get_webp(&ws_id, &item_id, query.rev.unwrap_or(actual_rev))
        .await?;

    match fetch {
        MediaFetch::Bytes {
            data,
            content_type,
            etag,
        } => {
            let mut resp = Response::new(axum::body::Body::from(data));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(content_type),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400"),
            );
            if let Ok(hv) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, hv);
            }
            Ok(resp)
        }
        MediaFetch::RedirectUrl { url } => {
            let mut resp = Response::new(axum::body::Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            let hv = HeaderValue::from_str(&url)
                .map_err(|_| CoreError::internal("Invalid media redirect URL"))?;
            resp.headers_mut().insert(header::LOCATION, hv);
            Ok(resp)
        }
    }
}

// ============================================================================
// Vector PDF Label Generation Handler
// ============================================================================

async fn labels_pdf_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(req): ApiJson<LabelPdfRequest>,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;

    let min_role = match req.mode {
        PdfMode::Items => MinRole::Viewer,
        PdfMode::BlankClaimable => MinRole::Editor,
    };
    require_workspace_role(&state, &ws_id, &identity.uid, min_role).await?;

    let geom = template_geometry(req.template);
    let start_cell = req.start_cell.unwrap_or(0);
    if (start_cell as usize) >= geom.cells_per_page() {
        return Err(CoreError::validation(format!(
            "startCell must be 0..{}",
            geom.cells_per_page()
        )));
    }

    let (label_items, batch_id_opt) = match req.mode {
        PdfMode::Items => {
            let ids = req.item_ids.ok_or_else(|| {
                CoreError::validation("itemIds is required when mode is 'items'")
            })?;
            if ids.is_empty() || ids.len() > 200 {
                return Err(CoreError::validation("itemIds length must be 1..=200"));
            }
            let targets = state
                .services
                .store
                .get_label_targets(&ws_id, &ids)
                .await?;
            let by_id: HashMap<EntityId16, _> =
                targets.into_iter().map(|t| (t.id.clone(), t)).collect();
            let mut items = Vec::with_capacity(ids.len());
            for id in &ids {
                let target = by_id.get(id).ok_or(CoreError::NotFound)?;
                items.push(PdfLabelItem {
                    qr_url: state.services.config.qr_url_for(&target.qr_token),
                    short_code: target.short_code.clone(),
                    name: Some(target.name.clone()),
                });
            }
            (items, None)
        }
        PdfMode::BlankClaimable => {
            let count = req.blank_count.ok_or_else(|| {
                CoreError::validation("blankCount is required when mode is 'blank_claimable'")
            })?;
            if count == 0 || count > 200 {
                return Err(CoreError::validation("blankCount must be 1..=200"));
            }
            let (batch_id, stickers) = state
                .services
                .store
                .mint_blank_stickers(&ws_id, count)
                .await?;
            let items = stickers
                .into_iter()
                .map(|s| PdfLabelItem {
                    qr_url: state.services.config.qr_url_for(&s.qr_token),
                    short_code: s.short_code,
                    name: None,
                })
                .collect();
            (items, Some(batch_id))
        }
    };

    let pdf_bytes = generate_labels_pdf(req.template, req.mode, &label_items, start_cell)?;

    let mut resp = Response::new(axum::body::Body::from(pdf_bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    let disp = format!(
        "attachment; filename=\"qrstorage-labels-{}.pdf\"",
        req.template.as_slug()
    );
    if let Ok(hv) = HeaderValue::from_str(&disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    if let Some(batch_id) = batch_id_opt {
        if let Ok(hv) = HeaderValue::from_str(batch_id.as_str()) {
            resp.headers_mut()
                .insert(HeaderName::from_static("x-qrstorage-batch-id"), hv);
        }
    }
    Ok(resp)
}

// ============================================================================
// Account Update, GDPR Export & Delete
// ============================================================================

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountUpdateRequest {
    display_name: Option<String>,
}

async fn account_update_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<AccountUpdateRequest>,
) -> Result<Json<crate::types::UserProfile>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let display_name = match req.display_name {
        Some(s) => Some(validate_single_line_text("displayName", &s, 1, 80)?),
        None => None,
    };

    let updated = state
        .services
        .store
        .update_user_profile(&identity.uid, display_name)
        .await?;
    Ok(Json(updated))
}

async fn account_export_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    let export_data = state
        .services
        .store
        .export_user_snapshot(&identity.uid)
        .await?;
    let zip_bytes = build_account_export_zip(&export_data, &state.services.media).await?;

    let mut resp = Response::new(axum::body::Body::from(zip_bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    let disp = format!(
        "attachment; filename=\"qrstorage-export-{}.zip\"",
        export_data.exported_at
    );
    if let Ok(hv) = HeaderValue::from_str(&disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    Ok(resp)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountDeleteRequest {
    confirm: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountDeleteResponse {
    deleted: bool,
    deleted_at: u64,
}

async fn account_delete_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<AccountDeleteRequest>,
) -> Result<Json<AccountDeleteResponse>, CoreError> {
    let identity = authenticate_request(&state, &headers).await?;
    if req.confirm != "DELETE_MY_ACCOUNT" {
        return Err(CoreError::validation(
            "Confirmation must equal 'DELETE_MY_ACCOUNT'",
        ));
    }

    let deleted_ws_ids = state
        .services
        .store
        .cascade_delete_account(&identity.uid)
        .await?;
    for ws_id in &deleted_ws_ids {
        state
            .services
            .media
            .delete_workspace_prefix(ws_id)
            .await?;
    }
    state
        .services
        .auth
        .delete_auth_user(&identity.uid)
        .await?;

    Ok(Json(AccountDeleteResponse {
        deleted: true,
        deleted_at: now_epoch_ms(),
    }))
}

// ============================================================================
// Optional Tier-2 Handlers
// ============================================================================

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateWorkspaceRequest {
    name: String,
}

async fn create_workspace_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreateWorkspaceRequest>,
) -> Result<impl IntoResponse, CoreError> {
    let invites = state
        .services
        .workspace_invites
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let name = validate_single_line_text("name", &req.name, 1, 60)?;

    state
        .services
        .store
        .ensure_user_and_default_workspace(&identity)
        .await?;
    let existing = state
        .services
        .store
        .list_user_workspaces(&identity.uid)
        .await?;
    let owned_count = existing
        .iter()
        .filter(|w| w.role == WorkspaceRole::Owner)
        .count() as u32;
    let has_team = existing
        .iter()
        .any(|w| w.role == WorkspaceRole::Owner && w.plan == PlanTier::Team);
    let max_owned = if has_team { 20 } else { 1 };

    if owned_count >= max_owned {
        return Err(CoreError::limit_reached(
            "Multi-workspace creation requires Team plan",
            Some(serde_json::json!({
                "resource": "workspaces",
                "current": owned_count,
                "limit": max_owned
            })),
        ));
    }

    let ws = invites.create_workspace(&identity, &name, max_owned).await?;
    Ok((StatusCode::CREATED, Json(ws)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateInviteRequest {
    role: WorkspaceRole,
    #[serde(default)]
    expires_in_hours: Option<u64>,
    #[serde(default)]
    max_uses: Option<u16>,
}

async fn create_invite_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(req): ApiJson<CreateInviteRequest>,
) -> Result<impl IntoResponse, CoreError> {
    let invites = state
        .services
        .workspace_invites
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Owner).await?;

    if req.role == WorkspaceRole::Owner {
        return Err(CoreError::validation(
            "Invites can only grant 'editor' or 'viewer' roles",
        ));
    }
    let hours = req.expires_in_hours.unwrap_or(72);
    if hours == 0 || hours > 720 {
        return Err(CoreError::validation("expiresInHours must be 1..=720"));
    }
    let max_uses = req.max_uses.unwrap_or(5);
    if max_uses == 0 || max_uses > 100 {
        return Err(CoreError::validation("maxUses must be 1..=100"));
    }

    let expires_at = now_epoch_ms().saturating_add(hours.saturating_mul(3_600_000));
    let invite = invites
        .create_invite(&ws_id, &identity.uid, req.role, expires_at, max_uses)
        .await?;
    Ok((StatusCode::CREATED, Json(invite)))
}

async fn accept_invite_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token_raw): Path<String>,
    ApiJson(_body): ApiJson<serde_json::Value>,
) -> Result<Json<crate::types::WorkspaceSummary>, CoreError> {
    let invites = state
        .services
        .workspace_invites
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let token = InviteToken::new(&token_raw)?;

    state
        .services
        .store
        .ensure_user_and_default_workspace(&identity)
        .await?;
    let ws = invites.accept_invite(&token, &identity).await?;
    Ok(Json(ws))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoveMemberResponse {
    removed_uid: UserId,
    workspace_id: EntityId16,
}

async fn remove_member_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws_raw, target_raw)): Path<(String, String)>,
    ApiJson(_body): ApiJson<serde_json::Value>,
) -> Result<Json<RemoveMemberResponse>, CoreError> {
    let invites = state
        .services
        .workspace_invites
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    let target_uid = UserId::new(&target_raw)?;

    let caller_role = require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Viewer).await?;
    if !caller_role.is_owner() && target_uid != identity.uid {
        return Err(CoreError::forbidden(
            "Only workspace owner can remove other members",
        ));
    }

    invites.remove_member(&ws_id, &target_uid).await?;
    Ok(Json(RemoveMemberResponse {
        removed_uid: target_uid,
        workspace_id: ws_id,
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AiDescribeResponse {
    suggestion: crate::types::AiSuggestion,
    ai_used_month: u32,
    ai_limit_month: u32,
}

async fn ai_describe_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    multipart: Multipart,
) -> Result<Json<AiDescribeResponse>, CoreError> {
    let vision = state
        .services
        .vision_ai
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    state
        .limiter
        .check(format!("ai:{}", identity.uid), AI_RATE_LIMIT_PER_MIN)?;

    let max_bytes = state.services.config.max_upload_bytes;
    let raw_bytes = read_multipart_file_field(multipart, max_bytes).await?;
    let jpeg_bytes = prepare_ai_jpeg(&raw_bytes, max_bytes)?;

    let (ai_used_month, ai_limit_month) = state
        .services
        .entitlements
        .consume_ai_quota(&ws_id, &identity.uid)
        .await?;

    let active_tags = state.services.store.list_active_tags(&ws_id).await?;
    let active_ids: HashSet<EntityId16> = active_tags.iter().map(|t| t.id.clone()).collect();
    let tag_prompt: Vec<TagPromptItem> = active_tags
        .into_iter()
        .map(|t| TagPromptItem {
            id: t.id,
            name: t.name,
        })
        .collect();

    let mut suggestion = vision.describe_item(jpeg_bytes, &tag_prompt).await?;

    // Defense-in-depth: strictly intersect tagIds with active workspace tags, dedup, cap at 5.
    let mut seen = HashSet::new();
    suggestion.tag_ids.retain(|id| active_ids.contains(id) && seen.insert(id.clone()));
    suggestion.tag_ids.truncate(5);

    Ok(Json(AiDescribeResponse {
        suggestion,
        ai_used_month,
        ai_limit_month,
    }))
}

async fn bridge_ws_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(mut query): Query<BridgeWsQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, CoreError> {
    let bridge = state
        .services
        .print_bridge
        .clone()
        .ok_or(CoreError::NotFound)?;

    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(token) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                query.bearer_token = Some(trimmed.to_string());
            }
        }
    }

    Ok(ws.on_upgrade(move |socket| async move {
        bridge.handle_ws_upgrade(socket, query).await;
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgePairRequest {
    pairing_code: String,
    device_name: String,
}

async fn bridge_pair_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(req): ApiJson<BridgePairRequest>,
) -> Result<Json<crate::types::BridgePairedReceipt>, CoreError> {
    let bridge = state
        .services
        .print_bridge
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    let pairing_code = validate_single_line_text("pairingCode", &req.pairing_code, 4, 32)?;
    let device_name = validate_single_line_text("deviceName", &req.device_name, 1, 80)?;

    let receipt = bridge
        .pair_bridge(&ws_id, &pairing_code, &device_name)
        .await?;
    Ok(Json(receipt))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgePrintRequest {
    item_id: EntityId16,
    label_size: LabelSizeMm,
    label_layout: LabelLayout,
    #[serde(default)]
    bridge_id: Option<EntityId16>,
}

async fn bridge_print_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws_raw): Path<String>,
    ApiJson(req): ApiJson<BridgePrintRequest>,
) -> Result<Json<crate::types::PrintReceipt>, CoreError> {
    let bridge = state
        .services
        .print_bridge
        .as_ref()
        .ok_or(CoreError::NotFound)?;
    let identity = authenticate_request(&state, &headers).await?;
    let ws_id = parse_entity_id(&ws_raw, "wsId")?;
    require_workspace_role(&state, &ws_id, &identity.uid, MinRole::Editor).await?;

    let targets = state
        .services
        .store
        .get_label_targets(&ws_id, std::slice::from_ref(&req.item_id))
        .await?;
    let target = targets.into_iter().next().ok_or(CoreError::NotFound)?;

    let name = if req.label_layout == LabelLayout::Micro {
        None
    } else {
        Some(target.name)
    };

    let job = PrintDispatchCmd {
        item_id: target.id,
        qr_url: state.services.config.qr_url_for(&target.qr_token),
        short_code: target.short_code,
        name,
        footer: Some(crate::pdf::DEFAULT_FOOTER_TEXT.to_string()),
        label_size: req.label_size,
        label_layout: req.label_layout,
        bridge_id: req.bridge_id,
    };

    let receipt = bridge.dispatch_print(&ws_id, job).await?;
    Ok(Json(receipt))
}
