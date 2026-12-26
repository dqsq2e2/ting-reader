//! DLNA AVTransport. Clients choose an opaque discovery result, never a control URL.
use crate::api::state::AppState;
use crate::auth::middleware::AuthUser;
use crate::core::app::error::{
    ExternalErrorKind, InputErrorKind, LookupErrorKind, Result, TingError,
};
use crate::core::security::signing::sign_media_stream_request;
use crate::db::Repository;
use axum::{Json, extract::State, http::StatusCode};
use futures::{StreamExt, future::join_all, stream};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    net::Ipv4Addr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;
use uuid::Uuid;

const TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const SEARCH_TARGETS: &[&str] = &[TARGET, TRANSPORT];
const LIFETIME: Duration = Duration::from_secs(7200);
static RENDERERS: LazyLock<Mutex<HashMap<Uuid, Renderer>>> = LazyLock::new(Default::default);
static DISCOVERY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Clone)]
struct Renderer {
    user: String,
    control: Url,
    service_type: String,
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
    #[serde(default)]
    friendly_name: String,
    #[serde(default)]
    device_type: String,
    #[serde(default)]
    service_list: Option<Services>,
    #[serde(default)]
    device_list: Option<DeviceList>,
}
#[derive(Deserialize)]
struct DeviceList {
    #[serde(default)]
    device: Vec<DeviceInfo>,
}
#[derive(Deserialize)]
struct Services {
    #[serde(default)]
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
fn is_renderer_target(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.starts_with("urn:schemas-upnp-org:device:mediarenderer:")
        || lower.starts_with("urn:schemas-upnp-org:service:avtransport:")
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
            renderer = is_renderer_target(value);
        }
    }
    url.filter(|u| renderer && same_device(u, peer))
}
fn find_renderer<'a>(
    device: &'a DeviceInfo,
    fallback_name: &'a str,
) -> Option<(&'a str, &'a Service)> {
    let name = if device.friendly_name.trim().is_empty() {
        fallback_name
    } else {
        device.friendly_name.trim()
    };
    if device
        .device_type
        .starts_with("urn:schemas-upnp-org:device:MediaRenderer:")
        && let Some(service) = device.service_list.as_ref().and_then(|list| {
            list.service.iter().find(|s| {
                s.kind
                    .starts_with("urn:schemas-upnp-org:service:AVTransport:")
            })
        })
    {
        return Some((name, service));
    }
    if let Some(children) = &device.device_list {
        for child in &children.device {
            if let Some(found) = find_renderer(child, name) {
                return Some(found);
            }
        }
    }
    None
}
fn parse_device(body: &[u8], url: &Url, peer: Ipv4Addr) -> Option<(String, Url, String)> {
    let info = quick_xml::de::from_reader::<_, Description>(body)
        .ok()?
        .device;
    let (friendly_name, service) = find_renderer(&info, "DLNA Renderer")?;
    let control = url.join(&service.path).ok()?;
    if !same_device(&control, peer) {
        return None;
    }
    Some((
        friendly_name.chars().take(100).collect(),
        control,
        service.kind.clone(),
    ))
}
async fn describe(
    client: &Client,
    url: Url,
    peer: Ipv4Addr,
) -> Option<(String, Url, String, Ipv4Addr)> {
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
    let (name, control, service_type) = parse_device(&body, &url, peer)?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    socket.connect((peer, 1900)).await.ok()?;
    let std::net::IpAddr::V4(local) = socket.local_addr().ok()?.ip() else {
        return None;
    };
    Some((name, control, service_type, local))
}

fn local_private_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut addrs = Vec::new();
    #[cfg(unix)]
    unsafe {
        let mut seen = HashSet::<Ipv4Addr>::new();
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cursor = ifap;
            while !cursor.is_null() {
                let ifa = &*cursor;
                let flags = ifa.ifa_flags as i32;
                let is_up = (flags & libc::IFF_UP) != 0;
                let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
                if is_up
                    && !is_loopback
                    && !ifa.ifa_addr.is_null()
                    && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET
                {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if ip.is_private() && seen.insert(ip) {
                        addrs.push(ip);
                    }
                }
                cursor = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    if addrs.is_empty() {
        addrs.push(Ipv4Addr::UNSPECIFIED);
    }
    addrs
}

#[cfg(unix)]
fn set_multicast_interface_v4(socket: &UdpSocket, bind_ip: Ipv4Addr) {
    use std::os::fd::AsRawFd;
    let addr = libc::in_addr {
        s_addr: u32::from(bind_ip).to_be(),
    };
    unsafe {
        let _ = libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&addr as *const libc::in_addr).cast(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        );
    }
}

#[cfg(not(unix))]
fn set_multicast_interface_v4(_socket: &UdpSocket, _bind_ip: Ipv4Addr) {}

