//! The selfchat GIF relay: GIF search for apps without a key of their own.
//!
//! It answers the GIF requests a mailbox server answers
//! ([`MailboxRequest::GifSearch`] and [`MailboxRequest::GifGet`], over
//! iroh on the mailbox's [`node::ALPN`]), so the app reaches it the way it
//! reaches a mailbox server, by its address (its iroh id). It does nothing
//! else: every other request is refused.
//!
//! Each request carries the device's certificate, and the connection proves
//! the device holds its key, so the GIF relay can count searches per
//! account. It also counts per address, so making new accounts doesn't get
//! round the limit. It keeps no record of searches, accounts or addresses:
//! only the counts in memory for the hour they cover, and totals in the log.

pub mod limits;

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{presets, Connection, RecvStream};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, TransportAddr};
use iroh_mainline_address_lookup::DhtAddressLookup;
use selfchat_gifs::{GifError, GifService, Gifs};
use selfchat_proto::dm::{decode_frame_body, encode_bytes, encode_frame, frame_len, MAX_FRAME};
use selfchat_proto::identity::{DeviceCert, IdentityId};
use selfchat_proto::node::{self, ErrorCode, MailboxRequest, MailboxResponse};
use tokio::task::JoinHandle;

use crate::limits::{Kind, Limiter, Limits};

/// What this GIF relay can do, in its answer to [`MailboxRequest::Info`].
/// `gifRelay` tells the app it's a GIF relay, not a mailbox server.
pub const FEATURE: &str = "gifRelay";

/// How the GIF relay runs.
#[derive(Debug, Clone)]
pub struct Config {
    /// The GIF services to search, with their keys: KLIPY, GIPHY or both.
    pub services: Vec<GifService>,
    pub limits: Limits,
    /// Fetched GIFs kept in memory, in bytes.
    pub cache_bytes: usize,
    /// Its iroh key, which its address comes from: keep it to keep the address.
    pub secret: [u8; 32],
    /// Reachable through iroh's public relays when a device can't connect
    /// directly.
    pub relays: bool,
    /// Publishes its address to the Mainline DHT, so apps find it by its id.
    pub dht: bool,
    /// The UDP port to listen on, so it can be opened in a firewall (0:
    /// any free port).
    pub port: u16,
    /// Listens only on localhost (tests).
    pub localhost_only: bool,
}

/// Totals since the last report, for the hourly log line.
#[derive(Default)]
struct Counts {
    searches: AtomicU64,
    gifs: AtomicU64,
    refused: AtomicU64,
}

/// The part of the GIF relay that answers requests.
pub struct Relay {
    gifs: Gifs,
    limiter: Limiter,
    providers: Vec<String>,
    counts: Counts,
}

impl Relay {
    pub fn new(services: Vec<GifService>, limits: Limits, cache_bytes: usize) -> Self {
        let providers = services.iter().map(|s| s.provider.name().to_lowercase()).collect();
        let options = selfchat_gifs::Options {
            user_agent: "selfchat-gif-relay".into(),
            // Many people search at once: remember more of what they found.
            remembered: 50_000,
            cache_bytes,
            ..Default::default()
        };
        Self { gifs: Gifs::with_options(services, options), limiter: Limiter::new(limits), providers, counts: Counts::default() }
    }

    /// What it answers [`MailboxRequest::Info`] with.
    pub fn features(&self) -> Vec<String> {
        let mut f = vec!["gifs".to_owned(), FEATURE.to_owned()];
        f.extend(self.providers.iter().map(|p| format!("gifs={p}")));
        f
    }

    /// Answers one request from the device `remote` (its iroh id), which
    /// connected from `address` when that's known.
    pub async fn handle(&self, remote: &str, address: Option<IpAddr>, req: MailboxRequest) -> MailboxResponse {
        match self.answer(remote, address, req).await {
            Ok(r) => r,
            Err(Refusal::Limit(wait)) => {
                self.counts.refused.fetch_add(1, Ordering::Relaxed);
                let n = limits::minutes(wait);
                MailboxResponse::Error {
                    message: format!("Too many GIF searches. Try again in {n} minute{}.", if n == 1 { "" } else { "s" }),
                    retry: false,
                    code: Some(ErrorCode::RateLimited),
                }
            }
            Err(Refusal::BadCert) => error("This device's certificate isn't valid.", None),
            Err(Refusal::NotGifs) => error("This is a GIF relay: it only searches GIFs.", Some(ErrorCode::NotAllowed)),
            Err(Refusal::Gifs(e)) => error(&e.to_string(), None),
        }
    }

