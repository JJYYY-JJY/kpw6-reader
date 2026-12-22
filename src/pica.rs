//! PicACG (哔咔) API client, speaking the protocol of the Android app as picacg-qt does
//! (https://github.com/tonquer/picacg-qt, src/server/req.py and src/tools/tool.py).
//!
//! Every API request carries the app's fixed headers plus a signature: HMAC-SHA256, keyed with the
//! app's secret, over `path + time + nonce + method + api-key` lowercased, where `path` is the URL
//! after the API root (query included). The server answers a request with a bad signature with a
//! bare `{"code":200,"message":"success"}` and no data, so "200 without data" is an error here.
//! Logged-in requests add the token from `auth/sign-in` as `authorization`.
//!
//! Network options, for places where the API host is blocked or slow:
//! - `ip`: "分流" — connect to a fixed Cloudflare address while keeping the real host name for
//!   TLS SNI and the Host header (picacg-qt's lines 1 and 2: 104.21.91.145, 188.114.98.153).
//! - `proxy`: an HTTP CONNECT or SOCKS5 proxy URL (e.g. one running on the computer the Kindle is
//!   plugged into, reachable over USB networking).
//!
//! TLS is rustls (ring provider) with Mozilla's roots compiled in, so the Kindle's own CA store
//! and OpenSSL do not matter.

use std::fmt;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

pub const API: &str = "https://picaapi.picacomic.com/";
const API_KEY: &str = "C69BAF41DA5ABD1FFEDC6D2FEA56B";
const SECRET: &str = "~d}$Q7$eIni=V)9\\RK/P.RM4;9[7|@/CA}b~OW!3?EV`:<>M7pddUBL5n|0/*Cn";
const APP_VERSION: &str = "2.2.1.3.3.4";
const APP_BUILD: &str = "45";
const APP_CHANNEL: &str = "3";
const USER_AGENT: &str = "okhttp/3.8.1";

/// picacg-qt's "分流" lines 1 and 2 (Cloudflare front addresses).
pub const LINES: [&str; 2] = ["104.21.91.145", "188.114.98.153"];
/// Hosts the `ip` option applies to (API and image servers all sit behind the same front).
const PINNED_DOMAINS: [&str; 4] = ["picacomic.com", "wikawika.xyz", "diwodiwo.xyz", "tipatipa.xyz"];
/// Image servers that serve the same files; tried in turn when one fails.
const IMAGE_HOSTS: [&str; 4] =
    ["storage-b.picacomic.com", "s3.picacomic.com", "storage1.diwodiwo.xyz", "storage.tipatipa.xyz"];

const MAX_JSON: u64 = 16 << 20;
const MAX_IMAGE: u64 = 64 << 20;

/// Network settings (saved by `kpw6 pica net`).
#[derive(Clone, Debug)]
pub struct Net {
    /// API root, ending in '/' (tests point it at a local server).
    pub api: String,
    pub ip: Option<IpAddr>,
    pub proxy: Option<String>,
    /// original, high, medium or low.
    pub quality: String,
}

impl Default for Net {
    fn default() -> Self {
        Net { api: API.into(), ip: None, proxy: None, quality: "original".into() }
    }
}

/// In every Error::Auth's text: how a message passed on as text is known for one.
pub const LOGGED_OUT: &str = "未登录或登录已过期";

#[derive(Debug)]
pub enum Error {
    /// Not logged in, or the token expired.
    Auth(String),
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Auth(m) => write!(f, "{m}（{LOGGED_OUT}：运行 kpw6 pica login 邮箱）"),
            Error::Other(m) => f.write_str(m),
        }
    }
}

impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

type Result<T> = std::result::Result<T, Error>;

pub fn other(m: impl Into<String>) -> Error {
    Error::Other(m.into())
}

/// Sends PicACG host names to a fixed address; everything else resolves normally.
#[derive(Debug)]
struct Pinned {
    ip: Option<IpAddr>,
    inner: DefaultResolver,
}

fn pinned_host(host: &str) -> bool {
    PINNED_DOMAINS.iter().any(|d| host == *d || host.strip_suffix(d).is_some_and(|p| p.ends_with('.')))
}

impl Resolver for Pinned {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        if let (Some(ip), Some(host)) = (self.ip, uri.host()) {
            if pinned_host(host) {
                let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("http") { 80 } else { 443 });
                let mut v = self.empty();
                v.push(SocketAddr::new(ip, port));
                return Ok(v);
            }
        }
        self.inner.resolve(uri, config, timeout)
    }
}

/// Signature of one API request.
pub fn sign(path: &str, time: &str, nonce: &str, method: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes());
    let msg = format!("{path}{time}{nonce}{method}{API_KEY}").to_lowercase();
    hex(hmac::sign(&key, msg.as_bytes()).as_ref())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A comic in a listing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Comic {
    pub id: String,
    pub title: String,
    pub author: String,
    pub eps: u64,
    pub pages: u64,
    pub finished: bool,
    pub likes: u64,
    pub categories: Vec<String>,
    /// Tags (only in a comic's details).
    pub tags: Vec<String>,
    /// In the user's favourites (only in a comic's details).
    pub fav: Option<bool>,
    /// Cover image URL ("" when the listing has none).
    pub thumb: String,
    /// Who uploaded it: (user id, name); only in a comic's details, empty otherwise.
    pub uploader: (String, String),
}

/// One page of a paged listing.
#[derive(Debug)]
pub struct Listing {
    pub comics: Vec<Comic>,
    pub page: u64,
    pub pages: u64,
    pub total: u64,
}

/// A comment on a comic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Comment {
    pub id: String,
    pub user: String,
    pub level: u64,
    pub content: String,
    /// "2026-11-03" (the day of `created_at`).
    pub date: String,
    pub likes: u64,
    pub replies: u64,
    /// Pinned by the uploader.
    pub top: bool,
}

/// One page of a comic's comments.
pub struct Comments {
    pub items: Vec<Comment>,
    pub page: u64,
    pub pages: u64,
    pub total: u64,
}

/// A chapter. `order` is what the pages endpoint takes: 1 for the oldest chapter.
#[derive(Clone, Debug, PartialEq)]
pub struct Ep {
    pub order: u64,
    pub title: String,
}

/// One image of a chapter.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    pub url: String,
    pub name: String,
    /// Its place in the chapter, from 0, those left out counted: a page keeps its file name
    /// (0001.jpg, …) when one before it could not be used this time.
    pub at: usize,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// More chapters than any comic has: a count above it (a broken or hostile reply, or a damaged
/// line of recent.tsv) is taken as unknown, like a missing one, so that 追更 does not set out to
/// list or fetch billions of chapters.
pub const MAX_EPS: u64 = 10_000;

/// A chapter count, or 0 (unknown) when it is past `MAX_EPS`.
pub fn eps_count(n: u64) -> u64 {
    if n <= MAX_EPS {
        n
    } else {
        0
    }
}

/// A count: a whole number, also written as a string ("12") or a whole float (12.0); 0 when
/// missing, null, negative or anything else.
fn n(v: &Value, k: &str) -> u64 {
    let whole = |f: f64| (f >= 0.0 && f.fract() == 0.0 && f < u64::MAX as f64).then_some(f as u64);
    v.get(k)
        .and_then(|x| x.as_u64().or_else(|| x.as_f64().and_then(whole)).or_else(|| x.as_str()?.trim().parse().ok()))
        .unwrap_or(0)
}

fn strings(v: &Value, k: &str) -> Vec<String> {
    let mut out: Vec<String> = v
        .get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|c| c.as_str()).map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect())
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    out.retain(|c| seen.insert(c.clone()));
    out
}

pub fn comic_from(v: &Value) -> Comic {
    Comic {
        id: s(v, "_id"),
        title: s(v, "title"),
        author: s(v, "author"),
        eps: eps_count(n(v, "epsCount")),
        pages: n(v, "pagesCount"),
        finished: v.get("finished").and_then(Value::as_bool).unwrap_or(false),
        likes: n(v, "likesCount").max(n(v, "totalLikes")),
        categories: strings(v, "categories"),
        tags: strings(v, "tags"),
        fav: v.get("isFavourite").and_then(Value::as_bool),
        thumb: v
            .get("thumb")
            .map(|t| (s(t, "fileServer"), s(t, "path")))
            .filter(|(f, p)| !f.is_empty() && !p.is_empty())
            .map(|(f, p)| image_url(&f, &p))
            .unwrap_or_default(),
        uploader: v
            .get("_creator")
            .map(|c| (s(c, "_id"), s(c, "name")))
            .filter(|(id, _)| check_id(id).is_ok())
            .unwrap_or_default(),
    }
}