async fn ssdp_probe_interface(
    bind_ip: Ipv4Addr,
    until: tokio::time::Instant,
) -> HashMap<Url, Ipv4Addr> {
    let mut locations = HashMap::new();
    let Ok(socket) = UdpSocket::bind((bind_ip, 0)).await else {
        return locations;
    };
    let _ = socket.set_multicast_ttl_v4(2);
    if !bind_ip.is_unspecified() {
        set_multicast_interface_v4(&socket, bind_ip);
    }
    let send_searches = || async {
        for target in SEARCH_TARGETS {
            let request = format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {target}\r\n\r\n"
            );
            let _ = socket
                .send_to(request.as_bytes(), "239.255.255.250:1900")
                .await;
        }
    };
    send_searches().await;
    let resend_at = tokio::time::Instant::now() + Duration::from_millis(250);
    let mut resent = false;
    let mut buffer = [0; 4096];
    while locations.len() < 16 && tokio::time::Instant::now() < until {
        let deadline = if !resent && resend_at < until {
            resend_at
        } else {
            until
        };
        match tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await {
            Ok(Ok((len, addr))) => {
                if let std::net::IpAddr::V4(peer) = addr.ip()
                    && let Some(url) = location(&buffer[..len], peer)
                {
                    locations.insert(url, peer);
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                if !resent && tokio::time::Instant::now() < until {
                    resent = true;
                    send_searches().await;
                } else {
                    break;
                }
            }
        }
    }
    locations
}

pub async fn discover(user: AuthUser) -> Result<Json<Vec<Device>>> {
    let _permit = DISCOVERY
        .try_acquire()
        .map_err(|_| invalid("DLNA discovery already in progress"))?;
    let until = tokio::time::Instant::now() + Duration::from_millis(1800);
    let interfaces = local_private_ipv4_interfaces();
    let per_iface = join_all(
        interfaces
            .into_iter()
            .map(|ip| ssdp_probe_interface(ip, until)),
    )
    .await;
    let mut locations = HashMap::new();
    for found in per_iface {
        for (url, peer) in found {
            if locations.len() >= 16 {
                break;
            }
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
    let mut seen_controls = HashSet::new();
    for (name, control, service_type, local) in found.into_iter().flatten() {
        if !seen_controls.insert(control.clone()) {
            continue;
        }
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
                service_type,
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
fn envelope(service_type: &str, action: &str, args: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{service_type}"><InstanceID>0</InstanceID>{args}</u:{action}></s:Body></s:Envelope>"#
    )
}
async fn send(client: &Client, renderer: &Renderer, action: &str, args: &str) -> Result<()> {
    let service_type = renderer.service_type.as_str();
    let response = client
        .post(renderer.control.clone())
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPACTION", format!("\"{service_type}#{action}\""))
        .body(envelope(service_type, action, args))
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
fn didl_metadata(
    chapter_id: &str,
    title: &str,
    album: &str,
    artist: &str,
    uri: &str,
    mime: &str,
) -> String {
    let esc_id = quick_xml::escape::escape(chapter_id);
    let esc_title = quick_xml::escape::escape(title);
    let esc_album = quick_xml::escape::escape(album);
    let esc_artist = quick_xml::escape::escape(artist);
    let esc_uri = quick_xml::escape::escape(uri);
    let esc_mime = quick_xml::escape::escape(mime);
    format!(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="{esc_id}" parentID="0" restricted="1"><dc:title>{esc_title}</dc:title><upnp:album>{esc_album}</upnp:album><dc:creator>{esc_artist}</dc:creator><upnp:artist>{esc_artist}</upnp:artist><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo="http-get:*:{esc_mime}:DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000">{esc_uri}</res></item></DIDL-Lite>"#
    )
}
fn transcode_format_for_dlna(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".wma") || lower.ends_with(".opus") || lower.ends_with(".ogg") {
        Some("mp3")
    } else {
        None
    }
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
            let book = state.book_repo.find_by_id(&chapter.book_id).await?;
            let port = state.config.read().await.server.port;
            let format = transcode_format_for_dlna(&chapter.path);
            let mime = if format.is_some() {
                "audio/mpeg".to_string()
            } else {
                crate::core::audio::AudioFormat::content_type(&chapter.path, None)
            };
            let uri = media_uri(
                renderer.local,
                port,
                &state.encryption_key,
                &id,
                &user.id,
                format,
            )?;
            let chapter_title = chapter
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("Audiobook");
            let book_title = book
                .as_ref()
                .and_then(|b| b.title.as_deref())
                .unwrap_or(chapter_title);
            let artist = book
                .as_ref()
                .and_then(|b| b.author.as_deref().or(b.narrator.as_deref()))
                .unwrap_or("");
            let didl = didl_metadata(&id, chapter_title, book_title, artist, uri.as_str(), &mime);
            let escaped_uri = quick_xml::escape::escape(uri.as_str());
            let escaped_didl = quick_xml::escape::escape(&didl);
            send(
                &http,
                &renderer,
                "SetAVTransportURI",
                &format!(
                    "<CurrentURI>{escaped_uri}</CurrentURI><CurrentURIMetaData>{escaped_didl}</CurrentURIMetaData>"
                ),
            )
            .await?;
            send(&http, &renderer, "Play", "<Speed>1</Speed>").await?;
            let chapter_offset_secs = chapter
                .start_time
                .filter(|&ms| ms > 0)
                .map(|ms| (ms / 1000) as u32)
                .unwrap_or(0);
            let seek_seconds = chapter_offset_secs.saturating_add(cmd.position.unwrap_or(0));
            if seek_seconds > 0 {
                let time = format!(
                    "{:02}:{:02}:{:02}",
                    seek_seconds / 3600,
                    (seek_seconds / 60) % 60,
                    seek_seconds % 60
                );
                let seek_args = format!("<Unit>REL_TIME</Unit><Target>{time}</Target>");
                // Give the renderer a brief moment to leave TRANSITIONING before seeking.
                tokio::time::sleep(Duration::from_millis(350)).await;
                if send(&http, &renderer, "Seek", &seek_args).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let _ = send(&http, &renderer, "Seek", &seek_args).await;
                }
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