    async fn answer(&self, remote: &str, address: Option<IpAddr>, req: MailboxRequest) -> Result<MailboxResponse, Refusal> {
        Ok(match req {
            MailboxRequest::Info => MailboxResponse::Info {
                protocol: selfchat_proto::PROTOCOL_VERSION,
                version: env!("CARGO_PKG_VERSION").into(),
                paired: false,
                features: self.features(),
            },
            MailboxRequest::GifSearch { cert, query, page } => {
                check_cert(&cert, remote)?;
                self.limiter.take(Kind::Search, &cert.identity, address).map_err(Refusal::Limit)?;
                self.counts.searches.fetch_add(1, Ordering::Relaxed);
                let (gifs, next) = self.gifs.search(&query, page).await?;
                MailboxResponse::Gifs { gifs, next }
            }
            MailboxRequest::GifGet { cert, id, preview, offset } => {
                check_cert(&cert, remote)?;
                // Later parts come from what the first one fetched; only a
                // GIF no longer kept is fetched again, and counted again.
                let cached = if offset > 0 { self.gifs.cached_part(&id, preview, offset, node::PART_BYTES).ok() } else { None };
                let (data, total) = match cached {
                    Some(part) => part,
                    None => {
                        self.limiter.take(Kind::Gif, &cert.identity, address).map_err(Refusal::Limit)?;
                        self.counts.gifs.fetch_add(1, Ordering::Relaxed);
                        self.gifs.part(&id, preview, offset, node::PART_BYTES).await?
                    }
                };
                MailboxResponse::Part { data: encode_bytes(&data), total, updated_at: None }
            }
            _ => return Err(Refusal::NotGifs),
        })
    }

    /// Writes the totals since the last report to the log, and starts again.
    fn report(&self) {
        let take = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
        let (searches, gifs, refused) = (take(&self.counts.searches), take(&self.counts.gifs), take(&self.counts.refused));
        tracing::info!(searches, gifs, refused, "in the last hour");
    }
}

enum Refusal {
    Limit(Duration),
    BadCert,
    NotGifs,
    Gifs(GifError),
}

impl From<GifError> for Refusal {
    fn from(e: GifError) -> Self {
        Self::Gifs(e)
    }
}

fn error(message: &str, code: Option<ErrorCode>) -> MailboxResponse {
    MailboxResponse::Error { message: message.to_owned(), retry: false, code }
}

/// The certificate must verify and name the device that connected.
fn check_cert(cert: &DeviceCert, remote: &str) -> Result<(), Refusal> {
    if cert.verify() && cert.device == remote {
        Ok(())
    } else {
        Err(Refusal::BadCert)
    }
}

/// An iroh id as the address people paste into the app (base64url).
pub fn address(id: &iroh::EndpointId) -> String {
    IdentityId(*id.as_bytes()).encode()
}

/// The address a key gives.
pub fn address_of(secret: &[u8; 32]) -> String {
    address(&SecretKey::from_bytes(secret).public())
}

/// Open connections, in all.
const MAX_CONNECTIONS: usize = 4096;
/// Open connections from one device.
const MAX_CONNECTIONS_PER_PEER: usize = 4;
/// Requests one connection may have in progress at once.
const MAX_STREAMS_PER_CONNECTION: usize = 16;
/// How long a request may take to arrive.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection with no new request for this long is closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// How often the totals are logged.
const REPORT_EVERY: Duration = Duration::from_secs(60 * 60);

/// A running GIF relay.
pub struct GifRelay {
    endpoint: Endpoint,
    tasks: Vec<JoinHandle<()>>,
}