/// A 骑士榜 user as a list row: their user id, name, "Lv.N · 上传 N 本" in the author's place, the
/// avatar as the cover. None if the id does not look like one.
pub fn knight_from(v: &Value) -> Option<Comic> {
    let id = s(v, "_id");
    check_id(&id).ok()?;
    let avatar = v
        .get("avatar")
        .map(|t| (s(t, "fileServer"), s(t, "path")))
        .filter(|(f, p)| !f.is_empty() && !p.is_empty())
        .map(|(f, p)| image_url(&f, &p));
    Some(Comic {
        id,
        title: s(v, "name"),
        author: format!("Lv.{} · 上传 {} 本", n(v, "level"), n(v, "comicsUploaded")),
        thumb: avatar.unwrap_or_default(),
        ..Comic::default()
    })
}

/// The Unix time of a server time such as "2026-12-01T09:30:00.123Z" (UTC; the fraction is
/// dropped). None if it is not one.
pub fn iso_secs(t: &str) -> Option<i64> {
    let b = t.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| t.get(r)?.parse::<i64>().ok();
    let (y, m, d, hh, mm, ss) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400 + hh * 3600 + mm * 60 + ss)
}

/// Chapter-list pages fetched at once (a comic with 300 chapters has 8).
const EPS_THREADS: usize = 4;

/// The Kindle's Wi-Fi is down: wlan0 is there and not "up" (false without a wlan0, as on a PC).
pub fn wifi_down() -> bool {
    std::fs::read_to_string("/sys/class/net/wlan0/operstate").is_ok_and(|s| s.trim() != "up")
}

