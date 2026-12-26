//! fnOS-specific integration used by FPK installations.

#[cfg(any(unix, test))]
use anyhow::Context;
use anyhow::{Result, bail};
#[cfg(any(unix, test))]
use serde::Deserialize;

const FPK_INITIAL_ADMIN_LANGUAGE_ENV: &str = "FNNAS_FPK_INITIAL_ADMIN_LANGUAGE";
#[cfg(unix)]
const OPEN_GATEWAY_SOCKET: &str = "/var/run/trim_open_gateway_apiscope.socket";

/// Returns a language for the initial default admin only when the FPK launcher
/// explicitly enables fnOS integration.
pub async fn initial_admin_language() -> Option<&'static str> {
    if !initial_admin_language_enabled(
        std::env::var(FPK_INITIAL_ADMIN_LANGUAGE_ENV)
            .ok()
            .as_deref(),
    ) {
        return None;
    }

    let system_language = match platform_system_language().await {
        Ok(language) => Some(language),
        Err(error) => {
            tracing::warn!(
                error = %error,
                message_key = "system.default_admin.fnos_language_unavailable",
                "Could not read fnOS system language while creating the default admin; using the available system-language fallback"
            );
            std::env::var("TRIM_SYS_LANGUAGE").ok()
        }
    };
    let language = language_for_system_language(system_language.as_deref());

    tracing::info!(
        system_language = ?system_language,
        language,
        message_key = "system.default_admin.fnos_language_selected",
        "Selected language for the initial default admin"
    );

    Some(language)
}

fn initial_admin_language_enabled(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some(value) if value.eq_ignore_ascii_case("true") || value == "1"
    )
}

fn language_for_system_language(system_language: Option<&str>) -> &'static str {
    let is_chinese = system_language
        .map(str::trim)
        .filter(|language| !language.is_empty())
        .is_some_and(|language| language.to_ascii_lowercase().starts_with("zh"));

    if is_chinese { "zh-CN" } else { "en-US" }
}

#[cfg(unix)]
async fn platform_system_language() -> Result<String> {
    parse_platform_language(&platform_request("trim.system.getPlatformConfig").await?)
}

/// Whether the current process runs inside a native fnOS FPK environment that
/// supports official `trim.file.sharedAccess` directory authorization.
///
/// Docker FPK (`ting-reader-docker` / `/app/ting-reader-docker`) only sees
/// statically mapped container volumes and runs inside a container, so host
/// `trim.file.sharedAccess` authorization must never be advertised there.
pub fn shared_access_available() -> bool {
    #[cfg(unix)]
    {
        shared_access_available_for_env(
            std::env::var("FNNAS_GATEWAY_PREFIX").ok().as_deref(),
            std::env::var("TRIM_API_TOKEN").ok().as_deref(),
            std::env::var("TRIM_APPNAME").ok().as_deref(),
            std::path::Path::new("/.dockerenv").exists(),
        )
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(any(unix, test))]
fn shared_access_available_for_env(
    gateway_prefix: Option<&str>,
    api_token: Option<&str>,
    app_name: Option<&str>,
    running_in_docker: bool,
) -> bool {
    if running_in_docker {
        return false;
    }
    if gateway_prefix.map(str::trim) != Some("/app/ting-reader") {
        return false;
    }
    if app_name
        .map(str::trim)
        .is_some_and(|name| name.eq_ignore_ascii_case("ting-reader-docker"))
    {
        return false;
    }
    api_token.is_some_and(|value| !value.trim().is_empty())
}

pub fn app_name() -> Option<String> {
    if !shared_access_available() {
        return None;
    }
    Some(
        std::env::var("TRIM_APPNAME")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "ting-reader".to_string()),
    )
}

/// The Docker package only sees mapped volumes, not host authorization paths.
pub async fn refresh_shared_folders(data_dir: &std::path::Path) {
    #[cfg(unix)]
    if shared_access_available()
        && let Err(error) = update_shared_folders(data_dir).await
    {
        tracing::warn!(%error, "fnOS shared folders unavailable, keeping the last authorization list");
    }
    #[cfg(not(unix))]
    let _ = data_dir;
}

#[cfg(unix)]
async fn update_shared_folders(data_dir: &std::path::Path) -> Result<()> {
    let body = platform_request("trim.file.getSharedAccessibleFolders").await?;
    save_shared_folders(data_dir, &body)
}

