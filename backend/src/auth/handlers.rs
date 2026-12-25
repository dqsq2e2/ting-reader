//! Authentication API handlers

use crate::api::state::AppState;
use crate::api::utils::{RequestInfo, request_info_from_headers};
use crate::auth::jwt::{generate_token, validate_token, validate_token_with_secrets};
use crate::auth::middleware::{
    app_token_from_headers, bearer_token_from_headers, cookie_token_from_headers,
};
use crate::auth::models::{
    LoginRequest, LoginResponse, RegisterRequest, SessionRestoreRequest, SuccessResponse,
    TokenLoginRequest, UpdateUserRequest, UserInfo,
};
use crate::auth::password::{
    DEFAULT_ADMIN_PASSWORD, DEFAULT_ADMIN_USERNAME, hash_password, verify_password,
};
use crate::core::app::error::{AuthenticationErrorKind, InputErrorKind};
use crate::core::app::error::{Result, TingError};
use crate::db::models::User;
use crate::db::repository::Repository;
use axum::{
    Json,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use uuid::Uuid;

const SESSION_RESTORE_LOG_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
static SESSION_RESTORE_LOGS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn user_info_from_user(user: &User) -> Result<UserInfo> {
    Ok(UserInfo {
        id: user.id.clone(),
        username: user.username.clone(),
        role: user.role.clone(),
        uses_default_admin_credentials: user.role == "admin"
            && user.username == DEFAULT_ADMIN_USERNAME
            && verify_password(DEFAULT_ADMIN_PASSWORD, &user.password_hash)?,
    })
}

fn record_login_success(
    state: &AppState,
    user: &User,
    request_info: &RequestInfo,
    login_method: &str,
) {
    tracing::info!(
        target: "audit::login",
        message_key = "auth.login.success",
        message_params = %serde_json::json!({
            "username": user.username,
            "method": login_method,
            "device": request_info.device,
            "real_ip": request_info.real_ip,
        }),
        user_id = %user.id,
        username = %user.username,
        real_ip = %request_info.real_ip,
        user_agent = %request_info.user_agent,
        device = %request_info.device,
        login_method = %login_method,
        "User login succeeded"
    );

    crate::core::notifications::dispatch_application_event(
        state.notification_repo.clone(),
        state.plugin_manager.clone(),
        crate::core::notifications::NotificationEventPayload::new(
            "user.login",
            "用户登录",
            format!("用户 {} 登录成功", user.username),
            serde_json::json!({
                "user_id": user.id,
                "username": user.username,
                "role": user.role,
                "real_ip": request_info.real_ip,
                "user_agent": request_info.user_agent,
                "device": request_info.device,
                "login_method": login_method,
            }),
        ),
    );
}

async fn user_from_token(
    state: &AppState,
    token: &str,
    request_info: &RequestInfo,
    login_method: &str,
) -> Result<User> {
    let claims = match if let Some(key_manager) = &state.jwt_key_manager {
        let validation_secrets = key_manager.get_validation_secrets().await;
        validate_token_with_secrets(token, &validation_secrets)
    } else {
        validate_token(token, &state.jwt_secret)
    } {
        Ok(claims) => claims,
        Err(error) => {
            tracing::warn!(
                target: "audit::login",
                message_key = "auth.login.failed.invalid_token",
                message_params = %serde_json::json!({
                    "method": login_method,
                    "device": request_info.device,
                    "real_ip": request_info.real_ip,
                    "error": error.to_string(),
                }),
                real_ip = %request_info.real_ip,
                user_agent = %request_info.user_agent,
                device = %request_info.device,
                login_method = %login_method,
                error = %error,
                "JWT token login failed: token validation failed"
            );
            return Err(error);
        }
    };

    match state.user_repo.find_by_id(&claims.user_id).await? {
        Some(user) => Ok(user),
        None => {
            tracing::warn!(
                target: "audit::login",
                message_key = "auth.login.failed.user_missing",
                message_params = %serde_json::json!({
                    "user_id": claims.user_id,
                    "method": login_method,
                    "device": request_info.device,
                    "real_ip": request_info.real_ip,
                }),
                user_id = %claims.user_id,
                real_ip = %request_info.real_ip,
                user_agent = %request_info.user_agent,
                device = %request_info.device,
                login_method = %login_method,
                "JWT token login failed: user does not exist"
            );
            Err(TingError::authentication(
                AuthenticationErrorKind::UserNotFound,
                "user_from_token::authentication",
                "用户不存在".to_string(),
            ))
        }
    }
}

fn should_record_session_restore(
    user: &User,
    request_info: &RequestInfo,
    session_id: Option<&str>,
) -> bool {
    let session_key = session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{}|{}|{}",
                request_info.real_ip, request_info.user_agent, request_info.device
            )
        });
    let key = format!("{}|{}", user.id, session_key);
    let now = Instant::now();
    let mut logs = SESSION_RESTORE_LOGS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("session restore log cache poisoned");

    logs.retain(|_, recorded_at| now.duration_since(*recorded_at) < SESSION_RESTORE_LOG_TTL);
    if logs.contains_key(&key) {
        return false;
    }

    logs.insert(key, now);
    true
}