/// Percent-encode a query value (UTF-8; unreserved characters stay).
pub fn url_encode(v: &str) -> String {
    v.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// `data.categories`: the browsable categories (web links such as the forum are left out).
/// The orders the server can list comics in (filters and search): newest first, oldest first,
/// most liked, most viewed.
pub const SORTS: &[(&str, &str)] = &[("dd", "最新"), ("da", "最旧"), ("ld", "最多爱心"), ("vd", "最多观看")];

fn check_sort(sort: &str) -> Result<&str> {
    SORTS
        .iter()
        .any(|s| s.0 == sort)
        .then_some(sort)
        .ok_or_else(|| other(format!("不认识的排序 {sort}（dd/da/ld/vd）")))
}

pub fn categories_from(data: &Value) -> Result<Vec<String>> {
    let a = data.get("categories").and_then(Value::as_array).ok_or_else(|| other("响应里没有 categories"))?;
    Ok(a.iter()
        .filter(|c| c.get("isWeb").and_then(Value::as_bool) != Some(true))
        .map(|c| s(c, "title"))
        .filter(|t| !t.is_empty())
        .collect())
}

/// A list row, or None if its id is not one: the id names the comic's cache folder and cover file.
fn row_from(v: &Value) -> Option<Comic> {
    let c = comic_from(v);
    check_id(&c.id).ok().map(|_| c)
}

/// `data.comics`: either a paged object (`docs`, `page`, `pages`, `total`) or a plain array
/// (leaderboards). Rows without a proper id are left out.
pub fn listing_from(data: &Value) -> Result<Listing> {
    let c = data.get("comics").ok_or_else(|| other("响应里没有 comics"))?;
    if let Some(a) = c.as_array() {
        let comics: Vec<Comic> = a.iter().filter_map(row_from).collect();
        let total = comics.len() as u64;
        return Ok(Listing { comics, page: 1, pages: 1, total });
    }
    let docs = c.get("docs").and_then(Value::as_array).ok_or_else(|| other("响应里没有 comics.docs"))?;
    Ok(Listing {
        comics: docs.iter().filter_map(row_from).collect(),
        page: n(c, "page"),
        pages: n(c, "pages"),
        total: n(c, "total"),
    })
}

/// One `comments?page=` response, newest first; on the first page the pinned ones go first
/// (and are not repeated). Hidden ones are left out.
pub fn comments_from(data: &Value) -> Result<Comments> {
    let c = data.get("comments").ok_or_else(|| other("响应里没有 comments"))?;
    let docs = c.get("docs").and_then(Value::as_array).ok_or_else(|| other("响应里没有 comments.docs"))?;
    let page = n(c, "page").max(1);
    let one = |d: &Value, top: bool| {
        let u = d.get("_user").unwrap_or(&Value::Null);
        Comment {
            id: s(d, "_id"),
            user: s(u, "name"),
            level: n(u, "level"),
            content: s(d, "content").trim().to_string(),
            date: s(d, "created_at").chars().take(10).collect(),
            likes: n(d, "likesCount"),
            replies: n(d, "commentsCount"),
            top: top || d.get("isTop").and_then(Value::as_bool) == Some(true),
        }
    };
    let pinned = if page == 1 {
        data.get("topComments").and_then(Value::as_array).cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut items: Vec<Comment> = pinned.iter().map(|d| one(d, true)).collect();
    for d in docs.iter().filter(|d| d.get("hide").and_then(Value::as_bool) != Some(true)) {
        let c = one(d, false);
        if !items.iter().any(|t| !t.id.is_empty() && t.id == c.id) {
            items.push(c);
        }
    }
    // A page with no comments at all (not even hidden ones) is past the end, whatever the server
    // counts: no more pages, so 下一页 there asks for nothing.
    let pages = if docs.is_empty() { page } else { n(c, "pages").max(1) };
    Ok(Comments { items, page, pages, total: n(c, "total") })
}

/// Chapters of one `eps?page=` response. The server lists them newest first, `limit` per page,
/// and `order` fields can repeat, so (like picacg-qt) the chapter number comes from the position:
/// `total - limit*(page-1) - i` for the i-th entry.
pub fn eps_from(data: &Value) -> Result<(Vec<Ep>, u64)> {
    let e = data.get("eps").ok_or_else(|| other("响应里没有 eps"))?;
    let docs = e.get("docs").and_then(Value::as_array).ok_or_else(|| other("响应里没有 eps.docs"))?;
    let (total, limit, page) = (n(e, "total"), n(e, "limit").max(1), n(e, "page").max(1));
    let mut eps = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        let order = total.saturating_sub(limit.saturating_mul(page - 1).saturating_add(i as u64));
        if order >= 1 {
            eps.push(Ep { order, title: s(d, "title") });
        }
    }
    Ok((eps, n(e, "pages").max(1)))
}

/// Image URL from a `media` object: `fileServer/static/path`, with the path rewrites picacg-qt
/// applies (the API sometimes doubles "static" or adds a "tobeimg"/"tobs" prefix that the image
/// servers no longer serve).
pub fn image_url(file_server: &str, path: &str) -> String {
    // Covers come as image-proxy paths, tobeimg/SIG/OPTIONS/BASE64URL(original URL).EXT; the
    // proxy refuses our requests, the original (served like chapter pages) does not.
    if let Some(rest) = path.strip_prefix("tobeimg/") {
        let last = rest.rsplit('/').next().unwrap_or_default();
        let stem = last.rsplit_once('.').map_or(last, |(s, _)| s);
        if let Some(u) = base64url(stem)
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        {
            return u;
        }
    }
    let u = if file_server.ends_with("static/") {
        format!("{file_server}{path}")
    } else {
        format!("{}/static/{path}", file_server.trim_end_matches('/'))
    };
    u.replace("static/static", "static").replace("static/tobeimg/", "static/").replace("static/tobs/", "static/")
}

/// Images of one `pages?page=` response, in reading order, the number of response pages, the
/// chapter's title, its number of images (0 when the reply does not say), how many images this
/// reply listed (those left out included) and how many of them had no usable media (none, null,
/// no server or path: perhaps a passing fault, so the chapter counts as short). One with control
/// characters in its URL is left out for good, as no use can be made of it.
pub fn pages_from(data: &Value) -> Result<(Vec<Media>, u64, String, u64, u64, u64)> {
    let p = data.get("pages").ok_or_else(|| other("响应里没有 pages"))?;
    let docs = p.get("docs").and_then(Value::as_array).ok_or_else(|| other("响应里没有 pages.docs"))?;
    let (mut out, mut left) = (Vec::new(), 0);
    for (at, d) in docs.iter().enumerate() {
        let m = d.get("media").unwrap_or(&Value::Null);
        let (server, path) = (s(m, "fileServer"), s(m, "path"));
        if server.is_empty() || path.is_empty() {
            eprintln!("pica: page without fileServer or path left out");
            left += 1;
            continue;
        }
        let name = match s(m, "originalName") {
            n if n.is_empty() => path.rsplit('/').next().unwrap_or_default().to_string(),
            n => n,
        };
        let url = image_url(&server, &path);
        // A line break or tab would forge entries in the chapter's pages.tsv, whose file names
        // become cache paths: such a page is left out.
        if url.chars().any(char::is_control) {
            eprintln!("pica: page with control characters in its URL left out");
            continue;
        }
        out.push(Media { url, name, at });
    }
    let ep_title = data.get("ep").map(|e| s(e, "title")).unwrap_or_default();
    Ok((out, n(p, "pages").max(1), ep_title, n(p, "total"), docs.len() as u64, left))
}

/// Seconds until a JWT's `exp`, if the token is one (no signature check: display only).
pub fn token_expires_in(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let json: Value = serde_json::from_slice(&base64url(payload)?).ok()?;
    let exp = json.get("exp")?.as_i64()?;
    Some(exp - now() as i64)
}

fn base64url(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|&c| c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub struct Client {
    agent: ureq::Agent,
    net: Net,
    token: Option<String>,
    rng: SystemRandom,
}

/// Silence that ends a download: no bytes for this long (a picture still coming, however
/// slowly, goes on).
const IDLE: Duration = Duration::from_secs(30);
/// The most a response body may take in all, so a connection trickling a byte now and then
/// still ends: a 3 MB picture at 10 KB/s fits.
const BODY_MAX: Duration = Duration::from_secs(300);

impl Client {
    pub fn new(net: Net, token: Option<String>) -> Result<Self> {
        Self::with_timeouts(net, token, IDLE, BODY_MAX)
    }

    /// `new` with other limits on silence and on a body's whole time (tests).
    pub(crate) fn with_timeouts(net: Net, token: Option<String>, idle: Duration, body: Duration) -> Result<Self> {
        if net.ip.is_some() && net.proxy.is_some() {
            return Err(other("ip（分流）和 proxy 只能用一个"));
        }
        // ring is "deprecated" in rustls only because it lacks post-quantum key exchange;
        // aws-lc-rs would need its C/CMake build cross-compiled for the Kindle.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let proxy = match &net.proxy {
            Some(p) => Some(ureq::Proxy::new(p).map_err(|e| other(format!("代理地址 {p}: {e}")))?),
            None => None,
        };
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .proxy(proxy)
            .http_status_as_error(false)
            .user_agent(USER_AGENT)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(idle))
            .timeout_recv_body(Some(body))
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            DefaultConnector::default(),
            Pinned { ip: net.ip, inner: DefaultResolver::default() },
        );
        Ok(Client { agent, net, token, rng: SystemRandom::new() })
    }

    pub fn logged_in(&self) -> bool {
        self.token.is_some()
    }

    fn nonce(&self) -> String {
        let mut b = [0u8; 16];
        // SystemRandom only fails if the OS has no randomness source at all.
        self.rng.fill(&mut b).expect("no OS randomness");
        hex(&b)
    }

    /// One API call; retried on network errors (not on HTTP answers). Returns `data`.
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        self.exchange(method, path, body).unwrap_or_else(|lost| Err(other(lost.msg)))
    }

    /// One API call: Ok with the server's answer (which may be an error it reports), or Err when
    /// no answer came. A GET is tried again on any network error; a POST only while nothing of
    /// it has gone out (DNS, connecting): one the server may have acted on is never sent twice.
    fn exchange(&self, method: &str, path: &str, body: Option<&Value>) -> std::result::Result<Result<Value>, Lost> {
        let url = format!("{}{path}", self.net.api);
        let mut last = String::new();
        let (mut tries, mut maybe_sent) = (0, false);
        for attempt in 0..3 {
            // Wi-Fi off: no retries (they only add 6 s before the offline copy or the hint).
            if attempt > 0 && wifi_down() {
                break;
            }
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(attempt * 2));
            }
            tries += 1;
            let time = now().to_string();
            let nonce = self.nonce();
            let sig = sign(path, &time, &nonce, method);
            let headers = [
                ("api-key", API_KEY),
                ("accept", "application/vnd.picacomic.com.v1+json"),
                ("app-channel", APP_CHANNEL),
                ("time", &time),
                ("app-uuid", "defaultUuid"),
                ("nonce", &nonce),
                ("signature", &sig),
                ("app-version", APP_VERSION),
                ("image-quality", &self.net.quality),
                ("app-platform", "android"),
                ("app-build-version", APP_BUILD),
                ("authorization", self.token.as_deref().unwrap_or("")),
            ];
            let sent = if method == "POST" {
                let mut r = self.agent.post(&url);
                for (k, v) in headers {
                    r = r.header(k, v);
                }
                let b = body.map(Value::to_string).unwrap_or_else(|| "{}".into());
                r.content_type("application/json; charset=UTF-8").send(b.as_bytes())
            } else {
                let mut r = self.agent.get(&url);
                for (k, v) in headers {
                    r = r.header(k, v);
                }
                r.call()
            };
            let resp = match sent {
                Ok(r) => r,
                Err(e) => {
                    last = format!("{}: {e}{}", host_of(&url), clock_hint(&e));
                    if !before_sending(&e) {
                        maybe_sent = true;
                        if method == "POST" {
                            break;
                        }
                    }
                    if !worth_retrying(&e) {
                        break;
                    }
                    continue;
                }
            };
            let status = resp.status().as_u16();
            let text = match resp.into_body().with_config().limit(MAX_JSON).read_to_vec() {
                Ok(t) => t,
                Err(e) => {
                    last = format!("{}: {e}", host_of(&url));
                    maybe_sent = true;
                    if method == "POST" {
                        break;
                    }
                    continue;
                }
            };
            // A gateway in front of the server that could not reach it just now (a page, not the
            // server's JSON): a GET is asked again, as for a network error. A POST may have
            // been acted on, so it is not.
            if method == "GET" && matches!(status, 502..=504) && attempt < 2 && !wifi_down() {
                last = format!("{}: HTTP {status}", host_of(&url));
                continue;
            }
            return Ok(parse_reply(status, &text));
        }
        Err(Lost { msg: format!("网络错误（试了 {tries} 次）：{last}"), maybe_sent })
    }

    pub fn login(&self, email: &str, password: &str) -> Result<String> {
        let d = self.call("POST", "auth/sign-in", Some(&json!({ "email": email, "password": password })))?;
        d.get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .ok_or_else(|| other("登录响应里没有 token"))
    }

    pub fn profile(&self) -> Result<Value> {
        self.call("GET", "users/profile", None).map(|d| d.get("user").cloned().unwrap_or(d))
    }

    pub fn punch_in(&self) -> Result<Value> {
        self.call("POST", "users/punch-in", None)
    }

    pub fn search(&self, keyword: &str, page: u64, sort: &str) -> Result<Listing> {
        let body = json!({ "categories": [], "keyword": keyword, "sort": check_sort(sort)? });
        listing_from(&self.call("POST", &format!("comics/advanced-search?page={page}"), Some(&body))?)
    }

    /// The server's hot search words.
    pub fn keywords(&self) -> Result<Vec<String>> {
        Ok(strings(&self.call("GET", "keywords", None)?, "keywords"))
    }

    /// Favourites: "dd" newest added first, "da" oldest.
    pub fn favourites(&self, page: u64, sort: &str) -> Result<Listing> {
        let sort = if sort == "da" { "da" } else { "dd" };
        listing_from(&self.call("GET", &format!("users/favourite?s={sort}&page={page}"), None)?)
    }

    pub fn categories(&self) -> Result<Vec<String>> {
        categories_from(&self.call("GET", "categories", None)?)
    }

    /// Comics filtered by `kind`: c (category), t (tag) or a (author), in `sort` order (SORTS);
    /// all comics when `kind` is empty.
    /// `kind`: "c" category, "t" tag, "a" author, "ca" uploader (a user id), "" none.
    pub fn comics_by(&self, kind: &str, value: &str, page: u64, sort: &str) -> Result<Listing> {
        let filter = match kind {
            "" => String::new(),
            "c" | "t" | "a" => format!("&{kind}={}", url_encode(value)),
            // An uploader, by user id.
            "ca" => {
                check_id(value)?;
                format!("&ca={value}")
            }
            _ => return Err(other(format!("不认识的筛选 {kind}"))),
        };
        listing_from(&self.call("GET", &format!("comics?page={page}{filter}&s={}", check_sort(sort)?), None)?)
    }

    /// Add the comic to the favourites or take it out; returns whether it is in them now.
    /// Like or unlike (it flips); whether it is liked now.
    /// Switch 喜欢; whether the comic is liked now.
    pub fn like(&self, id: &str) -> Result<bool> {
        self.toggle(id, "like", "isLiked", ("like", "unlike"), "喜欢")
    }

    /// Switch 收藏; whether the comic is a favourite now.
    pub fn favourite(&self, id: &str) -> Result<bool> {
        self.toggle(id, "favourite", "isFavourite", ("favourite", "un_favourite"), "收藏")
    }

    /// The server switches these each time a POST arrives. When the reply is lost after the
    /// POST may have gone out, it is not sent again (that would switch it back): the comic's
    /// details say how it stands now.
    fn toggle(&self, id: &str, what: &str, key: &str, (on, off): (&str, &str), name: &str) -> Result<bool> {
        check_id(id)?;
        let d = match self.exchange("POST", &format!("comics/{id}/{what}"), Some(&json!({}))) {
            Ok(reply) => reply?,
            Err(lost) if lost.maybe_sent => {
                elog!("{name} {id}: {}; asking how it stands", lost.msg);
                let now = self.comic(id).ok().and_then(|(_, raw)| raw.get(key).and_then(Value::as_bool));
                return now.ok_or_else(|| other(lost.msg));
            }
            Err(lost) => return Err(other(lost.msg)),
        };
        match d.get("action").and_then(Value::as_str) {
            Some(a) if a == on => Ok(true),
            Some(a) if a == off => Ok(false),
            a => Err(other(format!("{name}的回复看不懂：{a:?}"))),
        }
    }

    /// `tt`: H24, D7 or D30.
    pub fn ranking(&self, tt: &str) -> Result<Listing> {
        listing_from(&self.call("GET", &format!("comics/leaderboard?tt={tt}&ct=VC"), None)?)
    }

    /// 骑士榜: the users who uploaded most lately, most first, as list rows (see `knight_from`).
    pub fn knights(&self) -> Result<Listing> {
        let d = self.call("GET", "comics/knight-leaderboard", None)?;
        let users = d.get("users").and_then(Value::as_array).ok_or_else(|| other("响应里没有 users"))?;
        let comics: Vec<Comic> = users.iter().filter_map(knight_from).collect();
        let total = comics.len() as u64;
        Ok(Listing { comics, page: 1, pages: 1, total })
    }

    /// 随机本子: a batch of comics the server picks at random (not paged; ask again for more).
    pub fn random(&self) -> Result<Listing> {
        listing_from(&self.call("GET", "comics/random", None)?)
    }

    pub fn comic(&self, id: &str) -> Result<(Comic, Value)> {
        check_id(id)?;
        let d = self.call("GET", &format!("comics/{id}"), None)?;
        let c = d.get("comic").ok_or_else(|| other("响应里没有 comic"))?;
        // The comic asked for, whatever id the reply names.
        Ok((Comic { id: id.to_string(), ..comic_from(c) }, c.clone()))
    }

    /// All chapters, oldest first.
    pub fn comments(&self, id: &str, page: u64) -> Result<Comments> {
        check_id(id)?;
        comments_from(&self.call("GET", &format!("comics/{id}/comments?page={page}"), None)?)
    }

    /// The replies to comment `id` (oldest first, as the server lists them).
    pub fn replies(&self, id: &str, page: u64) -> Result<Comments> {
        check_id(id)?;
        comments_from(&self.call("GET", &format!("comments/{id}/childrens?page={page}"), None)?)
    }

    /// All chapters, oldest first. The first page says how many pages there are; the rest
    /// (40 chapters each) are fetched EPS_THREADS at a time.
    pub fn eps(&self, id: &str) -> Result<Vec<Ep>> {
        match self.eps_part(id)? {
            (all, None) => Ok(all),
            (_, Some(e)) => Err(e),
        }
    }

    /// All chapters, oldest first, as far as they came: when a page after the first fails, the
    /// chapters of the others, and that page's error. (Each page lists its chapters by their own
    /// numbers, so those that came are right; only the missing page's are not there.)
    pub fn eps_part(&self, id: &str) -> Result<(Vec<Ep>, Option<Error>)> {
        check_id(id)?;
        let get = |page: u64| eps_from(&self.call("GET", &format!("comics/{id}/eps?page={page}"), None)?);
        let (mut all, pages) = get(1)?;
        let mut failed = None;
        let rest: Vec<u64> = (2..=pages.min(200)).collect();
        for batch in rest.chunks(EPS_THREADS) {
            let got: Vec<Result<(Vec<Ep>, u64)>> = std::thread::scope(|s| {
                let hs: Vec<_> = batch.iter().map(|&p| s.spawn(move || get(p))).collect();
                hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(other("线程崩了")))).collect()
            });
            for r in got {
                match r {
                    Ok((eps, _)) => all.extend(eps),
                    Err(e) => failed = failed.or(Some(e)),
                }
            }
        }
        all.sort_by_key(|e| e.order);
        all.dedup_by_key(|e| e.order);
        Ok((all, failed))
    }

    /// All images of chapter `order` (1 = oldest), the chapter's title, and whether some are
    /// missing: the replies listed fewer images than they count (a page came back empty), listed
    /// some that could not be used, or a reply after the first did not come.
    pub fn pages(&self, id: &str, order: u64) -> Result<(String, Vec<Media>, bool)> {
        check_id(id)?;
        let (mut all, mut title, mut count, mut listed, mut left) = (Vec::new(), String::new(), 0, 0, 0);
        let mut page = 1;
        loop {
            let got = self
                .call("GET", &format!("comics/{id}/order/{order}/pages?page={page}"), None)
                .and_then(|d| pages_from(&d));
            // A reply after the first that does not come (asked again already): the images so
            // far, as a chapter listed short. (Not when the login is gone: that is said.)
            let (media, pages, t, total, docs, bad) = match got {
                Ok(g) => g,
                Err(e @ Error::Other(_)) if page > 1 && !all.is_empty() => {
                    eprintln!("pica: chapter {order} of {id}: image list in part: {e}");
                    return Ok((title, all, true));
                }
                Err(e) => return Err(e),
            };
            if title.is_empty() {
                title = t;
            }
            all.extend(media.into_iter().map(|m| Media { at: m.at + listed as usize, ..m }));
            count = count.max(total);
            listed += docs;
            left += bad;
            // Every image the reply counts is here: no more pages, whatever its page count says
            // (one that counts too many would cost a request per empty page, up to 100). An empty
            // page short of that count does not end the chapter.
            let got_all = total > 0 && listed >= total;
            if page >= pages || page >= 100 || got_all {
                break;
            }
            page += 1;
        }
        if all.is_empty() {
            return Err(other(format!("第 {order} 话没有图片")));
        }
        Ok((title, all, (count > 0 && listed < count) || left > 0))
    }

    /// Download an image (no API headers: the image servers are plain static hosts). When the
    /// host is one of the mirrored image servers, the others are tried after it.
    pub fn image(&self, url: &str) -> std::result::Result<Vec<u8>, String> {
        let host = host_of(url);
        let mut urls = vec![url.to_string()];
        if IMAGE_HOSTS.contains(&host.as_str()) {
            urls.extend(IMAGE_HOSTS.iter().filter(|h| **h != host).map(|h| url.replacen(&host, h, 1)));
        }
        let mut errs = Vec::new();
        // The longest picture that looked cut short: used when nothing better comes (a file
        // with more than a KB after its end marker looks cut short, and reads the same).
        let mut short: Option<Vec<u8>> = None;
        for (i, u) in urls.iter().enumerate() {
            for attempt in 0..2 {
                if attempt > 0 && wifi_down() {
                    break;
                }
                if attempt > 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                match self.agent.get(u).call() {
                    Ok(r) if r.status().as_u16() == 200 => {
                        // Read as far as it comes: a time-out (silence, or the body's whole
                        // time) keeps what came, as a picture cut short, rather than nothing.
                        let mut b = Vec::new();
                        let read = r.into_body().with_config().limit(MAX_IMAGE).reader().read_to_end(&mut b);
                        let read = match read {
                            Err(e) if is_timeout(&e) && !b.is_empty() => {
                                errs.push(format!("{}: {e}（已收到 {} 字节）", host_of(u), b.len()));
                                if !crate::book::not_a_picture(&b[..b.len().min(64)])
                                    && b.len() > short.as_ref().map_or(0, Vec::len)
                                {
                                    short = Some(b);
                                }
                                continue;
                            }
                            r => r.map(|_| b),
                        };
                        match read {
                            Ok(b) if crate::book::bytes_whole(&b) => return Ok(b),
                            // An error page sent as a success (a proxy, a CDN): asked again, and
                            // never kept as the picture.
                            Ok(b) if crate::book::not_a_picture(&b[..b.len().min(64)]) => {
                                errs.push(format!("{}: 不是图片（服务器发回的是网页）", host_of(u)));
                            }
                            // A server that sends no length and closes the connection early
                            // gives a picture cut short, with nothing else to tell it by: it
                            // would show with gray rows and be kept, so it is asked again.
                            Ok(b) if !b.is_empty() => {
                                errs.push(format!("{}: 图片不完整（{} 字节）", host_of(u), b.len()));
                                if b.len() > short.as_ref().map_or(0, Vec::len) {
                                    short = Some(b);
                                }
                            }
                            Ok(_) => errs.push(format!("{}: 空文件", host_of(u))),
                            Err(e) => errs.push(format!("{}: {e}", host_of(u))),
                        }
                    }
                    // A gateway that could not reach the server just now: asked again, as for a
                    // network error.
                    Ok(r) if matches!(r.status().as_u16(), 502..=504) => {
                        errs.push(format!("{}: HTTP {}", host_of(u), r.status().as_u16()));
                    }
                    // Not found on this server (or refused): no point retrying it.
                    Ok(r) => {
                        errs.push(format!("{}: HTTP {}", host_of(u), r.status().as_u16()));
                        break;
                    }
                    Err(e) => {
                        errs.push(format!("{}: {e}{}", host_of(u), clock_hint(&e)));
                        if !worth_retrying(&e) {
                            break;
                        }
                    }
                }
            }
            if i == 0 && urls.len() > 1 {
                elog!("pica: {} 下载失败，换图片服务器重试", host_of(u));
            }
        }
        if let Some(b) = short {
            elog!("pica: {url}: no whole copy came ({}), using the longest", errs.join("; "));
            return Ok(b);
        }
        Err(format!("图片下载失败：{}", errs.join("；")))
    }

    /// Reachability check without logging in: the API answers a correctly signed request with
    /// 401 when there is no token, and a badly signed one with an empty "success".
    pub fn probe(&self) -> std::result::Result<String, String> {
        match self.call("GET", "init?platform=android", None) {
            Ok(_) => Ok("API 可达，签名被接受".into()),
            Err(Error::Auth(_)) => Ok("API 可达，签名被接受（未登录）".into()),
            Err(Error::Other(m)) => Err(m),
        }
    }

    /// TLS + HTTP to an image server (any HTTP answer counts).
    pub fn probe_image_host(&self, host: &str) -> std::result::Result<u16, String> {
        self.agent
            .get(&format!("https://{host}/"))
            .call()
            .map(|r| r.status().as_u16())
            .map_err(|e| format!("{host}: {e}"))
    }
}

