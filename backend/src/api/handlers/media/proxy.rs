//! Cover image proxy handler

use crate::api::state::AppState;
use crate::core::app::error::{InputErrorKind, LookupErrorKind, SecurityErrorKind};
use crate::core::app::error::{Result, TingError};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use reqwest::{Url, header::HeaderValue};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_COVER_BYTES: u64 = 24 * 1024 * 1024;
const MAX_EXTERNAL_REDIRECTS: usize = 5;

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

    if params.path.starts_with("http://") || params.path.starts_with("https://") {
        let mut target_url = params.path.clone();
        let mut referer = String::new();

        if let Some(idx) = target_url.find("#referer=") {
            referer = target_url[idx + 9..].to_string();
            target_url = target_url[..idx].to_string();
        }

        let (image_data, mime_type) = fetch_external_cover(&target_url, &referer).await?;
        return Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime_type),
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
            image_data,
        )
            .into_response());
    }

    let final_path = resolve_cover_path(&state, &params, &user).await?;

    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(&final_path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() || metadata.len() > MAX_COVER_BYTES {
        return Err(missing_cover());
    }
    let mut image_data = Vec::new();
    file.take(MAX_COVER_BYTES + 1)
        .read_to_end(&mut image_data)
        .await?;
    if image_data.len() as u64 > MAX_COVER_BYTES {
        return Err(missing_cover());
    }
    let mime_type = sniff_cover_mime(&image_data)?;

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

fn sniff_cover_mime(image_data: &[u8]) -> Result<String> {
    match image::guess_format(image_data).map_err(|_| missing_cover())? {
        format @ (image::ImageFormat::Jpeg
        | image::ImageFormat::Png
        | image::ImageFormat::Gif
        | image::ImageFormat::WebP
        | image::ImageFormat::Bmp
        | image::ImageFormat::Avif) => Ok(format.to_mime_type().to_owned()),
        _ => Err(missing_cover()),
    }
}

pub(crate) fn is_public_cover_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            if let Some(compat) = v6.to_ipv4()
                && !v6.is_loopback()
                && !v6.is_unspecified()
            {
                return is_public_ipv4(compat);
            }
            let segs = v6.segments();
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (segs[0] & 0xfe00) != 0xfc00 // Unique local fc00::/7
                && (segs[0] & 0xffc0) != 0xfe80 // Link-local fe80::/10
                && (segs[0] & 0xffc0) != 0xfec0 // Site-local fec0::/10
                && !(segs[0] == 0x2001 && segs[1] == 0x0db8) // Documentation
                && !(segs[0] == 0x0064 && segs[1] == 0xff9b) // NAT64 well-known prefix
        }
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_benchmark = octets[0] == 198 && matches!(octets[1], 18 | 19); // 198.18.0.0/15
    let is_reserved = octets[0] >= 240; // 240.0.0.0/4
    !v4.is_private()
        && !v4.is_loopback()
        && !v4.is_link_local()
        && !v4.is_broadcast()
        && !v4.is_documentation()
        && !v4.is_unspecified()
        && !v4.is_multicast()
        && !is_cgnat
        && !is_benchmark
        && !is_reserved
        && octets[0] != 0
}

async fn resolve_public_cover_target(url: &Url) -> Result<Vec<SocketAddr>> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(missing_cover());
    }
    let host = url
        .host_str()
        .map(|h| h.trim_end_matches('.'))
        .filter(|h| !h.is_empty())
        .ok_or_else(missing_cover)?;
    let port = url.port_or_known_default().ok_or_else(missing_cover)?;
    if port == 0 {
        return Err(missing_cover());
    }

    let addrs: Vec<SocketAddr> = match url.host() {
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        _ => tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| missing_cover())?
        .map_err(|_| missing_cover())?
        .collect(),
    };
    if addrs.is_empty() || !addrs.iter().all(|addr| is_public_cover_ip(addr.ip())) {
        return Err(TingError::security(
            SecurityErrorKind::PathEscape,
            "proxy_cover::ssrf_blocked",
            "External cover address is not permitted".into(),
        ));
    }
    Ok(addrs)
}

