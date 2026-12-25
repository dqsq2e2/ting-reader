use super::*;

#[test]
fn renderer_description_is_bound_to_the_announcing_device() {
    let peer = Ipv4Addr::new(192, 168, 1, 20);
    let reply = format!(
        "HTTP/1.1 200 OK\r\nST: {TARGET}\r\nLOCATION: http://192.168.1.20:1234/upnp/info.xml\r\n"
    );
    let url = location(reply.as_bytes(), peer).unwrap();
    assert!(location(reply.as_bytes(), Ipv4Addr::new(192, 168, 1, 21)).is_none());
    let xml = format!(
        r#"<root xmlns="urn:schemas-upnp-org:device-1-0"><device><friendlyName>Speaker &amp; TV</friendlyName><deviceType>{TARGET}</deviceType><serviceList><service><serviceType>{TRANSPORT}</serviceType><controlURL>control</controlURL></service></serviceList></device></root>"#
    );
    let (name, endpoint) = parse_device(xml.as_bytes(), &url, peer).unwrap();
    assert_eq!(name, "Speaker & TV");
    assert_eq!(endpoint.as_str(), "http://192.168.1.20:1234/upnp/control");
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