/// No answer to a call: why, and whether the request may have reached the server.
struct Lost {
    msg: String,
    maybe_sent: bool,
}

/// Whether a failed request failed before any of it went out (looking up the host, connecting,
/// a proxy refusing): only then is a POST safe to send again.
fn before_sending(e: &ureq::Error) -> bool {
    use std::io::ErrorKind::*;
    use ureq::Timeout;
    match e {
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::ConnectProxyFailed(_) => true,
        ureq::Error::Timeout(Timeout::Resolve | Timeout::Connect) => true,
        // Turned down in the TLS handshake: the request itself never went out.
        _ if bad_certificate(e).is_some() => true,
        ureq::Error::Io(io) => {
            matches!(io.kind(), ConnectionRefused | AddrNotAvailable | NetworkUnreachable | HostUnreachable)
        }
        _ => false,
    }
}

/// A body read that stopped at a time-out (silence, or the body's whole time). A connection
/// that broke is not one: what came then is not kept (the server or the Wi-Fi went away).
fn is_timeout(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::TimedOut
        || e.get_ref()
            .and_then(|i| i.downcast_ref::<ureq::Error>())
            .is_some_and(|u| matches!(u, ureq::Error::Timeout(_)) || matches!(u, ureq::Error::Io(io) if is_timeout(io)))
}

