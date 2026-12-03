//! GIF search: asks the GIF service (KLIPY or GIPHY, with a key) and
//! fetches the GIFs itself.
//!
//! One copy, used by everything that searches GIFs: the mailbox server
//! (selfchat/mailbox-server) for its owners and their friends, the GIF relay in
//! this repository for apps without a key of their own, and the app when
//! someone chooses to search directly with their own key.
//!
//! Whoever runs it, the GIF service sees that server's address and one id
//! for all of its searches ([`Gifs`] makes a random one), never the person
//! searching, their device or who they chat with. Results are remembered for
//! a while so a device can fetch the GIFs it was shown, by id: a server
//! never fetches an address a device gives it, only the GIF service's own.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use selfchat_proto::node::Gif;

/// Which GIF service a key is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GifProvider {
    Klipy,
    Giphy,
}

impl GifProvider {
    /// Its name, as people see it ("Powered by …").
    pub fn name(self) -> &'static str {
        match self {
            Self::Klipy => "KLIPY",
            Self::Giphy => "GIPHY",
        }
    }
}

/// A GIF service and its key.
#[derive(Clone)]
pub struct GifService {
    pub provider: GifProvider,
    pub key: String,
}

impl GifService {
    pub fn klipy(key: impl Into<String>) -> Self {
        Self { provider: GifProvider::Klipy, key: key.into() }
    }

    pub fn giphy(key: impl Into<String>) -> Self {
        Self { provider: GifProvider::Giphy, key: key.into() }
    }
}

// The key stays out of logs.
impl std::fmt::Debug for GifService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GifService").field("provider", &self.provider).finish_non_exhaustive()
    }
}

/// Why a search or a GIF failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GifError {
    #[error("The GIF service didn't answer. Try again in a moment.")]
    Service,
    /// Not from the last searches, or (for [`Gifs::cached_part`]) not
    /// fetched yet.
    #[error("That GIF isn't from a recent search. Search again.")]
    NotFound,
    #[error("That GIF is too big.")]
    TooLarge,
}

pub type Result<T> = std::result::Result<T, GifError>;

/// How much a [`Gifs`] remembers, and for how long.
#[derive(Debug, Clone)]
pub struct Options {
    /// Sent to the GIF service as the user agent.
    pub user_agent: String,
    /// GIFs remembered from searches (so they can be fetched by id), newest
    /// kept.
    pub remembered: usize,
    /// Fetched GIFs kept in memory, in bytes, so a GIF many people see
    /// (trending ones, say) is fetched from the service once.
    pub cache_bytes: usize,
    /// How long a fetched GIF is kept.
    pub cache_for: Duration,
    /// How long a page of trending GIFs is kept before asking the service
    /// again. Searches for words aren't kept.
    pub trending_for: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            user_agent: "selfchat".into(),
            remembered: 2000,
            cache_bytes: 32 * 1024 * 1024,
            cache_for: Duration::from_secs(60 * 60),
            trending_for: Duration::from_secs(10 * 60),
        }
    }
}

/// GIFs per search page.
pub const PER_PAGE: u32 = 24;
/// Searches longer than this are cut.
const MAX_QUERY: usize = 50;
/// The largest GIF fetched.
pub const MAX_GIF_BYTES: usize = 15 * 1024 * 1024;

#[derive(Clone)]
struct Found {
    preview: String,
    full: String,
}

/// One service's page of trending GIFs, kept for [`Options::trending_for`].
struct Trending {
    at: Instant,
    gifs: Vec<Gif>,
    found: Vec<(String, Found)>,
    more: bool,
}

/// Makes concurrent identical work happen once: the first caller for a key
/// does it, and everyone who arrives while it runs waits for that answer.
/// If the first caller is cancelled, one of the waiters takes over.
struct Flights<V>(Mutex<HashMap<String, Arc<tokio::sync::OnceCell<V>>>>);

impl<V> Default for Flights<V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<V: Clone> Flights<V> {
    async fn run<F: Future<Output = V>>(&self, key: &str, work: F) -> V {
        let cell = self.0.lock().unwrap_or_else(|p| p.into_inner()).entry(key.to_owned()).or_default().clone();
        let value = cell.get_or_init(|| work).await.clone();
        // Done: the next caller starts afresh (and finds the answer kept).
        let mut flights = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if flights.get(key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
            flights.remove(key);
        }
        value
    }
}