impl GifRelay {
    pub async fn start(cfg: Config) -> std::io::Result<Self> {
        let io = |e: &dyn std::fmt::Display| std::io::Error::other(e.to_string());
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::from_bytes(&cfg.secret))
            .alpns(vec![node::ALPN.to_vec()])
            .relay_mode(if cfg.relays { iroh::endpoint::default_relay_mode() } else { RelayMode::Disabled });
        if cfg.localhost_only {
            builder = builder.clear_ip_transports().bind_addr("127.0.0.1:0").map_err(|e| io(&e))?;
        } else if cfg.port != 0 {
            // IPv6 only where the machine has it.
            let v6 = iroh::endpoint::BindOpts::default().set_is_required(false);
            builder = builder
                .clear_ip_transports()
                .bind_addr(std::net::SocketAddr::from(([0, 0, 0, 0], cfg.port)))
                .map_err(|e| io(&e))?
                .bind_addr_with_opts(std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, cfg.port)), v6)
                .map_err(|e| io(&e))?;
        }
        if cfg.dht {
            builder = builder.address_lookup(DhtAddressLookup::builder());
        }
        let endpoint = builder.bind().await.map_err(|e| io(&e))?;
        let relay = Arc::new(Relay::new(cfg.services, cfg.limits, cfg.cache_bytes));
        let r = relay.clone();
        let tasks = vec![
            tokio::spawn(accept_loop(endpoint.clone(), relay)),
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(REPORT_EVERY).await;
                    r.report();
                }
            }),
        ];
        Ok(Self { endpoint, tasks })
    }

    /// The address apps use to reach it.
    pub fn address(&self) -> String {
        address(&self.endpoint.id())
    }

    /// Where it can be reached now, for tests that connect directly.
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    pub async fn shutdown(self) {
        for t in self.tasks {
            t.abort();
        }
        self.endpoint.close().await;
    }
}

/// Open connections by device, so one can't hold them all.
#[derive(Default)]
struct Peers(std::sync::Mutex<std::collections::HashMap<String, usize>>);

impl Peers {
    fn enter(&self, peer: &str) -> bool {
        let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let n = m.entry(peer.to_owned()).or_default();
        if *n >= MAX_CONNECTIONS_PER_PEER {
            return false;
        }
        *n += 1;
        true
    }

    fn leave(&self, peer: &str) {
        let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = m.get_mut(peer) {
            *n -= 1;
            if *n == 0 {
                m.remove(peer);
            }
        }
    }
}

async fn accept_loop(endpoint: Endpoint, relay: Arc<Relay>) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let peers = Arc::new(Peers::default());
    while let Some(incoming) = endpoint.accept().await {
        // Full: refuse rather than queue.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let relay = relay.clone();
        let peers = peers.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let conn = match tokio::time::timeout(REQUEST_TIMEOUT, incoming).await {
                Ok(Ok(conn)) => conn,
                Ok(Err(e)) => return tracing::debug!(error = %e, "incoming connection failed"),
                Err(_) => return,
            };
            let peer = address(&conn.remote_id());
            if !peers.enter(&peer) {
                conn.close(0u32.into(), b"too many connections");
                return;
            }
            serve(conn, relay).await;
            peers.leave(&peer);
        });
    }
}

/// The device's own address, when it's connected directly rather than
/// through a relay (which hides it). Asked again for each request, since a
/// connection that starts through a relay usually goes direct soon after.
fn direct_address(conn: &Connection) -> Option<IpAddr> {
    conn.paths().iter().find_map(|p| match p.remote_addr() {
        TransportAddr::Ip(addr) => Some(addr.ip()),
        _ => None,
    })
}

async fn read_frame(recv: &mut RecvStream) -> Option<Vec<u8>> {
    let buf = recv.read_to_end(MAX_FRAME + 4).await.ok()?;
    let len = frame_len(buf.get(..4)?.try_into().ok()?).ok()?;
    (buf.len() == 4 + len).then(|| buf[4..].to_vec())
}