async fn fetch_external_cover(target_url: &str, referer: &str) -> Result<(Vec<u8>, String)> {
    let mut current_url = Url::parse(target_url).map_err(|_| missing_cover())?;
    let initial_host = current_url.host_str().map(str::to_ascii_lowercase);
    let safe_referer = Url::parse(referer)
        .ok()
        .filter(|r| {
            matches!(r.scheme(), "http" | "https")
                && r.username().is_empty()
                && r.password().is_none()
        })
        .and_then(|r| HeaderValue::from_str(r.as_str()).ok());

    for redirect_count in 0..=MAX_EXTERNAL_REDIRECTS {
        let resolved = resolve_public_cover_target(&current_url).await?;
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15));
        if let Some(url::Host::Domain(domain)) = current_url.host() {
            builder = builder.resolve_to_addrs(domain, &resolved);
        }
        let client = builder.build().map_err(|_| missing_cover())?;
        let mut req = client.get(current_url.clone()).header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        );
        if let Some(ref ref_val) = safe_referer
            && current_url.host_str().map(str::to_ascii_lowercase) == initial_host
        {
            req = req.header(reqwest::header::REFERER, ref_val.clone());
        }

        let mut resp = req.send().await.map_err(|_| missing_cover())?;
        if resp.status().is_redirection() {
            if redirect_count == MAX_EXTERNAL_REDIRECTS {
                return Err(missing_cover());
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(missing_cover)?;
            current_url = current_url.join(location).map_err(|_| missing_cover())?;
            continue;
        }
        if !resp.status().is_success() {
            return Err(missing_cover());
        }
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_COVER_BYTES)
        {
            return Err(missing_cover());
        }
        let mut image_data = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| missing_cover())? {
            if (image_data.len() as u64).saturating_add(chunk.len() as u64) > MAX_COVER_BYTES {
                return Err(missing_cover());
            }
            image_data.extend_from_slice(&chunk);
        }
        let mime_type = sniff_cover_mime(&image_data)?;
        return Ok((image_data, mime_type));
    }
    Err(missing_cover())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn external_cover_ip_filter_blocks_local_private_and_special_addresses() {
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(
            172, 16, 0, 1
        ))));
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(
            192, 168, 1, 214
        ))));
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(
            100, 64, 0, 1
        ))));
        assert!(!is_public_cover_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(!is_public_cover_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_cover_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(!is_public_cover_ip(IpAddr::V6(
            "::ffff:192.168.1.1".parse().unwrap()
        )));
        assert!(!is_public_cover_ip(IpAddr::V6("fe80::1".parse().unwrap())));
        assert!(!is_public_cover_ip(IpAddr::V6("fc00::1".parse().unwrap())));

        assert!(is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(is_public_cover_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_public_cover_ip(IpAddr::V6(
            "2606:4700:4700::1111".parse().unwrap()
        )));
    }

    #[tokio::test]
    async fn external_cover_target_rejects_loopback_private_and_credentials() {
        for blocked in [
            "http://127.0.0.1:3000/api/health",
            "http://192.168.1.214:5666/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:3000/api/health",
            "https://user:pass@1.1.1.1/cover.jpg",
            "file:///etc/passwd",
        ] {
            let url = Url::parse(blocked).unwrap();
            assert!(
                resolve_public_cover_target(&url).await.is_err(),
                "expected {blocked} to be rejected"
            );
        }
    }

    #[test]
    fn sniff_cover_mime_rejects_html_and_json_payloads() {
        assert!(sniff_cover_mime(b"<html><body>fnOS</body></html>").is_err());
        assert!(sniff_cover_mime(br#"{"status":"healthy"}"#).is_err());
        // Valid 1x1 PNG header
        let png = [
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R',
        ];
        assert_eq!(sniff_cover_mime(&png).unwrap(), "image/png");
    }
}