/// A GIF service client: searches and fetches GIFs, remembering what it found.
pub struct Gifs {
    /// One or both services; with both, each search asks both and mixes
    /// the answers.
    services: Vec<GifService>,
    options: Options,
    http: reqwest::Client,
    /// One id for everyone searching through this, so the service can't
    /// tell people apart.
    customer: String,
    found: Mutex<(HashMap<String, Found>, VecDeque<String>)>,
    trending: Mutex<HashMap<(GifProvider, u32), Trending>>,
    cache: Mutex<ByteCache>,
    /// Searches and GIF fetches under way, so the same one asked for by many
    /// at once goes to the GIF service once.
    searching: Flights<Result<(Vec<Gif>, bool)>>,
    fetching: Flights<Result<Arc<Vec<u8>>>>,
    /// Where KLIPY searches go (changed only by tests).
    klipy_base: String,
}

impl Gifs {
    pub fn new(service: GifService) -> Self {
        Self::with(vec![service])
    }

    /// Searches every service given (KLIPY and GIPHY, say) together.
    pub fn with(services: Vec<GifService>) -> Self {
        Self::with_options(services, Options::default())
    }

    pub fn with_options(services: Vec<GifService>, options: Options) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(options.user_agent.clone())
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            services,
            http,
            customer: hex::encode(rand::random::<[u8; 16]>()),
            found: Mutex::default(),
            trending: Mutex::default(),
            cache: Mutex::new(ByteCache::new(options.cache_bytes, options.cache_for)),
            searching: Flights::default(),
            fetching: Flights::default(),
            klipy_base: "https://api.klipy.com/api/v1".into(),
            options,
        }
    }

    /// Which services this searches.
    pub fn providers(&self) -> Vec<GifProvider> {
        self.services.iter().map(|s| s.provider).collect()
    }

    /// GIFs for `query` (trending when empty), and the next page if any.
    /// With more than one service, their answers are mixed one by one, and
    /// a service that fails is left out unless they all do.
    pub async fn search(&self, query: &str, page: u32) -> Result<(Vec<Gif>, Option<u32>)> {
        let query: String = query.trim().chars().take(MAX_QUERY).collect();
        let page = page.max(1);
        let answers = futures_util::future::join_all(self.services.iter().map(|s| self.search_one(s, &query, page))).await;
        let mut lists: Vec<Vec<Gif>> = Vec::new();
        let mut more = false;
        let mut failed = None;
        for a in answers {
            match a {
                Ok((gifs, m)) => {
                    lists.push(gifs);
                    more |= m;
                }
                Err(e) => failed = Some(e),
            }
        }
        if lists.is_empty() {
            return Err(failed.unwrap_or(GifError::Service));
        }
        Ok((mix(lists), more.then_some(page + 1)))
    }

    async fn search_one(&self, service: &GifService, query: &str, page: u32) -> Result<(Vec<Gif>, bool)> {
        // The same search asked at once is asked of the service once.
        let key = format!("{}\n{page}\n{query}", service.provider.name());
        self.searching.run(&key, self.ask_service(service, query, page)).await
    }

    async fn ask_service(&self, service: &GifService, query: &str, page: u32) -> Result<(Vec<Gif>, bool)> {
        let trending = query.is_empty();
        if trending {
            let kept = {
                let t = self.trending.lock().unwrap_or_else(|p| p.into_inner());
                t.get(&(service.provider, page))
                    .filter(|t| t.at.elapsed() < self.options.trending_for)
                    .map(|t| (t.gifs.clone(), t.found.clone(), t.more))
            };
            if let Some((gifs, found, more)) = kept {
                self.remember(found);
                return Ok((gifs, more));
            }
        }
        let req = match service.provider {
            GifProvider::Klipy => {
                let base = format!("{}/{}/gifs", self.klipy_base, service.key);
                let req = if trending {
                    self.http.get(format!("{base}/trending"))
                } else {
                    self.http.get(format!("{base}/search")).query(&[("q", query)])
                };
                req.query(&[
                    ("page", page.to_string()),
                    ("per_page", PER_PAGE.to_string()),
                    ("customer_id", self.customer.clone()),
                    ("content_filter", "medium".into()),
                ])
            }
            GifProvider::Giphy => {
                let req = if trending {
                    self.http.get("https://api.giphy.com/v1/gifs/trending")
                } else {
                    self.http.get("https://api.giphy.com/v1/gifs/search").query(&[("q", query)])
                };
                req.query(&[
                    ("api_key", service.key.clone()),
                    ("limit", PER_PAGE.to_string()),
                    ("offset", ((page - 1) * PER_PAGE).to_string()),
                    ("rating", "pg-13".into()),
                    ("random_id", self.customer.clone()),
                ])
            }
        };
        let body: serde_json::Value = req
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(gif_error)?
            .json()
            .await
            .map_err(gif_error)?;
        let (gifs, found, more) = match service.provider {
            GifProvider::Klipy => parse_klipy(&body),
            GifProvider::Giphy => parse_giphy(&body),
        };
        if trending && !self.options.trending_for.is_zero() {
            let mut t = self.trending.lock().unwrap_or_else(|p| p.into_inner());
            t.retain(|_, t| t.at.elapsed() < self.options.trending_for);
            t.insert((service.provider, page), Trending { at: Instant::now(), gifs: gifs.clone(), found: found.clone(), more });
        }
        self.remember(found);
        Ok((gifs, more))
    }

    fn remember(&self, found: Vec<(String, Found)>) {
        let mut f = self.found.lock().unwrap_or_else(|p| p.into_inner());
        for (id, item) in found {
            if f.0.insert(id.clone(), item).is_none() {
                f.1.push_back(id);
            }
        }
        while f.1.len() > self.options.remembered {
            if let Some(old) = f.1.pop_front() {
                f.0.remove(&old);
            }
        }
    }

    fn url(&self, id: &str, preview: bool) -> Result<String> {
        let f = self.found.lock().unwrap_or_else(|p| p.into_inner());
        let found = f.0.get(id).ok_or(GifError::NotFound)?;
        Ok(if preview { found.preview.clone() } else { found.full.clone() })
    }

    /// Part of a GIF from the searches, from `offset`, and its whole size.
    /// Fetched from the service unless it's still kept from before.
    pub async fn part(&self, id: &str, preview: bool, offset: u64, max: usize) -> Result<(Vec<u8>, u64)> {
        let url = self.url(id, preview)?;
        let bytes = self.fetch(&url).await?;
        Ok(slice(&bytes, offset, max))
    }

    /// [`Self::part`] only from what's already fetched: for later parts,
    /// which must never make the server fetch the GIF again.
    pub fn cached_part(&self, id: &str, preview: bool, offset: u64, max: usize) -> Result<(Vec<u8>, u64)> {
        let url = self.url(id, preview)?;
        let bytes = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(&url).ok_or(GifError::NotFound)?;
        Ok(slice(&bytes, offset, max))
    }

    async fn fetch(&self, url: &str) -> Result<Arc<Vec<u8>>> {
        if !gif_host(url) {
            return Err(GifError::NotFound);
        }
        self.fetching.run(url, self.fetch_kept(url)).await
    }

    /// The GIF from the cache, or fetched and kept. Only one runs at a time
    /// for an address (see `fetching`), and the cache is looked at again
    /// first, in case the one before it just kept it.
    async fn fetch_kept(&self, url: &str) -> Result<Arc<Vec<u8>>> {
        if let Some(b) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(url) {
            return Ok(b);
        }
        let mut res = self.http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(gif_error)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(gif_error)? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_GIF_BYTES {
                return Err(GifError::TooLarge);
            }
        }
        let bytes = Arc::new(bytes);
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).put(url, bytes.clone());
        Ok(bytes)
    }
}

