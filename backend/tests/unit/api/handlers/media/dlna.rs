use super::*;

#[test]
fn renderer_description_is_bound_to_the_announcing_device() {
    let peer = Ipv4Addr::new(192, 168, 1, 20);
    let reply = format!(
        "HTTP/1.1 200 OK\r\nST: {TARGET}\r\nLOCATION: http://192.168.1.20:1234/upnp/info.xml\r\n"
    );
    let url = location(reply.as_bytes(), peer).unwrap();
    assert!(location(reply.as_bytes(), Ipv4Addr::new(192, 168, 1, 21)).is_none());
    let av_reply = format!(
        "HTTP/1.1 200 OK\r\nST: {TRANSPORT}\r\nLOCATION: http://192.168.1.20:1234/upnp/info.xml\r\n"
    );
    assert!(location(av_reply.as_bytes(), peer).is_some());
    let xml = format!(
        r#"<root xmlns="urn:schemas-upnp-org:device-1-0"><device><friendlyName>Speaker &amp; TV</friendlyName><deviceType>{TARGET}</deviceType><serviceList><service><serviceType>{TRANSPORT}</serviceType><controlURL>control</controlURL></service></serviceList></device></root>"#
    );
    let (name, endpoint, service_type) = parse_device(xml.as_bytes(), &url, peer).unwrap();
    assert_eq!(name, "Speaker & TV");
    assert_eq!(endpoint.as_str(), "http://192.168.1.20:1234/upnp/control");
    assert_eq!(service_type, TRANSPORT);
    assert!(
        parse_device(
            xml.replace(">control<", ">http://192.168.1.21/<")
                .as_bytes(),
            &url,
            peer
        )
        .is_none()
    );
}

#[test]
fn nested_renderer_and_didl_metadata_are_supported() {
    let peer = Ipv4Addr::new(192, 168, 1, 30);
    let url = Url::parse("http://192.168.1.30:49152/description.xml").unwrap();
    let xml = r#"<root xmlns="urn:schemas-upnp-org:device-1-0"><device><friendlyName>Smart Speaker</friendlyName><deviceType>urn:schemas-upnp-org:device:Basic:1</deviceType><deviceList><device><friendlyName>XiaoAi Renderer</friendlyName><deviceType>urn:schemas-upnp-org:device:MediaRenderer:2</deviceType><serviceList><service><serviceType>urn:schemas-upnp-org:service:AVTransport:2</serviceType><controlURL>/upnp/control/AVTransport1</controlURL></service></serviceList></device></deviceList></device></root>"#;
    let (name, endpoint, service_type) = parse_device(xml.as_bytes(), &url, peer).unwrap();
    assert_eq!(name, "XiaoAi Renderer");
    assert_eq!(
        endpoint.as_str(),
        "http://192.168.1.30:49152/upnp/control/AVTransport1"
    );
    assert_eq!(service_type, "urn:schemas-upnp-org:service:AVTransport:2");

    let didl = didl_metadata(
        "ch-1",
        "Chapter 1 & Intro",
        "Book <Title>",
        "Author",
        "http://192.168.1.10:3000/api/v1/public/media/ch-1?a=1&b=2",
        "audio/mpeg",
    );
    assert!(didl.contains("object.item.audioItem.musicTrack"));
    assert!(didl.contains("http-get:*:audio/mpeg:DLNA.ORG_OP=01"));
    assert!(didl.contains("Chapter 1 &amp; Intro"));
    assert!(didl.contains("Book &lt;Title&gt;"));
}

#[test]
fn cast_uri_carries_only_a_chapter_signature() {
    let key = [1; 32];
    let url = media_uri(
        Ipv4Addr::new(192, 168, 1, 10),
        3000,
        &key,
        "chapter 1",
        "reader",
        Some("mp3"),
    )
    .unwrap();
    let params: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(url.path(), "/api/v1/public/media/chapter%201");
    assert!(!params.contains_key("token"));
    assert_eq!(
        params["signature"],
        sign_media_stream_request(
            &key,
            "chapter 1",
            params["expires"].parse().unwrap(),
            "reader",
            Some("mp3"),
            None,
            false
        )
    );
}

#[tokio::test]
async fn renderer_accepts_a_soap_play_command() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let renderer = Renderer {
        control: Url::parse(&format!(
            "http://{}/control",
            listener.local_addr().unwrap()
        ))
        .unwrap(),
        service_type: TRANSPORT.into(),
        user: "reader".into(),
        local: Ipv4Addr::LOCALHOST,
        created: Instant::now(),
    };
    let router = axum::Router::new().route(
        "/control",
        axum::routing::post(|headers: axum::http::HeaderMap, body: String| async move {
            assert_eq!(headers["soapaction"], format!("\"{TRANSPORT}#Play\""));
            assert!(body.contains("<InstanceID>0</InstanceID><Speed>1</Speed>"));
            StatusCode::OK
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    send(&client().unwrap(), &renderer, "Play", "<Speed>1</Speed>")
        .await
        .unwrap();
    task.abort();
}