/// Handler for POST /api/auth/register - User registration
pub async fn register(
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> Result<impl IntoResponse> {
    tracing::debug!(username = %req.username, "Registering user");

    // Check if this is the first user (will be admin)
    let user_count = state.user_repo.count().await?;
    let role = if user_count == 0 { "admin" } else { "user" };

    // Hash password
    let password_hash = hash_password(&req.password)?;

    // Create user
    let user_id = Uuid::new_v4().to_string();
    let created_at = chrono::Utc::now().to_rfc3339();

    let user = User {
        id: user_id.clone(),
        username: req.username.clone(),
        password_hash,
        role: role.to_string(),
        created_at,
    };

    // Try to create user (will fail if username exists due to UNIQUE constraint)
    match state.user_repo.create(&user).await {
        Ok(_) => {
            tracing::info!(
                target: "audit::login",
                message_key = "auth.register.success",
                message_params = %serde_json::json!({
                    "username": req.username,
                    "role": role,
                }),
                username = %req.username,
                role = %role,
                "User registered"
            );
            Ok((StatusCode::CREATED, Json(SuccessResponse { success: true })))
        }
        Err(e) => {
            tracing::warn!(
                target: "audit::login",
                message_key = "auth.register.failed",
                message_params = %serde_json::json!({
                    "username": req.username,
                    "error": e.to_string(),
                }),
                username = %req.username,
                error = %e,
                "User registration failed"
            );
            Err(TingError::invalid_request(
                InputErrorKind::Conflict,
                "register::invalid_request",
                "用户名已存在".to_string(),
            ))
        }
    }
}

/// Handler for POST /api/auth/login - User login
pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    Json(req): Json<LoginRequest>,
) -> Result<impl IntoResponse> {
    let peer_addr = connect_info.map(|ConnectInfo(addr)| addr);
    let request_info = request_info_from_headers(&headers, peer_addr);
    tracing::debug!(username = %req.username, "Attempting login");

    // Find user by username
    let user = match state.user_repo.find_by_username(&req.username).await? {
        Some(user) => user,
        None => {
            tracing::warn!(
                target: "audit::login",
                message_key = "auth.login.failed.user_not_found",
                message_params = %serde_json::json!({
                    "username": req.username,
                    "device": request_info.device,
                    "real_ip": request_info.real_ip,
                }),
                username = %req.username,
                real_ip = %request_info.real_ip,
                user_agent = %request_info.user_agent,
                device = %request_info.device,
                "User login failed: user not found"
            );
            return Err(TingError::authentication(
                AuthenticationErrorKind::InvalidCredentials,
                "login::authentication",
                "用户名或密码错误".to_string(),
            ));
        }
    };

    // Verify password
    let is_valid = verify_password(&req.password, &user.password_hash)?;
    if !is_valid {
        tracing::warn!(
            target: "audit::login",
            message_key = "auth.login.failed.bad_password",
            message_params = %serde_json::json!({
                "username": req.username,
                "device": request_info.device,
                "real_ip": request_info.real_ip,
            }),
            user_id = %user.id,
            username = %req.username,
            real_ip = %request_info.real_ip,
            user_agent = %request_info.user_agent,
            device = %request_info.device,
            "User login failed: bad password"
        );
        return Err(TingError::authentication(
            AuthenticationErrorKind::InvalidCredentials,
            "login::authentication",
            "用户名或密码错误".to_string(),
        ));
    }

    // Generate JWT token
    let token = if let Some(key_manager) = &state.jwt_key_manager {
        // 使用密钥管理器（新方式）
        let signing_secret = key_manager.get_signing_secret().await;
        generate_token(&user.id, &signing_secret)?
    } else {
        // 向后兼容：使用配置文件中的密钥
        generate_token(&user.id, &state.jwt_secret)?
    };

    record_login_success(&state, &user, &request_info, "password");

    Ok(Json(LoginResponse {
        user: user_info_from_user(&user)?,
        token,
    }))
}