fn slice(bytes: &[u8], offset: u64, max: usize) -> (Vec<u8>, u64) {
    let total = bytes.len() as u64;
    let start = offset.min(total) as usize;
    let end = start.saturating_add(max).min(bytes.len());
    (bytes[start..end].to_vec(), total)
}

/// Fetched GIFs, least recently used dropped first, within a byte budget
/// and a time limit.
struct ByteCache {
    budget: usize,
    keep_for: Duration,
    used: usize,
    items: VecDeque<(String, Arc<Vec<u8>>, Instant)>,
}

impl ByteCache {
    fn new(budget: usize, keep_for: Duration) -> Self {
        Self { budget, keep_for, used: 0, items: VecDeque::new() }
    }

    fn get(&mut self, url: &str) -> Option<Arc<Vec<u8>>> {
        self.expire();
        let i = self.items.iter().position(|(u, ..)| u == url)?;
        let item = self.items.remove(i)?;
        let bytes = item.1.clone();
        self.items.push_back(item);
        Some(bytes)
    }

    fn put(&mut self, url: &str, bytes: Arc<Vec<u8>>) {
        if let Some(i) = self.items.iter().position(|(u, ..)| u == url) {
            if let Some((_, old, _)) = self.items.remove(i) {
                self.used -= old.len();
            }
        }
        if bytes.len() > self.budget {
            return;
        }
        self.used += bytes.len();
        self.items.push_back((url.to_owned(), bytes, Instant::now()));
        while self.used > self.budget {
            match self.items.pop_front() {
                Some((_, b, _)) => self.used -= b.len(),
                None => break,
            }
        }
    }