/// Whether trying the same request again a few seconds later could go differently. A certificate
/// the server's chain does not pass (a wrong Kindle clock, a Wi-Fi sign-in page answering for the
/// server) or a request that cannot be made fails the same way every time: retrying only makes
/// every page wait for it.
fn worth_retrying(e: &ureq::Error) -> bool {
    bad_certificate(e).is_none()
        && !matches!(
            e,
            ureq::Error::BadUri(_)
                | ureq::Error::Http(_)
                | ureq::Error::InvalidProxyUrl
                | ureq::Error::TooManyRedirects
                | ureq::Error::RedirectFailed
                | ureq::Error::BodyExceedsLimit(_)
                | ureq::Error::Tls(_)
        )
}

/// The certificate problem a failed request ran into, if that is what it was. ureq passes
/// rustls's error on inside an io::Error from the TLS stream.
fn bad_certificate(e: &ureq::Error) -> Option<&rustls::CertificateError> {
    let tls = match e {
        ureq::Error::Rustls(t) => Some(t),
        ureq::Error::Io(io) => io.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()),
        _ => None,
    };
    match tls {
        Some(rustls::Error::InvalidCertificate(c)) => Some(c),
        _ => None,
    }
}

/// A hint after a certificate turned down for its dates: most likely the Kindle's own clock.
fn clock_hint(e: &ureq::Error) -> &'static str {
    use rustls::CertificateError::*;
    match bad_certificate(e) {
        Some(Expired | ExpiredContext { .. } | NotValidYet | NotValidYetContext { .. }) => {
            "（证书的日期对不上：Kindle 的日期时间可能不对）"
        }
        _ => "",
    }
}

/// Comic, user and comment ids are 24 hex digits; anything else would end up in a URL or file path.
fn check_id(id: &str) -> Result<()> {
    if id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(other(format!("不是漫画 id：{id}")))
    }
}

fn host_of(url: &str) -> String {
    url.split("://").nth(1).unwrap_or(url).split(['/', ':', '?']).next().unwrap_or_default().to_string()
}