async fn serve(conn: Connection, relay: Arc<Relay>) {
    let remote = address(&conn.remote_id());
    let streams = Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS_PER_CONNECTION));
    while let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(IDLE_TIMEOUT, conn.accept_bi()).await {
        // A request waits here while the connection has too many going.
        let Ok(permit) = streams.clone().acquire_owned().await else { break };
        let relay = relay.clone();
        let remote = remote.clone();
        let from = direct_address(&conn);
        tokio::spawn(async move {
            let _permit = permit;
            let request = tokio::time::timeout(REQUEST_TIMEOUT, read_frame(&mut recv)).await.ok().flatten();
            let response = match request.and_then(|b| decode_frame_body::<MailboxRequest>(&b).ok()) {
                Some(req) => relay.handle(&remote, from, req).await,
                None => error("Couldn't read that request.", None),
            };
            if let Ok(frame) = encode_frame(&response) {
                let _ = send.write_all(&frame).await;
                let _ = send.finish();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use selfchat_proto::identity::{DeviceKey, RecoveryWords};

    fn device() -> (DeviceCert, String) {
        let device = DeviceKey::generate();
        let cert = RecoveryWords::generate().identity().certify(&device, 1);
        let remote = device.public().encode();
        (cert, remote)
    }

    fn limits(searches_per_account: u32, searches_per_address: u32) -> Limits {
        Limits { searches_per_account, searches_per_address, ..Limits::default() }
    }

    #[tokio::test]
    async fn says_it_is_a_gif_relay() {
        let relay = Relay::new(vec![GifService::klipy("k")], Limits::default(), 0);
        let MailboxResponse::Info { paired, features, .. } = relay.handle("x", None, MailboxRequest::Info).await else { panic!() };
        assert!(!paired);
        assert_eq!(features, ["gifs", FEATURE, "gifs=klipy"]);
    }

    #[tokio::test]
    async fn only_answers_gif_requests() {
        let relay = Relay::new(vec![], Limits::default(), 0);
        let (cert, remote) = device();
        let r = relay.handle(&remote, None, MailboxRequest::Status { cert }).await;
        assert!(matches!(r, MailboxResponse::Error { code: Some(ErrorCode::NotAllowed), .. }), "{r:?}");
    }

    #[tokio::test]
    async fn the_certificate_must_be_the_connected_devices() {
        let relay = Relay::new(vec![], Limits::default(), 0);
        let (cert, _) = device();
        let (_, someone_else) = device();
        let r = relay.handle(&someone_else, None, MailboxRequest::GifSearch { cert, query: "cats".into(), page: 1 }).await;
        assert!(matches!(&r, MailboxResponse::Error { message, .. } if message.contains("certificate")), "{r:?}");
    }

    #[tokio::test]
    async fn over_the_limit_it_says_when_to_try_again() {
        // No GIF service: searches fail, but still count.
        let relay = Relay::new(vec![], limits(1, 0), 0);
        let (cert, remote) = device();
        let search = || MailboxRequest::GifSearch { cert: cert.clone(), query: "cats".into(), page: 1 };
        let first = relay.handle(&remote, None, search()).await;
        assert!(matches!(&first, MailboxResponse::Error { code: None, .. }), "{first:?}");
        let MailboxResponse::Error { message, code, retry } = relay.handle(&remote, None, search()).await else { panic!() };
        assert_eq!(code, Some(ErrorCode::RateLimited));
        assert!(!retry);
        assert_eq!(message, "Too many GIF searches. Try again in 60 minutes.");
    }

    #[tokio::test]
    async fn new_accounts_from_one_address_share_its_limit() {
        let relay = Relay::new(vec![], limits(10, 1), 0);
        let home: IpAddr = "192.0.2.7".parse().unwrap();
        for (i, (cert, remote)) in [device(), device()].into_iter().enumerate() {
            let r = relay.handle(&remote, Some(home), MailboxRequest::GifSearch { cert, query: String::new(), page: 1 }).await;
            let limited = matches!(r, MailboxResponse::Error { code: Some(ErrorCode::RateLimited), .. });
            assert_eq!(limited, i == 1, "{r:?}");
        }
    }

    #[tokio::test]
    async fn gifs_not_from_a_search_are_not_fetched() {
        let relay = Relay::new(vec![GifService::klipy("k")], Limits::default(), 0);
        let (cert, remote) = device();
        let r = relay.handle(&remote, None, MailboxRequest::GifGet { cert, id: "klipy-1".into(), preview: true, offset: 0 }).await;
        assert!(matches!(r, MailboxResponse::Error { code: None, .. }), "{r:?}");
    }

    #[test]
    fn the_address_comes_from_the_key() {
        let secret = [7u8; 32];
        assert_eq!(address_of(&secret), address_of(&secret));
        assert_ne!(address_of(&secret), address_of(&[8u8; 32]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_of_requests_at_once_gets_only_what_the_limit_allows() {
        // No GIF service: each search fails, but counts. 3 allowed of 50.
        let relay = Arc::new(Relay::new(vec![], limits(3, 0), 0));
        let (cert, remote) = device();
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let (relay, cert, remote) = (relay.clone(), cert.clone(), remote.clone());
            set.spawn(async move { relay.handle(&remote, None, MailboxRequest::GifSearch { cert, query: "cats".into(), page: 1 }).await });
        }
        let mut limited = 0;
        while let Some(r) = set.join_next().await {
            if matches!(r.unwrap(), MailboxResponse::Error { code: Some(ErrorCode::RateLimited), .. }) {
                limited += 1;
            }
        }
        assert_eq!(limited, 47);
    }
}