#[cfg(any(unix, test))]
fn save_shared_folders(data_dir: &std::path::Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    #[derive(Deserialize)]
    struct SharedFolders {
        paths: Vec<String>,
    }
    let response: PlatformResponse<SharedFolders> = serde_json::from_slice(body)?;
    if response.code != 0 {
        bail!(
            "fnOS shared folder request failed with code {}",
            response.code
        );
    }
    let paths = response
        .data
        .context("fnOS response missing shared folders")?
        .paths;
    if paths.iter().any(|path| {
        !path.starts_with('/') || path.contains([':', ';', '\r', '\n', '\0']) || path.trim() != path
    }) {
        bail!("Unexpected fnOS shared folder path");
    }
    // An empty list is an explicit revocation. Only replace the previous
    // config_callback snapshot after validating the entire response.
    let value = paths.join(":");
    let file = data_dir.join(".accessible_paths");
    if std::fs::read_to_string(&file).is_ok_and(|old| old.trim_end() == value) {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(data_dir)?;
    temp.write_all(value.as_bytes())?;
    temp.persist(file)?;
    Ok(())
}

#[cfg(unix)]
async fn platform_request(method: &str) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio::time::{Duration, timeout};

    let token = std::env::var("TRIM_API_TOKEN")
        .context("TRIM_API_TOKEN is not available")?
        .trim()
        .to_string();
    if token.is_empty() {
        bail!("TRIM_API_TOKEN is empty");
    }
    if token.contains('\r') || token.contains('\n') {
        bail!("TRIM_API_TOKEN contains an invalid header character");
    }

    let app_name = std::env::var("TRIM_APPNAME").unwrap_or_else(|_| "ting-reader".to_string());
    let body = serde_json::json!({
        "reqId": uuid::Uuid::new_v4().to_string(),
        "req": method,
        "appName": app_name,
        "data": {},
    })
    .to_string();
    let request = format!(
        "POST /api/v1/trimapp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );

    let response = timeout(Duration::from_secs(3), async {
        let mut stream = UnixStream::connect(OPEN_GATEWAY_SOCKET).await?;
        stream.write_all(request.as_bytes()).await?;
        stream.shutdown().await?;

        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        Ok::<_, std::io::Error>(response)
    })
    .await
    .context("fnOS API request timed out")??;

    http_response_body(&response)
}

#[cfg(not(unix))]
async fn platform_system_language() -> Result<String> {
    bail!("fnOS platform configuration is only available on Unix")
}

#[cfg(any(unix, test))]
fn http_response_body(response: &[u8]) -> Result<Vec<u8>> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("fnOS API response is missing HTTP headers")?;
    let headers = std::str::from_utf8(&response[..header_end])
        .context("fnOS API response headers are not valid UTF-8")?;
    let status = headers
        .lines()
        .next()
        .context("fnOS API response is missing an HTTP status")?;
    let status_code = status
        .split_whitespace()
        .nth(1)
        .context("fnOS API response has an invalid HTTP status")?;
    if status_code != "200" {
        bail!("fnOS API request returned HTTP status {status_code}");
    }

    let body = &response[header_end + 4..];
    if headers
        .lines()
        .any(|line| line.eq_ignore_ascii_case("Transfer-Encoding: chunked"))
    {
        decode_chunked_body(body)
    } else {
        Ok(body.to_vec())
    }
}

#[cfg(any(unix, test))]
fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut output = Vec::new();

    loop {
        let line_end = input
            .windows(2)
            .position(|window| window == b"\r\n")
            .context("fnOS API response has an invalid chunk header")?;
        let chunk_size = std::str::from_utf8(&input[..line_end])
            .context("fnOS API response has a non-UTF-8 chunk header")?
            .split(';')
            .next()
            .context("fnOS API response has an empty chunk header")?;
        let chunk_size = usize::from_str_radix(chunk_size.trim(), 16)
            .context("fnOS API response has an invalid chunk size")?;
        input = &input[line_end + 2..];

        if chunk_size == 0 {
            return Ok(output);
        }
        if input.len() < chunk_size + 2 || &input[chunk_size..chunk_size + 2] != b"\r\n" {
            bail!("fnOS API response ended in the middle of a chunk");
        }

        output.extend_from_slice(&input[..chunk_size]);
        input = &input[chunk_size + 2..];
    }
}

#[cfg(any(unix, test))]
#[derive(Deserialize)]
struct PlatformResponse<T> {
    code: i64,
    #[serde(default)]
    msg: String,
    data: Option<T>,
}

#[cfg(any(unix, test))]
#[derive(Deserialize)]
struct PlatformConfig {
    #[serde(rename = "systemLanguage")]
    system_language: Option<String>,
}

#[cfg(any(unix, test))]
fn parse_platform_language(body: &[u8]) -> Result<String> {
    let response: PlatformResponse<PlatformConfig> =
        serde_json::from_slice(body).context("fnOS API response is not valid JSON")?;
    if response.code != 0 {
        bail!(
            "fnOS API request failed with code {}: {}",
            response.code,
            response.msg
        );
    }

    response
        .data
        .and_then(|data| data.system_language)
        .filter(|language| !language.trim().is_empty())
        .context("fnOS API response does not include systemLanguage")
}

#[cfg(test)]
#[path = "../../../tests/unit/core/app/fnos.rs"]
mod tests;
