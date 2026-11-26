//! The GIF relay over iroh, as the app reaches it.

use iroh::endpoint::presets;
use iroh::{Endpoint, RelayMode};
use selfchat_gif_relay::limits::Limits;
use selfchat_gif_relay::{Config, GifRelay, FEATURE};
use selfchat_proto::dm::{decode_frame_body, encode_frame};
use selfchat_proto::identity::{DeviceKey, RecoveryWords};
use selfchat_proto::node::{self, ErrorCode, MailboxRequest, MailboxResponse};

async fn ask(app: &Endpoint, relay: &GifRelay, req: &MailboxRequest) -> MailboxResponse {
    let conn = app.connect(relay.addr(), node::ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&encode_frame(req).unwrap()).await.unwrap();
    send.finish().unwrap();
    let buf = recv.read_to_end(node::PART_BYTES * 2).await.unwrap();
    decode_frame_body(&buf[4..]).unwrap()
}

#[tokio::test]
async fn an_app_searches_until_its_limit() {
    let relay = GifRelay::start(Config {
        // No GIF service: searches fail, but are still counted.
        services: vec![],
        limits: Limits { searches_per_account: 1, ..Limits::default() },
        cache_bytes: 0,
        secret: rand::random(),
        relays: false,
        dht: false,
        port: 0,
        localhost_only: true,
    })
    .await
    .unwrap();

    let device = DeviceKey::generate();
    let cert = RecoveryWords::generate().identity().certify(&device, 1);
    let app = Endpoint::builder(presets::Minimal)
        .secret_key(iroh::SecretKey::from_bytes(&device.to_bytes()))
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();

    let MailboxResponse::Info { features, .. } = ask(&app, &relay, &MailboxRequest::Info).await else { panic!() };
    assert!(features.iter().any(|f| f == FEATURE));

    let search = MailboxRequest::GifSearch { cert, query: "cats".into(), page: 1 };
    let first = ask(&app, &relay, &search).await;
    assert!(matches!(first, MailboxResponse::Error { code: None, .. }), "{first:?}");
    let second = ask(&app, &relay, &search).await;
    assert!(
        matches!(&second, MailboxResponse::Error { code: Some(ErrorCode::RateLimited), message, .. } if message.starts_with("Too many GIF searches")),
        "{second:?}"
    );

    app.close().await;
    relay.shutdown().await;
}
