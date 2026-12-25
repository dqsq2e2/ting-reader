//! DLNA AVTransport. Clients choose an opaque discovery result, never a control URL.
use crate::api::state::AppState;
use crate::auth::middleware::AuthUser;
use crate::core::app::error::{
    ExternalErrorKind, InputErrorKind, LookupErrorKind, Result, TingError,
};
use crate::core::security::signing::sign_media_stream_request;
use crate::db::Repository;
use axum::{Json, extract::State, http::StatusCode};
use futures::{StreamExt, stream};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;
use uuid::Uuid;

const TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const LIFETIME: Duration = Duration::from_secs(7200);
static RENDERERS: LazyLock<Mutex<HashMap<Uuid, Renderer>>> = LazyLock::new(Default::default);
static DISCOVERY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Clone)]
struct Renderer {
    user: String,
    control: Url,
    local: Ipv4Addr,
    created: Instant,
}
#[derive(Serialize)]
pub struct Device {
    id: Uuid,
    name: String,
}
#[derive(Deserialize)]
struct Description {
    device: DeviceInfo,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceInfo {
    friendly_name: String,
    device_type: String,
    service_list: Services,
}
#[derive(Deserialize)]
struct Services {
    service: Vec<Service>,
}
#[derive(Deserialize)]
struct Service {
    #[serde(rename = "serviceType")]
    kind: String,
    #[serde(rename = "controlURL")]
    path: String,
}

fn invalid(message: &str) -> TingError {
    TingError::invalid_request(InputErrorKind::InvalidValue, "dlna", message.into())
}
fn transport(error: reqwest::Error) -> TingError {
    TingError::external_service(
        ExternalErrorKind::Response,
        "dlna.transport",
        "DLNA renderer did not accept the command".into(),
    )
    .with_source(error.without_url().into())
}
fn client() -> Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(transport)
}
fn same_device(url: &Url, peer: Ipv4Addr) -> bool {
    peer.is_private()
        && url.scheme() == "http"
        && url.host() == Some(url::Host::Ipv4(peer))
        && url.username().is_empty()
        && url.password().is_none()
}
fn location(packet: &[u8], peer: Ipv4Addr) -> Option<Url> {
    let mut lines = std::str::from_utf8(packet).ok()?.lines();
    if !lines.next()?.starts_with("HTTP/1.1 200 ") {
        return None;
    }
    let mut url = None;
    let mut renderer = false;
    for (key, value) in lines.filter_map(|s| s.split_once(':')) {
        if key.eq_ignore_ascii_case("location") {
            url = Url::parse(value.trim()).ok();
        }
        if key.eq_ignore_ascii_case("st") {
            renderer = value.trim().eq_ignore_ascii_case(TARGET);
        }
    }
    url.filter(|u| renderer && same_device(u, peer))
}
fn parse_device(body: &[u8], url: &Url, peer: Ipv4Addr) -> Option<(String, Url)> {
    let info = quick_xml::de::from_reader::<_, Description>(body)
        .ok()?
        .device;
    if !info
        .device_type
        .starts_with("urn:schemas-upnp-org:device:MediaRenderer:")
    {
        return None;
    }
    let service = info.service_list.service.iter().find(|s| {
        s.kind
            .starts_with("urn:schemas-upnp-org:service:AVTransport:")
    })?;
    let control = url.join(&service.path).ok()?;
    if !same_device(&control, peer) {
        return None;
    }
    Some((info.friendly_name.chars().take(100).collect(), control))
}
async fn describe(client: &Client, url: Url, peer: Ipv4Addr) -> Option<(String, Url, Ipv4Addr)> {
    let mut response = client.get(url.clone()).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 256 * 1024 {
            return None;
        }
        body.extend(chunk);
    }
    let (name, control) = parse_device(&body, &url, peer)?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    socket.connect((peer, 1900)).await.ok()?;
    let std::net::IpAddr::V4(local) = socket.local_addr().ok()?.ip() else {
        return None;
    };
    Some((name, control, local))
}

