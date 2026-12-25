//! Cover image proxy handler

use crate::api::state::AppState;
use crate::core::app::error::{InputErrorKind, LookupErrorKind, SecurityErrorKind};
use crate::core::app::error::{Result, TingError};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::path::{Component, Path, PathBuf};

/// Query parameters for cover image proxy
#[derive(Debug, serde::Deserialize)]
pub struct ProxyCoverQuery {
    pub path: String,
    pub library_id: Option<String>,
    pub book_id: Option<String>,
}

/// GET /api/proxy/cover - Proxy cover images (local files, external URLs, WebDAV)
pub async fn proxy_cover(
    State(state): State<AppState>,
    Query(params): Query<ProxyCoverQuery>,
    user: crate::auth::middleware::AuthUser,
) -> Result<impl IntoResponse> {
    use axum::http::header;

    if params.path == "embedded://first-chapter" {
        return Err(TingError::not_found(
            LookupErrorKind::Resource,
            "proxy_cover::not_found",
            "Embedded cover extraction not yet implemented".to_string(),
        ));
    }

    if params.path.starts_with("http") {
        let mut target_url = params.path.clone();
        let mut referer = "".to_string();

        if let Some(idx) = target_url.find("#referer=") {
            referer = target_url[idx + 9..].to_string();
            target_url = target_url[..idx].to_string();
        }

        tracing::info!(
            "Proxying external image: {}, referer: {}",
            target_url,
            referer
        );

        let client = reqwest::Client::new();
        let mut req = client.get(&target_url)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36");

        if !referer.is_empty() {
            req = req.header(reqwest::header::REFERER, referer);
        }

        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|e| TingError::IoError(std::io::Error::other(e)))?;
                return Ok((
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, content_type),
                        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".to_string()),
                        (
                            header::CACHE_CONTROL,
                            "public, max-age=31536000".to_string(),
                        ),
                        (
                            "Cross-Origin-Resource-Policy".parse().unwrap(),
                            "cross-origin".to_string(),
                        ),
                    ],
                    bytes.to_vec(),
                )
                    .into_response());
            }
            Ok(resp) => {
                return Err(TingError::not_found(
                    LookupErrorKind::Resource,
                    "proxy_cover::not_found",
                    format!("Failed to fetch external cover: HTTP {}", resp.status()),
                ));
            }
            Err(e) => {
                return Err(TingError::not_found(
                    LookupErrorKind::Resource,
                    "proxy_cover::not_found",
                    format!("Failed to fetch external cover: {}", e),
                ));
            }
        }
    }

    let final_path = resolve_cover_path(&state, &params, &user).await?;

    use tokio::io::AsyncReadExt;
    const MAX_BYTES: u64 = 24 * 1024 * 1024;
    let file = tokio::fs::File::open(&final_path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(missing_cover());
    }
    let mut image_data = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut image_data)
        .await?;
    if image_data.len() as u64 > MAX_BYTES {
        return Err(missing_cover());
    }
    let mime_type = match image::guess_format(&image_data).map_err(|_| missing_cover())? {
        format @ (image::ImageFormat::Jpeg
        | image::ImageFormat::Png
        | image::ImageFormat::Gif
        | image::ImageFormat::WebP
        | image::ImageFormat::Bmp
        | image::ImageFormat::Avif) => format.to_mime_type().to_owned(),
        _ => return Err(missing_cover()),
    };

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime_type),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".to_string()),
            (
                header::CACHE_CONTROL,
                "no-cache, max-age=0, must-revalidate".to_string(),
            ),
            (
                "Cross-Origin-Resource-Policy".parse().unwrap(),
                "cross-origin".to_string(),
            ),
        ],
        image_data,
    )
        .into_response())
}

fn missing_cover() -> TingError {
    TingError::not_found(
        LookupErrorKind::File,
        "cover.resolve",
        "Cover unavailable".into(),
    )
}

async fn resolve_cover_path(
    state: &AppState,
    params: &ProxyCoverQuery,
    user: &crate::auth::middleware::AuthUser,
) -> Result<PathBuf> {
    use crate::core::storage::local_paths::resolve_existing_local_library_root;
    let (library_id, book_path) = state
        .book_repo
        .accessible_cover_owner(
            params.book_id.as_deref(),
            params.library_id.as_deref(),
            &params.path,
            &user.id,
            user.role == "admin",
        )
        .await?
        .ok_or_else(missing_cover)?;
    let library = state
        .library_repo
        .find_by_id(&library_id)
        .await?
        .ok_or_else(missing_cover)?;
    let (root, base) = match library.library_type.as_str() {
        "local" => {
            let config = state.config.read().await;
            let root = resolve_existing_local_library_root(&library, &config)?;
            let base = root.join(&book_path);
            (root, base)
        }
        "webdav" | "rss" | "source" => {
            let cache = crate::core::books::metadata::remote_metadata_dir(&book_path)?;
            let root = std::env::current_dir()?.join("temp");
            (root, cache)
        }
        _ => return Err(missing_cover()),
    };
    checked_image_path(&root, &base, &params.path).await
}

async fn checked_image_path(root: &Path, base: &Path, stored: &str) -> Result<PathBuf> {
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| missing_cover())?;
    let base = tokio::fs::canonicalize(base)
        .await
        .map_err(|_| missing_cover())?;
    if !base.starts_with(&root) {
        return Err(missing_cover());
    }
    let normalized = stored.replace('\\', "/");
    let path = Path::new(stored);
    let candidate = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(normalize_cover_relative_path(&normalized)?)
    };
    let resolved = tokio::fs::canonicalize(candidate)
        .await
        .map_err(|_| missing_cover())?;
    if !resolved.starts_with(&base)
        || !mime_guess::from_path(&resolved)
            .first_raw()
            .is_some_and(|mime| mime.starts_with("image/"))
    {
        return Err(missing_cover());
    }
    Ok(resolved)
}

fn normalize_cover_relative_path(value: &str) -> Result<PathBuf> {
    let raw = Path::new(value.trim());
    if raw.is_absolute() {
        return Err(TingError::security(
            SecurityErrorKind::PathEscape,
            "normalize_cover_relative_path::security",
            "Cover image path must be relative".to_string(),
        ));
    }

    let mut normalized = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TingError::security(
                    SecurityErrorKind::PathEscape,
                    "normalize_cover_relative_path::security",
                    "Cover image path cannot escape its base directory".to_string(),
                ));
            }
        }
    }

    if normalized.as_os_str().is_empty() {
        return Err(TingError::invalid_request(
            InputErrorKind::MissingField,
            "normalize_cover_relative_path::invalid_request",
            "Cover image path is required".to_string(),
        ));
    }

    Ok(normalized)
}