    fn expire(&mut self) {
        let keep_for = self.keep_for;
        let before = self.items.len();
        self.items.retain(|(_, _, at)| at.elapsed() < keep_for);
        if self.items.len() != before {
            self.used = self.items.iter().map(|(_, b, _)| b.len()).sum();
        }
    }
}

/// Only the GIF service's own addresses, over HTTPS: a search result naming
/// anywhere else isn't fetched.
fn gif_host(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    u.scheme() == "https"
        && u.host_str().is_some_and(|h| ["klipy.com", "giphy.com"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}"))))
}

/// Logs the failure without the address, which holds the key and the search.
fn gif_error(e: reqwest::Error) -> GifError {
    tracing::warn!(error = %e.without_url(), "GIF service request failed");
    GifError::Service
}

/// Results from a KLIPY search or trending answer: the GIFs, where each
/// one's preview and full GIF are, and whether there's another page.
fn parse_klipy(body: &serde_json::Value) -> (Vec<Gif>, Vec<(String, Found)>, bool) {
    let data = &body["data"];
    let items = data["data"].as_array().cloned().unwrap_or_default();
    let mut gifs = Vec::new();
    let mut found = Vec::new();
    for item in &items {
        let id = match &item["id"] {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if id.is_empty() || id.len() > 64 {
            continue;
        }
        let file = &item["file"];
        let gif = |size: &str| {
            let g = &file[size]["gif"];
            g["url"].as_str().map(|u| (u.to_owned(), g["width"].as_u64().unwrap_or(0), g["height"].as_u64().unwrap_or(0)))
        };
        // The picker shows a small one; sending uses a medium one, big
        // enough to look right in a chat and small enough to send quickly.
        let Some((full, width, height)) = gif("md").or_else(|| gif("hd")).or_else(|| gif("sm")) else { continue };
        let preview = gif("sm").or_else(|| gif("xs")).map_or_else(|| full.clone(), |p| p.0);
        if !gif_host(&full) || !gif_host(&preview) {
            continue;
        }
        let title = item["title"].as_str().unwrap_or("GIF").chars().take(100).collect();
        let id = format!("klipy-{id}");
        gifs.push(Gif { id: id.clone(), title, width: width as u32, height: height as u32 });
        found.push((id, Found { preview, full }));
    }
    let more = data["has_next"].as_bool().unwrap_or(false);
    (gifs, found, more)
}

/// Results from a GIPHY search or trending answer, like [`parse_klipy`].
fn parse_giphy(body: &serde_json::Value) -> (Vec<Gif>, Vec<(String, Found)>, bool) {
    let items = body["data"].as_array().cloned().unwrap_or_default();
    let mut gifs = Vec::new();
    let mut found = Vec::new();
    // GIPHY writes sizes as text ("200").
    let num = |v: &serde_json::Value| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0);
    for item in &items {
        let Some(id) = item["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 64) else { continue };
        let images = &item["images"];
        let gif = |size: &str| {
            let g = &images[size];
            g["url"].as_str().map(|u| (u.to_owned(), num(&g["width"]), num(&g["height"])))
        };
        // Sending uses a medium one (under 2 MB); the picker a small one.
        let Some((full, width, height)) = gif("downsized_medium").or_else(|| gif("downsized")).or_else(|| gif("fixed_width")) else {
            continue;
        };
        let preview = gif("fixed_width_downsampled").or_else(|| gif("fixed_width_small")).map_or_else(|| full.clone(), |p| p.0);
        if !gif_host(&full) || !gif_host(&preview) {
            continue;
        }
        let title = item["title"].as_str().filter(|t| !t.trim().is_empty()).unwrap_or("GIF").chars().take(100).collect();
        let id = format!("giphy-{id}");
        gifs.push(Gif { id: id.clone(), title, width: width as u32, height: height as u32 });
        found.push((id, Found { preview, full }));
    }
    let p = &body["pagination"];
    let more = num(&p["offset"]) + num(&p["count"]) < num(&p["total_count"]);
    (gifs, found, more)
}

/// Several services' answers as one list, taking one from each in turn.
fn mix(lists: Vec<Vec<Gif>>) -> Vec<Gif> {
    let mut iters: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::new();
    loop {
        let before = out.len();
        for i in &mut iters {
            out.extend(i.next());
        }
        if out.len() == before {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_giphy_results() {
        let body = serde_json::json!({
            "data": [
                {
                    "id": "abc123", "title": "Dog nods",
                    "images": {
                        "downsized_medium": { "url": "https://media2.giphy.com/media/abc123/giphy.gif", "width": "480", "height": "270" },
                        "fixed_width_downsampled": { "url": "https://media2.giphy.com/media/abc123/200w_d.gif", "width": "200", "height": "113" }
                    }
                },
                { "id": "elsewhere", "images": { "downsized": { "url": "https://evil.example/x.gif", "width": "1", "height": "1" } } },
                { "id": "", "images": {} }
            ],
            "pagination": { "total_count": 100, "count": 24, "offset": 0 }
        });
        let (gifs, found, more) = parse_giphy(&body);
        assert!(more);
        assert_eq!(gifs, vec![Gif { id: "giphy-abc123".into(), title: "Dog nods".into(), width: 480, height: 270 }]);
        assert_eq!(found[0].1.preview, "https://media2.giphy.com/media/abc123/200w_d.gif");
        let last = serde_json::json!({ "data": [], "pagination": { "total_count": 24, "count": 24, "offset": 0 } });
        assert!(!parse_giphy(&last).2, "no more after the last page");
    }

    #[test]
    fn reads_klipy_results() {
        let body = serde_json::json!({
            "result": true,
            "data": {
                "data": [
                    {
                        "id": 123, "title": "Cat waves",
                        "file": {
                            "md": { "gif": { "url": "https://static.klipy.com/md.gif", "width": 320, "height": 240 } },
                            "sm": { "gif": { "url": "https://static.klipy.com/sm.gif", "width": 160, "height": 120 } }
                        }
                    },
                    { "id": "bad", "file": { "md": { "gif": { "url": "http://insecure.example/x.gif" } } } },
                    { "id": "elsewhere", "file": { "md": { "gif": { "url": "https://evil.example/x.gif" } } } },
                    { "id": "none", "file": {} }
                ],
                "current_page": 1, "per_page": 24, "has_next": true
            }
        });
        let (gifs, found, more) = parse_klipy(&body);
        assert!(more);
        assert_eq!(gifs, vec![Gif { id: "klipy-123".into(), title: "Cat waves".into(), width: 320, height: 240 }]);
        assert_eq!(found[0].1.preview, "https://static.klipy.com/sm.gif");
        assert_eq!(found[0].1.full, "https://static.klipy.com/md.gif");
    }

    #[test]
    fn only_the_services_own_addresses_are_fetched() {
        assert!(gif_host("https://media0.giphy.com/media/x/giphy.gif"));
        assert!(gif_host("https://static.klipy.com/a.gif"));
        assert!(!gif_host("http://media0.giphy.com/x.gif"));
        assert!(!gif_host("https://giphy.com.evil.example/x.gif"));
        assert!(!gif_host("https://notgiphy.com/x.gif"));
    }

    #[test]
    fn both_services_answers_are_mixed() {
        let g = |id: &str| Gif { id: id.into(), title: String::new(), width: 1, height: 1 };
        let mixed = mix(vec![vec![g("klipy-1"), g("klipy-2"), g("klipy-3")], vec![g("giphy-1")]]);
        let ids: Vec<&str> = mixed.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, ["klipy-1", "giphy-1", "klipy-2", "klipy-3"]);
    }

    #[test]
    fn keys_stay_out_of_logs() {
        let s = format!("{:?}", GifService::giphy("secret-key"));
        assert!(!s.contains("secret-key"), "{s}");
    }

    #[test]
    fn the_cache_keeps_recent_gifs_within_its_budget() {
        let mut c = ByteCache::new(10, Duration::from_secs(60));
        c.put("a", Arc::new(vec![0; 4]));
        c.put("b", Arc::new(vec![0; 4]));
        // Using "a" keeps it; "b" is the oldest unused when "c" arrives.
        assert!(c.get("a").is_some());
        c.put("c", Arc::new(vec![0; 4]));
        assert!(c.get("b").is_none());
        assert!(c.get("a").is_some() && c.get("c").is_some());
        assert_eq!(c.used, 8);
        // Bigger than the whole budget: not kept.
        c.put("huge", Arc::new(vec![0; 11]));
        assert!(c.get("huge").is_none());
        // Putting the same one again doesn't count it twice.
        c.put("c", Arc::new(vec![0; 4]));
        assert_eq!(c.used, 8);
    }

    #[test]
    fn the_cache_forgets_old_gifs() {
        let mut c = ByteCache::new(100, Duration::ZERO);
        c.put("a", Arc::new(vec![0; 4]));
        assert!(c.get("a").is_none());
        assert_eq!(c.used, 0);
    }

    #[test]
    fn parts_are_cut_from_the_whole_gif() {
        let bytes: Vec<u8> = (0..10).collect();
        assert_eq!(slice(&bytes, 0, 4), (vec![0, 1, 2, 3], 10));
        assert_eq!(slice(&bytes, 8, 4), (vec![8, 9], 10));
        assert_eq!(slice(&bytes, 20, 4), (vec![], 10));
        assert_eq!(slice(&bytes, 2, usize::MAX), ((2..10).collect(), 10));
    }

    #[tokio::test]
    async fn unknown_gifs_are_not_fetched() {
        let g = Gifs::new(GifService::klipy("k"));
        assert_eq!(g.part("klipy-1", true, 0, 100).await, Err(GifError::NotFound));
        assert_eq!(g.cached_part("klipy-1", true, 0, 100), Err(GifError::NotFound));
    }
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::task::JoinSet;

    /// A fake GIF service: answers every request with `body` after a short
    /// wait (so requests overlap), and counts the requests it got.
    async fn fake_upstream(body: &'static str, content_type: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                n.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, calls)
    }

    #[tokio::test]
    async fn one_gif_fetched_by_many_at_once_is_fetched_from_the_service_once() {
        let (base, calls) = fake_upstream("GIF89a-bytes", "image/gif").await;
        let g = Arc::new(Gifs::new(GifService::klipy("k")));
        let url = format!("{base}/a.gif");
        let mut set = JoinSet::new();
        for _ in 0..40 {
            let (g, url) = (g.clone(), url.clone());
            set.spawn(async move { g.fetching.run(&url, g.fetch_kept(&url)).await });
        }
        while let Some(r) = set.join_next().await {
            assert_eq!(r.unwrap().unwrap().as_slice(), b"GIF89a-bytes");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // And it's kept: asking again doesn't go back to the service.
        g.fetching.run(&url, g.fetch_kept(&url)).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_same_search_made_by_many_at_once_is_asked_of_the_service_once() {
        let (base, calls) = fake_upstream(r#"{"data":{"data":[],"has_next":false}}"#, "application/json").await;
        let mut g = Gifs::new(GifService::klipy("k"));
        g.klipy_base = base;
        let g = Arc::new(g);
        // Both a word and trending (empty), which is also kept afterwards.
        for (query, expected) in [("cats", 1), ("", 2)] {
            let mut set = JoinSet::new();
            for _ in 0..40 {
                let g = g.clone();
                set.spawn(async move { g.search(query, 1).await });
            }
            while let Some(r) = set.join_next().await {
                assert!(r.unwrap().is_ok());
            }
            assert_eq!(calls.load(Ordering::SeqCst), expected, "query {query:?}");
        }
        // A different search is a different request.
        g.search("dogs", 1).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_cancelled_first_caller_does_not_leave_the_others_waiting() {
        let flights: Arc<Flights<u32>> = Arc::default();
        let runs = Arc::new(AtomicUsize::new(0));
        let first = {
            let (f, r) = (flights.clone(), runs.clone());
            tokio::spawn(async move {
                f.run("k", async {
                    r.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<u32>().await
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second = {
            let (f, r) = (flights.clone(), runs.clone());
            tokio::spawn(async move {
                f.run("k", async {
                    r.fetch_add(1, Ordering::SeqCst);
                    7
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        first.abort();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), second).await.unwrap().unwrap(), 7);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(flights.0.lock().unwrap().is_empty());
    }

    #[test]
    fn reading_the_cache_as_an_entry_expires_gives_the_whole_gif_or_nothing() {
        // An entry is checked for age and returned under one lock, and the
        // reader keeps its own Arc: a GIF already handed out stays whole.
        let mut c = ByteCache::new(100, Duration::from_millis(30));
        c.put("a", Arc::new(vec![1; 8]));
        let held = c.get("a").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(c.get("a").is_none());
        assert_eq!(held.len(), 8);
    }
}