/// The server's JSON envelope: `{"code":200,"message":"success","data":{...}}` on success,
/// `{"code":4xx,"error":"1005","message":"unauthorized",...}` otherwise.
pub fn parse_reply(status: u16, body: &[u8]) -> Result<Value> {
    let v: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            if status >= 500 {
                return Err(other(format!("服务器暂时出了问题（HTTP {status}），过一会儿再试")));
            }
            let head = String::from_utf8_lossy(&body[..body.len().min(120)]).replace(['\n', '\r'], " ");
            return Err(other(format!("HTTP {status}，不是 JSON：{head}")));
        }
    };
    let code = v.get("code").and_then(Value::as_u64).unwrap_or(status as u64);
    let msg = s(&v, "message");
    let detail = s(&v, "detail");
    let msg = if detail.is_empty() || detail == msg { msg } else { format!("{msg}（{detail}）") };
    if code == 401 || status == 401 {
        return Err(Error::Auth(format!("服务器：{msg}")));
    }
    if code != 200 || status != 200 {
        let err = s(&v, "error");
        return Err(other(format!(
            "服务器错误 {code}{}：{msg}",
            if err.is_empty() { String::new() } else { format!("/{err}") }
        )));
    }
    match v.get("data") {
        Some(d) if !d.is_null() => Ok(d.clone()),
        // What the server answers to a bad signature (also seen when the clock is far off).
        _ => Err(other("服务器返回了空数据（签名被拒绝？检查系统时间）")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TLS server whose certificate no client trusts (tests/data/untrusted-*.der, made for
    /// this test only), counting the handshakes started; returns its https address.
    fn untrusted_tls_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let cert = rustls::pki_types::CertificateDer::from(include_bytes!("../tests/data/untrusted-cert.der").to_vec());
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(include_bytes!("../tests/data/untrusted-key.der").to_vec().into());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap(),
        );
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("https://{}/", l.local_addr().unwrap());
        let tries = Arc::new(AtomicUsize::new(0));
        let n = tries.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                n.fetch_add(1, SeqCst);
                let mut conn = rustls::ServerConnection::new(cfg.clone()).unwrap();
                let _ = conn.complete_io(&mut s);
            }
        });
        (api, tries)
    }

    #[test]
    fn a_certificate_turned_down_is_tried_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let (api, tries) = untrusted_tls_server();
        let c = Client::new(Net { api: api.clone(), ..Net::default() }, Some("t".into())).unwrap();
        let t0 = std::time::Instant::now();
        let e = c.call("GET", "categories", None).unwrap_err().to_string();
        assert!(e.contains("试了 1 次") && e.contains("certificate"), "{e}");
        assert_eq!(tries.load(SeqCst), 1, "{e}");
        // Not a POST that may have reached the server: the handshake stopped it.
        let lost = c.exchange("POST", "comics/x/favourite", None).unwrap_err();
        assert!(!lost.maybe_sent && lost.msg.contains("试了 1 次"), "{}", lost.msg);
        // An image from a host that is not mirrored: one try too.
        let img = c.image(&format!("{api}x.jpg")).unwrap_err();
        assert_eq!(tries.load(SeqCst), 3, "{img}");
        assert!(t0.elapsed() < Duration::from_secs(2), "waited {:?}", t0.elapsed());
        // A certificate turned down for its dates points at the Kindle's clock (as rustls's error
        // arrives: inside an io::Error).
        let expired = ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::Expired),
        ));
        assert!(clock_hint(&expired).contains("日期") && !worth_retrying(&expired));
        assert!(clock_hint(&ureq::Error::HostNotFound).is_empty() && worth_retrying(&ureq::Error::HostNotFound));
    }

    /// A server behind a gateway that answers 502 (a page) to the first `fails` requests, then
    /// the server's JSON; counts the requests.
    fn flaky_gateway(fails: usize) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/", l.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let n = seen.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&tmp[..k]),
                    }
                }
                let (status, body) = if n.fetch_add(1, SeqCst) < fails {
                    ("502 Bad Gateway", "<html><body>502 Bad Gateway</body></html>".to_string())
                } else {
                    ("200 OK", json!({ "code": 200, "message": "success", "data": { "categories": [] } }).to_string())
                };
                let resp =
                    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (api, seen)
    }

    /// A server for one chapter's images: `per_page[p - 1]` images on page p (none past the list),
    /// replies counting `total` images in `pages` pages; counts the requests.
    fn chapter_server(per_page: Vec<usize>, total: usize, pages: u64) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/", l.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let n = seen.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&tmp[..k]),
                    }
                }
                n.fetch_add(1, SeqCst);
                let head = String::from_utf8_lossy(&buf);
                let page: usize =
                    head.split("page=").nth(1).and_then(|t| t.split(' ').next()?.parse().ok()).unwrap_or(1);
                // A page of usize::MAX images: that reply fails, every time.
                if per_page.get(page - 1) == Some(&usize::MAX) {
                    let body = r#"{"code":500,"message":"oops"}"#;
                    let resp =
                        format!("HTTP/1.1 500 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = s.write_all(resp.as_bytes());
                    continue;
                }
                let before: usize = per_page.iter().take(page - 1).sum();
                let docs: Vec<Value> = (0..per_page.get(page - 1).copied().unwrap_or(0))
                    .map(|i| json!({ "media": { "fileServer": "https://s3.picacomic.com", "path": format!("p{}.jpg", before + i) } }))
                    .collect();
                let data = json!({ "pages": { "docs": docs, "total": total, "limit": 5, "page": page, "pages": pages }, "ep": { "title": "第1话" } });
                let body = json!({ "code": 200, "message": "success", "data": data }).to_string();
                let resp =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (api, seen)
    }

    /// A reply in another shape than expected (a count as a string or a whole float, a field
    /// null or of another type): each comic still lists, with what can be read of it.
    #[test]
    fn fields_of_another_type_read_as_far_as_they_can() {
        let c = comic_from(&json!({ "_id": "5822a6e3ad7ede654696e482", "title": null, "author": 7,
            "epsCount": "12", "pagesCount": 70.0, "likesCount": null, "totalLikes": "x",
            "finished": "true", "categories": ["a", null, 3, "b"], "tags": "t", "thumb": null }));
        assert_eq!((c.title.as_str(), c.author.as_str(), c.eps, c.pages, c.likes), ("", "", 12, 70, 0));
        assert_eq!(c.categories, ["a", "b"]);
        assert!(c.tags.is_empty() && c.thumb.is_empty());
        assert_eq!(n(&json!({ "k": -3 }), "k"), 0);
        assert_eq!(n(&json!({ "k": 2.5 }), "k"), 0);
        let rows = json!({ "comics": { "docs": [null, 5, { "_id": "5822a6e3ad7ede654696e482", "title": "T" }],
            "page": "1", "pages": null, "total": "1" } });
        let l = listing_from(&rows).unwrap();
        assert_eq!((l.comics.len(), l.page, l.total), (1, 1, 1));
    }

    /// One image of a chapter listed without a usable media (none, null, no path): the others
    /// are still read, and the chapter counts as short, so its list is not kept as whole.
    #[test]
    fn a_broken_image_entry_leaves_out_only_itself() {
        let media = |p: &str| json!({ "media": { "fileServer": "https://s3.picacomic.com", "path": p } });
        let docs = json!([media("p0.jpg"), {}, { "media": null }, { "media": { "fileServer": "https://s3.picacomic.com", "path": null } }, media("p4.jpg")]);
        let (got, _, _, _, listed, left) =
            pages_from(&json!({ "pages": { "docs": docs, "total": 5, "page": 1, "pages": 1 } })).unwrap();
        assert_eq!(got.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["p0.jpg", "p4.jpg"]);
        assert_eq!((listed, left), (5, 3));
    }

    /// A chapter whose replies count too many pages stops once every image it counts is here; an
    /// empty page in the middle does not end it early.
    #[test]
    fn a_chapter_stops_asking_once_every_image_is_here() {
        use std::sync::atomic::Ordering::SeqCst;
        let id = "5822a6e3ad7ede654696e482";
        let names = |m: &[Media]| m.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
        let (api, seen) = chapter_server(vec![5, 2], 7, 100);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let (title, got, _) = c.pages(id, 1).unwrap();
        assert_eq!((title.as_str(), got.len(), seen.load(SeqCst)), ("第1话", 7, 2));
        let (api, seen) = chapter_server(vec![5, 0, 5], 10, 3);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let (_, got, _) = c.pages(id, 1).unwrap();
        assert_eq!(names(&got), (0..10).map(|i| format!("p{i}.jpg")).collect::<Vec<_>>());
        assert_eq!(seen.load(SeqCst), 3);
    }

    /// A chapter listed with fewer images than its replies count is read, but its list is not
    /// kept: it is not taken as downloaded whole, and the next time the list is asked for again.
    #[test]
    fn a_chapter_listed_short_is_not_kept() {
        let id = "5822a6e3ad7ede654696e482";
        let dir = std::env::temp_dir().join(format!("kpw6-short-chapter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let manifest = dir.join("cache").join(id).join("1").join("pages.tsv");
        let (api, _) = chapter_server(vec![5, 0], 7, 2);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let (_, pages) = crate::pica_cli::chapter(Some(&c), &dir, id, 1).unwrap();
        assert_eq!(pages.len(), 5);
        assert!(!manifest.exists());
        let (api, _) = chapter_server(vec![5, 2], 7, 2);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let (_, pages) = crate::pica_cli::chapter(Some(&c), &dir, id, 1).unwrap();
        assert_eq!(pages.len(), 7);
        assert!(manifest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chapter whose image list fails after its first reply (the second never comes, also
    /// asked again): the images that came are read, as a chapter listed short, so its list is
    /// not kept and is asked for again next time. One whose first reply fails still fails.
    #[test]
    fn a_chapter_list_that_fails_part_way_reads_what_came() {
        let id = "5822a6e3ad7ede654696e482";
        let dir = std::env::temp_dir().join(format!("kpw6-part-chapter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let manifest = dir.join("cache").join(id).join("1").join("pages.tsv");
        let (api, _) = chapter_server(vec![5, usize::MAX, 5], 15, 3);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let (_, got, short) = c.pages(id, 1).unwrap();
        assert_eq!((got.len(), short), (5, true));
        let (_, pages) = crate::pica_cli::chapter(Some(&c), &dir, id, 1).unwrap();
        assert_eq!(pages.len(), 5);
        assert!(!manifest.exists(), "part of the list kept as the chapter");
        let (api, _) = chapter_server(vec![usize::MAX], 5, 1);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        assert!(c.pages(id, 1).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_gateway_error_is_asked_again_for_a_get_only() {
        use std::sync::atomic::Ordering::SeqCst;
        let (api, seen) = flaky_gateway(1);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        assert!(c.call("GET", "categories", None).is_ok());
        assert_eq!(seen.load(SeqCst), 2);
        // A POST may have been acted on behind the gateway: never sent twice.
        let (api, seen) = flaky_gateway(1);
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let e = c.call("POST", "comics/x/favourite", None).unwrap_err().to_string();
        assert_eq!(seen.load(SeqCst), 1, "{e}");
        assert!(e.contains("HTTP 502") && !e.contains("<html"), "{e}");
    }

    #[test]
    fn a_picture_cut_short_with_no_length_is_asked_again() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        // No Content-Length, connection closed after the body: the first answer stops early.
        let whole: Vec<u8> = [&[0xFFu8, 0xD8, 0xFF, 0xE0][..], &[7; 300], &[0xFF, 0xD9]].concat();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/0001.jpg", l.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let (n, body) = (seen.clone(), whole.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let _ = s.read(&mut [0u8; 4096]);
                let first = n.fetch_add(1, SeqCst) == 0;
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(if first { &body[..100] } else { &body });
            }
        });
        let c = Client::new(Net::default(), None).unwrap();
        assert_eq!(c.image(&url).unwrap(), whole);
        assert_eq!(seen.load(SeqCst), 2);
        assert!(crate::book::bytes_whole(&whole) && !crate::book::bytes_whole(&whole[..100]));
        // A format it has no end marker for counts as whole.
        assert!(!crate::book::bytes_whole(&[]) && crate::book::bytes_whole(b"BM6\0\0\0"));
        // One that never comes whole (more than a KB after its end marker, say) still reads.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/0001.jpg", l.local_addr().unwrap());
        let odd: Vec<u8> = [&whole[..], &[0; 2000]].concat();
        let body = odd.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let _ = s.read(&mut [0u8; 4096]);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(&body);
            }
        });
        assert_eq!(c.image(&url).unwrap(), odd);
    }

    #[test]
    fn an_image_server_gateway_error_is_asked_again() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let whole: Vec<u8> = [&[0xFFu8, 0xD8][..], &[7; 50], &[0xFF, 0xD9]].concat();
        // 503 first, then the picture; and a 404, which is not asked again.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let (n, body) = (seen.clone(), whole.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut b = [0u8; 4096];
                let k = s.read(&mut b).unwrap_or(0);
                let head = String::from_utf8_lossy(&b[..k]).to_string();
                let first = n.fetch_add(1, SeqCst) == 0;
                let (status, body): (&str, &[u8]) = if head.contains("/gone.jpg") {
                    ("404 Not Found", b"no")
                } else if first {
                    ("503 Service Unavailable", b"busy")
                } else {
                    ("200 OK", &body)
                };
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes());
                let _ = s.write_all(body);
            }
        });
        let c = Client::new(Net::default(), None).unwrap();
        assert_eq!(c.image(&format!("{base}/0001.jpg")).unwrap(), whole);
        assert_eq!(seen.load(SeqCst), 2);
        assert!(c.image(&format!("{base}/gone.jpg")).unwrap_err().contains("HTTP 404"));
        assert_eq!(seen.load(SeqCst), 3);
    }

    /// A server that switches 收藏/喜欢 on each POST and then hangs up without answering (the
    /// reply lost on the way back), and tells the comic's state on GET. Counts the POSTs.
    fn toggle_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/", l.local_addr().unwrap());
        let posts = Arc::new(AtomicUsize::new(0));
        let (n, fav, liked) = (posts.clone(), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&tmp[..k]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                if head.starts_with("POST") {
                    n.fetch_add(1, SeqCst);
                    let flag = if head.contains("/favourite ") { &fav } else { &liked };
                    flag.fetch_xor(true, SeqCst);
                    continue; // hang up: no reply
                }
                let body = json!({ "code": 200, "message": "success", "data": { "comic": {
                    "_id": "5822a6e3ad7ede654696e482", "title": "T",
                    "isFavourite": fav.load(SeqCst), "isLiked": liked.load(SeqCst) } } })
                .to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (api, posts)
    }

    /// 收藏 and 喜欢 switch on the server each time they arrive: one whose reply is lost is not
    /// sent again (that would switch it back), and the state reported is the server's.
    #[test]
    fn a_toggle_whose_reply_is_lost_is_not_sent_again() {
        use std::sync::atomic::Ordering::SeqCst;
        let (api, posts) = toggle_server();
        let c = Client::new(Net { api, ..Net::default() }, Some("t".into())).unwrap();
        let id = "5822a6e3ad7ede654696e482";
        assert!(c.favourite(id).unwrap());
        assert_eq!(posts.load(SeqCst), 1, "the POST was sent again");
        assert!(!c.favourite(id).unwrap());
        assert!(c.like(id).unwrap());
        assert_eq!(posts.load(SeqCst), 3);
        // Nothing listening: nothing was sent, so it is an error, not a state.
        let dead = Client::new(Net { api: "http://127.0.0.1:9/".into(), ..Net::default() }, Some("t".into())).unwrap();
        assert!(dead.favourite(id).is_err());
    }

    #[test]
    fn comments_pinned_first_hidden_left_out() {
        let user = |name: &str| serde_json::json!({"name": name, "level": 3});
        let data = serde_json::json!({
            "comments": {"docs": [
                {"_id": "b", "content": " 第二条 \n", "_user": user("乙"), "created_at": "2026-11-03T08:30:00.000Z", "likesCount": 4, "commentsCount": 1},
                {"_id": "h", "content": "藏起来的", "_user": user("丙"), "hide": true},
                {"_id": "a", "content": "置顶的", "_user": user("甲"), "isTop": true},
            ], "page": "1", "pages": 2, "total": 23},
            "topComments": [{"_id": "a", "content": "置顶的", "_user": user("甲")}],
        });
        let c = comments_from(&data).unwrap();
        assert_eq!((c.page, c.pages, c.total), (1, 2, 23));
        assert_eq!(c.items.iter().map(|c| (c.id.as_str(), c.top)).collect::<Vec<_>>(), [("a", true), ("b", false)]);
        assert_eq!(
            (
                c.items[1].content.as_str(),
                c.items[1].date.as_str(),
                c.items[1].user.as_str(),
                c.items[1].level,
                c.items[1].likes,
                c.items[1].replies
            ),
            ("第二条", "2026-11-03", "乙", 3, 4, 1)
        );
        // Later pages: no pinned ones.
        let mut later = data.clone();
        later["comments"]["page"] = serde_json::json!(2);
        assert_eq!(comments_from(&later).unwrap().items.len(), 2);
        assert!(comments_from(&serde_json::json!({})).is_err());
    }

    #[test]
    fn signature_matches_reference() {
        // Python: hmac.new(SECRET, (path+time+nonce+method+KEY).lower(), sha256).hexdigest()
        assert_eq!(
            sign("auth/sign-in", "1700000000", "0123456789abcdef0123456789abcdef", "POST"),
            "76ee79364bce0cbac8a3315df284361ed7ac4279060d9095294e298f8b711fe8"
        );
    }

    #[test]
    fn image_urls() {
        assert_eq!(
            image_url("https://storage1.picacomic.com", "abc/1.jpg"),
            "https://storage1.picacomic.com/static/abc/1.jpg"
        );
        assert_eq!(image_url("https://s3.picacomic.com/", "tobeimg/x.jpg"), "https://s3.picacomic.com/static/x.jpg");
        assert_eq!(
            image_url("https://s3.picacomic.com/static/", "static/x.jpg"),
            "https://s3.picacomic.com/static/x.jpg"
        );
        assert_eq!(image_url("https://a.b", "tobs/y.png"), "https://a.b/static/y.png");
        // A cover from a real listing: the proxied original.
        let p = "tobeimg/9yT3YaEGN2lihrwqUNqmPlUrlxr80OYlyExP1DsJous/rs:fill:300:400:0/g:sm/aHR0cHM6Ly9zdG9yYWdlLWIucGljYWNvbWljLmNvbS9zdGF0aWMvc3ViX3N0b3JhZ2VfMS9iNy9hNS9iN2E1MzRjYS0zZGE4LTRkNjItYWI4MC1jMjEyMDg2YWU5ZmIuanBn.jpg";
        assert_eq!(
            image_url("https://storage-b.picacomic.com", p),
            "https://storage-b.picacomic.com/static/sub_storage_1/b7/a5/b7a534ca-3da8-4d62-ab80-c212086ae9fb.jpg"
        );
    }

    #[test]
    fn eps_are_numbered_from_the_oldest() {
        // 45 chapters, 40 per page, newest first: page 1 holds chapters 45..6, page 2 holds 5..1.
        let page = |p: u64, from: u64, to: u64| {
            let docs: Vec<Value> =
                (to..=from).rev().map(|o| json!({ "_id": "x", "title": format!("第{o}话"), "order": 1 })).collect();
            json!({ "eps": { "docs": docs, "total": 45, "limit": 40, "page": p, "pages": 2 } })
        };
        let (a, pages) = eps_from(&page(1, 45, 6)).unwrap();
        let (b, _) = eps_from(&page(2, 5, 1)).unwrap();
        assert_eq!(pages, 2);
        assert_eq!((a[0].order, a[0].title.as_str()), (45, "第45话"));
        assert_eq!((a[39].order, a[39].title.as_str()), (6, "第6话"));
        assert_eq!(b.iter().map(|e| e.order).collect::<Vec<_>>(), [5, 4, 3, 2, 1]);
        assert!(b.iter().all(|e| e.title == format!("第{}话", e.order)));
    }

    /// A comments page with nothing on it ends the comments, however many pages the server counts;
    /// a page whose comments are all hidden does not.
    #[test]
    fn an_empty_comments_page_is_the_last() {
        let d = |docs: Value| json!({ "comments": { "docs": docs, "page": 3, "pages": 1000, "total": 20000 } });
        assert_eq!(comments_from(&d(json!([]))).unwrap().pages, 3);
        let hidden = comments_from(&d(json!([{ "_id": "a", "content": "x", "hide": true }]))).unwrap();
        assert!(hidden.items.is_empty());
        assert_eq!(hidden.pages, 1000);
    }

    /// Page and per-page numbers no server sends number no chapter past the total, and do not
    /// overflow.
    #[test]
    fn absurd_eps_paging_numbers_do_not_overflow() {
        let d = |limit: u64, page: u64| json!({ "eps": { "docs": [{ "title": "a" }, { "title": "b" }], "total": 45, "limit": limit, "page": page } });
        assert!(eps_from(&d(u64::MAX, 3)).unwrap().0.is_empty());
        assert!(eps_from(&d(40, u64::MAX)).unwrap().0.is_empty());
        assert_eq!(eps_from(&d(u64::MAX, 1)).unwrap().0.iter().map(|e| e.order).collect::<Vec<_>>(), [45, 44]);
    }

    #[test]
    fn replies() {
        assert!(matches!(
            parse_reply(401, br#"{"code":401,"error":"1005","message":"unauthorized"}"#),
            Err(Error::Auth(_))
        ));
        let e = parse_reply(200, br#"{"code":200,"message":"success"}"#).unwrap_err().to_string();
        assert!(e.contains("签名"), "{e}");
        let e = parse_reply(400, br#"{"code":400,"error":"1004","message":"invalid email or password","detail":":("}"#)
            .unwrap_err()
            .to_string();
        assert!(e.contains("1004") && e.contains("invalid email"), "{e}");
        assert!(parse_reply(502, b"<html>bad gateway</html>").unwrap_err().to_string().contains("502"));
        assert_eq!(
            parse_reply(200, br#"{"code":200,"message":"success","data":{"token":"t"}}"#).unwrap()["token"],
            "t"
        );
    }

    #[test]
    fn listings_and_ids() {
        let d = json!({ "comics": { "docs": [{ "_id": "5822a6e3ad7ede654696e482", "title": "T", "author": "A", "epsCount": 3, "pagesCount": 70, "finished": true, "likesCount": 9, "categories": ["c1"] }], "page": 1, "pages": 7, "total": 140 } });
        let l = listing_from(&d).unwrap();
        assert_eq!((l.page, l.pages, l.total, l.comics[0].eps, l.comics[0].finished), (1, 7, 140, 3, true));
        let r =
            listing_from(&json!({ "comics": [{ "_id": "5822a6e3ad7ede654696e483", "title": "R", "totalLikes": 5 }] }))
                .unwrap();
        assert_eq!((r.comics.len(), r.comics[0].likes), (1, 5));
        assert!(check_id("5822a6e3ad7ede654696e482").is_ok());
        // A row whose id is not 24 hex digits is left out: its id names its cover file.
        let ok = "5822a6e3ad7ede654696e482";
        let bad = ["../../escaped-cover", "/aaaaaaaaaaaaaaaaaaaaaaa", "zzzzzzzzzzzzzzzzzzzzzzzz", ""];
        let rows: Vec<Value> = bad.iter().chain([&ok]).map(|id| json!({ "_id": id, "title": "T" })).collect();
        let ids = |l: Listing| l.comics.into_iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(listing_from(&json!({ "comics": rows })).unwrap()), [ok]);
        let paged = json!({ "comics": { "docs": rows, "page": 1, "pages": 1, "total": 5 } });
        assert_eq!(ids(listing_from(&paged).unwrap()), [ok]);
        // Comment ids from the server go into URL paths too; a bad one never leaves the reader.
        let c = Client::new(Net { api: "http://127.0.0.1:9".into(), ..Net::default() }, None).unwrap();
        for bad in ["../users/profile", "x"] {
            for r in [c.comments(bad, 1), c.replies(bad, 1)] {
                let e = r.err().map(|e| e.to_string()).unwrap_or_default();
                assert!(e.contains("不是漫画 id"), "{bad}: {e}");
            }
        }
        assert_eq!(iso_secs("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(iso_secs("2026-12-01T09:30:05.123Z"), Some(1_796_117_405));
        assert_eq!(iso_secs("2000-02-29T23:59:59Z"), Some(951_868_799));
        for bad in ["", "2026-12-01", "2026-13-01T00:00:00Z", "2026/12/01T00:00:00Z", "２０２６-12-01T00:00:00Z"] {
            assert_eq!(iso_secs(bad), None, "{bad}");
        }
        // 骑士榜 users as rows; one without a proper id is left out.
        let k = knight_from(&json!({ "_id": "58b2a8b04f5b2a1bd5fbd8b0", "name": "U", "level": 7, "comicsUploaded": 1234, "avatar": { "fileServer": "https://s.example", "path": "a.jpg" } })).unwrap();
        assert_eq!((k.title.as_str(), k.author.as_str(), k.eps), ("U", "Lv.7 · 上传 1234 本", 0));
        assert!(k.thumb.ends_with("a.jpg"), "{}", k.thumb);
        assert!(knight_from(&json!({ "_id": "x", "name": "V" })).is_none());
        // Details name the uploader (a user id that looks like one, or nothing).
        let c = comic_from(&json!({ "_id": "x", "_creator": { "_id": "58b2a8b04f5b2a1bd5fbd8b0", "name": "U" } }));
        assert_eq!(c.uploader, ("58b2a8b04f5b2a1bd5fbd8b0".to_string(), "U".to_string()));
        assert_eq!(comic_from(&json!({ "_creator": { "_id": "../x", "name": "U" } })).uploader, Default::default());
        assert_eq!(r.comics[0].uploader, Default::default());
        assert!(check_id("../users/profile").is_err());
        assert!(
            pinned_host("picaapi.picacomic.com") && pinned_host("picacomic.com") && !pinned_host("evilpicacomic.com")
        );
        assert_eq!(host_of("https://s3.picacomic.com:443/static/x"), "s3.picacomic.com");
    }

    #[test]
    fn jwt_expiry() {
        // {"exp": 4102444800} (2100-01-01)
        let t = "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjQxMDI0NDQ4MDB9.sig";
        assert!(token_expires_in(t).unwrap() > 0);
        assert_eq!(token_expires_in("not-a-jwt"), None);
    }
}