pub async fn discover(user: AuthUser) -> Result<Json<Vec<Device>>> {
    let _permit = DISCOVERY
        .try_acquire()
        .map_err(|_| invalid("DLNA discovery already in progress"))?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_multicast_ttl_v4(1)?;
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {TARGET}\r\n\r\n"
    );
    socket
        .send_to(request.as_bytes(), "239.255.255.250:1900")
        .await?;
    let until = tokio::time::Instant::now() + Duration::from_millis(1600);
    let mut buffer = [0; 4096];
    let mut locations = HashMap::new();
    while locations.len() < 16 && tokio::time::Instant::now() < until {
        let Ok(result) = tokio::time::timeout_at(until, socket.recv_from(&mut buffer)).await else {
            break;
        };
        let (len, addr) = result?;
        if let std::net::IpAddr::V4(peer) = addr.ip()
            && let Some(url) = location(&buffer[..len], peer)
        {
            locations.insert(url, peer);
        }
    }
    let http = client()?;
    let found = stream::iter(locations)
        .map(|(url, peer)| describe(&http, url, peer))
        .buffer_unordered(8)
        .collect::<Vec<_>>()
        .await;
    let mut cache = RENDERERS.lock().unwrap();
    cache.retain(|_, r| r.created.elapsed() < LIFETIME);
    let mut devices = Vec::new();
    for (name, control, local) in found.into_iter().flatten() {
        let id = cache
            .iter()
            .find(|(_, r)| r.user == user.id && r.control == control)
            .map(|(&id, _)| id)
            .unwrap_or_else(Uuid::new_v4);
        if cache.len() >= 256 && !cache.contains_key(&id) {
            continue;
        }
        cache.insert(
            id,
            Renderer {
                user: user.id.clone(),
                control,
                local,
                created: Instant::now(),
            },
        );
        devices.push(Device { id, name });
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(devices))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Cast,
    Pause,
    Play,
    Stop,
}
#[derive(Deserialize)]
pub struct Command {
    device: Uuid,
    action: Action,
    chapter_id: Option<String>,
    position: Option<u32>,
}
fn envelope(action: &str, args: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{TRANSPORT}"><InstanceID>0</InstanceID>{args}</u:{action}></s:Body></s:Envelope>"#
    )
}
async fn send(client: &Client, renderer: &Renderer, action: &str, args: &str) -> Result<()> {
    let response = client
        .post(renderer.control.clone())
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPACTION", format!("\"{TRANSPORT}#{action}\""))
        .body(envelope(action, args))
        .send()
        .await
        .map_err(transport)?
        .error_for_status()
        .map_err(transport)?;
    if !response.status().is_success() {
        return Err(invalid("Unexpected DLNA response"));
    }
    Ok(())
}
fn media_uri(
    local: Ipv4Addr,
    port: u16,
    key: &[u8; 32],
    chapter: &str,
    user: &str,
    transcode: Option<&str>,
) -> Result<Url> {
    let expires = chrono::Utc::now().timestamp() + LIFETIME.as_secs() as i64;
    let signature = sign_media_stream_request(key, chapter, expires, user, transcode, None, false);
    let mut url = Url::parse(&format!("http://{local}:{port}/api/v1/public/media"))
        .map_err(|_| invalid("Invalid media address"))?;
    url.path_segments_mut()
        .map_err(|_| invalid("Invalid media path"))?
        .push(chapter);
    url.query_pairs_mut()
        .append_pair("user", user)
        .append_pair("expires", &expires.to_string())
        .append_pair("signature", &signature);
    if let Some(format) = transcode {
        url.query_pairs_mut().append_pair("transcode", format);
    }
    Ok(url)
}

pub async fn control(
    State(state): State<AppState>,
    user: AuthUser,
    Json(cmd): Json<Command>,
) -> Result<StatusCode> {
    let renderer = RENDERERS
        .lock()
        .unwrap()
        .get(&cmd.device)
        .filter(|r| r.user == user.id && r.created.elapsed() < LIFETIME)
        .cloned()
        .ok_or_else(|| invalid("Please rediscover the DLNA renderer"))?;
    let http = client()?;
    match cmd.action {
        Action::Cast => {
            let id = cmd.chapter_id.ok_or_else(|| invalid("Missing chapter"))?;
            let chapter = state.chapter_repo.find_by_id(&id).await?.ok_or_else(|| {
                TingError::not_found(LookupErrorKind::Chapter, "dlna.cast", id.clone())
            })?;
            super::stream::ensure_user_can_stream_book(&state, Some(&user), &chapter.book_id)
                .await?;
            let port = state.config.read().await.server.port;
            let format = chapter
                .path
                .to_lowercase()
                .ends_with(".wma")
                .then_some("mp3");
            let uri = media_uri(
                renderer.local,
                port,
                &state.encryption_key,
                &id,
                &user.id,
                format,
            )?;
            let escaped = quick_xml::escape::escape(uri.as_str());
            send(
                &http,
                &renderer,
                "SetAVTransportURI",
                &format!(
                    "<CurrentURI>{escaped}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>"
                ),
            )
            .await?;
            send(&http, &renderer, "Play", "<Speed>1</Speed>").await?;
            if let Some(seconds) = cmd.position.filter(|&p| p > 0) {
                let time = format!(
                    "{:02}:{:02}:{:02}",
                    seconds / 3600,
                    (seconds / 60) % 60,
                    seconds % 60
                );
                // Basic renderers may only support playback from the beginning.
                let _ = send(
                    &http,
                    &renderer,
                    "Seek",
                    &format!("<Unit>REL_TIME</Unit><Target>{time}</Target>"),
                )
                .await;
            }
        }
        Action::Pause => send(&http, &renderer, "Pause", "").await?,
        Action::Play => send(&http, &renderer, "Play", "<Speed>1</Speed>").await?,
        Action::Stop => send(&http, &renderer, "Stop", "").await?,
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/handlers/media/dlna.rs"]
mod tests;