/// Handler for POST /api/auth/token-login - Login with an existing JWT token
pub async fn token_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    Json(req): Json<TokenLoginRequest>,
) -> Result<impl IntoResponse> {
    let peer_addr = connect_info.map(|ConnectInfo(addr)| addr);
    let request_info = request_info_from_headers(&headers, peer_addr);
    let token = req.token.trim();

    if token.is_empty() {
        tracing::warn!(
            target: "audit::login",
            message_key = "auth.login.failed.empty_token",
            message_params = %serde_json::json!({
                "device": request_info.device,
                "real_ip": request_info.real_ip,
            }),
            real_ip = %request_info.real_ip,
            user_agent = %request_info.user_agent,
            device = %request_info.device,
            login_method = "jwt_token",
            "JWT token login failed: token is empty"
        );
        return Err(TingError::authentication(
            AuthenticationErrorKind::InvalidCredentials,
            "token_login::authentication",
            "JWT Token 不能为空".to_string(),
        ));
    }

    let user = user_from_token(&state, token, &request_info, "jwt_token").await?;

    record_login_success(&state, &user, &request_info, "jwt_token");

    Ok(Json(LoginResponse {
        user: user_info_from_user(&user)?,
        token: token.to_string(),
    }))
}

/// Handler for POST /api/auth/session-restore - Validate a stored browser session.
pub async fn session_restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    body: Option<Json<SessionRestoreRequest>>,
) -> Result<impl IntoResponse> {
    let peer_addr = connect_info.map(|ConnectInfo(addr)| addr);
    let request_info = request_info_from_headers(&headers, peer_addr);
    let req = body.map(|Json(req)| req).unwrap_or_default();
    let token = req
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| app_token_from_headers(&headers))
        .or_else(|| bearer_token_from_headers(&headers))
        .or_else(|| cookie_token_from_headers(&headers))
        .ok_or_else(|| {
            TingError::authentication(
                AuthenticationErrorKind::MissingCredentials,
                "session_restore::authentication",
                "登录凭证不存在".to_string(),
            )
        })?;

    let user = user_from_token(&state, &token, &request_info, "session_restore").await?;
    if should_record_session_restore(&user, &request_info, req.session_id.as_deref()) {
        record_login_success(&state, &user, &request_info, "session_restore");
    } else {
        tracing::debug!(
            target: "audit::login",
            message_key = "auth.login.session_restore.duplicate_skipped",
            message_params = %serde_json::json!({
                "username": user.username,
            }),
            user_id = %user.id,
            username = %user.username,
            login_method = "session_restore",
            "Skipped duplicate browser session restore login log"
        );
    }

    Ok(Json(LoginResponse {
        user: user_info_from_user(&user)?,
        token,
    }))
}

/// Handler for GET /api/me - Get current user info
pub async fn get_me(
    State(state): State<AppState>,
    user: crate::auth::middleware::AuthUser,
) -> Result<Json<UserInfo>> {
    tracing::debug!(user_id = %user.id, username = %user.username, "Fetching current user");

    // Fetch full user info from database
    let db_user = state.user_repo.find_by_id(&user.id).await?.ok_or_else(|| {
        TingError::authentication(
            AuthenticationErrorKind::UserNotFound,
            "get_me::authentication",
            "用户不存在".to_string(),
        )
    })?;

    Ok(Json(user_info_from_user(&db_user)?))
}

/// Handler for PATCH /api/me - Update current user info
pub async fn update_me(
    State(state): State<AppState>,
    user: crate::auth::middleware::AuthUser,
    Json(req): Json<UpdateUserRequest>,
) -> Result<Json<UserInfo>> {
    tracing::info!(user_id = %user.id, username = %user.username, "Updating current user");

    // Fetch current user
    let mut db_user = state.user_repo.find_by_id(&user.id).await?.ok_or_else(|| {
        TingError::authentication(
            AuthenticationErrorKind::UserNotFound,
            "update_me::authentication",
            "用户不存在".to_string(),
        )
    })?;

    // Update username if provided
    if let Some(new_username) = req.username
        && !new_username.is_empty()
    {
        db_user.username = new_username;
    }

    // Update password if provided
    if let Some(new_password) = req.password
        && !new_password.is_empty()
    {
        db_user.password_hash = hash_password(&new_password)?;
    }

    // Save updated user
    state.user_repo.update(&db_user).await?;

    tracing::info!(user_id = %user.id, "User info updated");

    Ok(Json(user_info_from_user(&db_user)?))
}

#[cfg(test)]
#[path = "../../tests/unit/auth/handlers.rs"]
mod tests;
