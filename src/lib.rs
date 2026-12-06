//! Page-view tracking for Laravel for Rust.
//!
//! [`TrackPageVisits`] (appended to the `web` group by [`PageVisitsServiceProvider`]) snapshots
//! each `GET` after the response is built, then stores it in a background task: device, browser,
//! geo, referer, UTM tags, response time and a bot/datacenter flag. The
//! `page-visits:aggregate-and-prune` command (scheduled daily) folds a day into
//! `page_visit_daily_stats` and prunes rows past the retention window.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use laravel::config::{Config, Env};
use laravel::console::clap;
use laravel::container::Registrar;
use laravel::db::Json;
use laravel::foundation::ServiceProvider;
use laravel::http::{Middleware, Next, Request, Response};
use laravel::model::{create, model};
use laravel::time::Timestamp;
use laravel::time::civil::Date;
use laravel_rust_visitor_fingerprint::{
    GEO_HEADERS, VisitorFingerprint, anonymize_ip, device_type, is_bot, parse_user_agent,
    preferred_language,
};
use sha2::{Digest, Sha256};

/// Per-field toggles: an off field is stored as `NULL`; the row is still written.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Track {
    pub ip_address: bool,
    pub browser: bool,
    pub browser_version: bool,
    pub operating_system: bool,
    pub operating_system_version: bool,
    pub device_type: bool,
    pub referer_url: bool,
    pub browser_language: bool,
}

impl Default for Track {
    fn default() -> Self {
        Self {
            ip_address: true,
            browser: true,
            browser_version: true,
            operating_system: true,
            operating_system_version: true,
            device_type: true,
            referer_url: true,
            browser_language: true,
        }
    }
}

/// Package config. Env vars cover the switches; set the lists in the app's `with_config`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct PageVisitsConfig {
    pub track: Track,
    /// Path globs (`*` wildcard, no leading slash; `/` is the root) that aren't page views.
    pub exclude: Vec<String>,
    /// Route pattern globs, such as `/s/{key}`, for routes a path glob can't target.
    pub exclude_routes: Vec<String>,
    /// `PAGE_VISITS_STORE_BOTS`, default true. False = bot requests aren't stored.
    pub store_bots: bool,
    /// `PAGE_VISITS_REQUIRE_ACCEPT_LANGUAGE`, default true: no `Accept-Language` = bot.
    pub require_accept_language: bool,
    /// `PAGE_VISITS_FLAG_FORGED_SEARCH_REFERER`, default true: `www.google.<app suffix>` = bot.
    pub flag_forged_search_referer: bool,
    /// `PAGE_VISITS_FARM_UA_IP_THRESHOLD`: a user agent seen from more distinct IPs than this in
    /// a day counts as a bot when aggregating. `None` disables.
    pub farm_ua_ip_threshold: Option<usize>,
    /// Status codes not stored: exact (`404`) or `x` ranges (`4xx`, `50x`).
    pub skip_status_codes: Vec<String>,
    /// ASNs (`AS` optional) flagged `is_datacenter`; needs a geo driver that knows the ASN.
    pub datacenter_asns: Vec<String>,
    /// `PAGE_VISITS_STORE_DATACENTER`, default true. False = datacenter visits aren't stored.
    pub store_datacenter: bool,
    /// Append [`TrackPageVisits`] to the `web` group. Default true.
    pub middleware: bool,
    /// `PAGE_VISITS_RETENTION_DAYS`, default 400.
    pub retention_days: u64,
    /// `PAGE_VISITS_SCHEDULE_AGGREGATE_AND_PRUNE_TIME` (default `02:30`);
    /// `PAGE_VISITS_SCHEDULE_AGGREGATE_AND_PRUNE=false` sets `None` (not scheduled).
    pub schedule_at: Option<String>,
    /// `PAGE_VISITS_ANALYTICS_ONLY`, default false: no `ip_*` or `user_agent_hash` stored.
    pub analytics_only: bool,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|&item| item.to_owned()).collect()
}

impl Default for PageVisitsConfig {
    fn default() -> Self {
        Self {
            track: Track::default(),
            exclude: strings(&[
                "admin",
                "admin/*",
                "app",
                "app/*",
                "sw.js",
                "manifest.json",
                "favicon.ico",
                "up",
                "og",
                "og/*",
                "sitemap.xml",
                "llms.txt",
                "robots.txt",
            ]),
            exclude_routes: Vec::new(),
            store_bots: true,
            require_accept_language: true,
            flag_forged_search_referer: true,
            farm_ua_ip_threshold: None,
            skip_status_codes: Vec::new(),
            datacenter_asns: strings(&[
                "AS14618", "AS16509", // Amazon AWS
                "AS15169", "AS396982", // Google Cloud
                "AS8075",   // Microsoft Azure
                "AS132203", "AS45090",  // Tencent Cloud
                "AS136907", // Huawei Cloud
                "AS14061",  // DigitalOcean
                "AS16276",  // OVH
                "AS24940",  // Hetzner
            ]),
            store_datacenter: true,
            middleware: true,
            retention_days: 400,
            schedule_at: Some("02:30".into()),
            analytics_only: false,
        }
    }
}

/// One stored page view.
#[model(table = "page_visits")]
pub struct PageVisit {
    pub id: i64,
    pub visited_at: Timestamp,
    pub path: String,
    pub route: Option<String>,
    pub method: String,
    pub status_code: Option<i32>,
    pub ip_hash: Option<String>,
    pub ip_anonymized: Option<String>,
    pub ip_version: Option<i32>,
    pub device_type: Option<String>,
    pub browser: Option<String>,
    pub browser_version: Option<String>,
    pub operating_system: Option<String>,
    pub operating_system_version: Option<String>,
    pub country: Option<String>,
    pub country_code: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub timezone: Option<String>,
    pub isp: Option<String>,
    pub asn: Option<String>,
    pub referer_url: Option<String>,
    pub referer_host: Option<String>,
    pub referer_type: Option<String>,
    pub browser_language: Option<String>,
    pub user_agent_hash: Option<String>,
    pub utm_source: Option<String>,
    pub utm_medium: Option<String>,
    pub utm_campaign: Option<String>,
    pub utm_term: Option<String>,
    pub utm_content: Option<String>,
    pub is_bot: bool,
    pub is_datacenter: bool,
    pub response_time_ms: Option<i32>,
}

/// Label → count.
pub type Counts = BTreeMap<String, u64>;

/// One aggregated day.
#[model(table = "page_visit_daily_stats")]
pub struct PageVisitDailyStat {
    pub id: i64,
    pub date: Date,
    pub visits_count: i64,
    pub unique_visits_count: i64,
    pub bot_visits_count: i64,
    pub datacenter_visits_count: i64,
    pub device_stats: Option<Json<Counts>>,
    pub browser_stats: Option<Json<Counts>>,
    pub os_stats: Option<Json<Counts>>,
    pub country_stats: Option<Json<Counts>>,
    pub city_stats: Option<Json<Counts>>,
    pub referer_stats: Option<Json<Counts>>,
    pub referer_type_stats: Option<Json<Counts>>,
    pub utm_source_stats: Option<Json<Counts>>,
    pub utm_medium_stats: Option<Json<Counts>>,
    pub utm_campaign_stats: Option<Json<Counts>>,
    pub language_stats: Option<Json<Counts>>,
    /// UTC hour (`"0"`..`"23"`) → count.
    pub hourly_stats: Option<Json<Counts>>,
    /// `count`, `avg`, `min`, `max`, `p50`, `p95`, `p99` (ms), bots included; `None` without data.
    pub response_time_stats: Option<Json<Counts>>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// What the request thread captures; [`track`] turns it into a row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capture {
    pub path: String,
    pub route: Option<String>,
    pub method: String,
    pub status_code: Option<u16>,
    pub ip: String,
    /// CDN geo headers present on the request (the `headers` geo driver reads them).
    pub geo_headers: Vec<(String, String)>,
    pub user_agent: String,
    pub referer_url: Option<String>,
    pub accept_language: Option<String>,
    pub app_host: String,
    pub is_bot: bool,
    /// `utm_source`, `utm_medium`, `utm_campaign`, `utm_term`, `utm_content`.
    pub utm: [Option<String>; 5],
    pub response_time_ms: Option<u64>,
}

/// Laravel's `Str::is`: `*` matches anything, everything else literally.
fn glob(pattern: &str, value: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == value,
        Some((head, rest)) => value.strip_prefix(head).is_some_and(|tail| {
            (0..=tail.len())
                .filter(|&i| tail.is_char_boundary(i))
                .any(|i| glob(rest, &tail[i..]))
        }),
    }
}

fn any_glob(patterns: &[String], value: &str) -> bool {
    patterns.iter().any(|pattern| glob(pattern, value))
}

/// Host of an absolute URL (`https://user@Host:8080/x` → `host`), lowercased.
fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    (!host.is_empty()).then(|| host.to_lowercase())
}

/// Crawlers forge a search referer on the app's own suffix (`www.google.dev.br` for an app on
/// `example.dev.br`). Suffixes real engines use (`com`, a ccTLD, `com.<cc>`, `co.<cc>`) are
/// never flagged.
#[must_use]
pub fn forged_search_referer(app_host: &str, referer: Option<&str>) -> bool {
    let app_host = app_host.to_lowercase();
    let Some((_, suffix)) = app_host.split_once('.') else {
        return false;
    };
    let country = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase());
    // ponytail: a forged google.com.br on a .com.br app passes; use an engine list if that shows up.
    let real = suffix == "com"
        || country(suffix)
        || suffix
            .strip_prefix("com.")
            .or_else(|| suffix.strip_prefix("co."))
            .is_some_and(country);
    if real {
        return false;
    }
    let Some(host) = referer.and_then(url_host) else {
        return false;
    };
    let host = host.strip_prefix("www.").unwrap_or(&host);
    ["google", "bing", "yahoo", "duckduckgo", "baidu", "yandex"]
        .iter()
        .any(|engine| host == format!("{engine}.{suffix}"))
}

/// Whether `asn` (`AS15169 Google LLC`) is in `list` (entries with or without `AS`).
#[must_use]
pub fn is_datacenter(asn: Option<&str>, list: &[String]) -> bool {
    let number = |value: &str| {
        let value = value.trim_start();
        let value = value
            .get(..2)
            .filter(|p| p.eq_ignore_ascii_case("as"))
            .map_or(value, |_| &value[2..]);
        let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty()).then_some(digits)
    };
    asn.and_then(number).is_some_and(|asn| {
        list.iter()
            .any(|entry| number(entry).as_ref() == Some(&asn))
    })
}

fn utm(query: Option<&str>) -> [Option<String>; 5] {
    let mut utm: [Option<String>; 5] = Default::default();
    let keys = [
        "utm_source",
        "utm_medium",
        "utm_campaign",
        "utm_term",
        "utm_content",
    ];
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if let Some(slot) = keys.iter().position(|k| *k == key) {
            utm[slot].get_or_insert_with(|| value.into_owned());
        }
    }
    utm
}

impl Capture {
    /// Snapshot a request (before the response); `None` when it isn't a tracked page view.
    #[must_use]
    pub fn from_request(config: &PageVisitsConfig, request: &Request) -> Option<Self> {
        let path = match request.path().trim_start_matches('/') {
            "" => "/",
            path => path,
        };
        let route = request.current_route().map(|r| r.uri().to_owned());
        if request.method() != "GET"
            || any_glob(&config.exclude, path)
            || route
                .as_deref()
                .is_some_and(|r| any_glob(&config.exclude_routes, r))
        {
            return None;
        }
        let header = |name: &str| request.header(name).map(str::to_owned);
        let user_agent = header("user-agent").unwrap_or_default();
        let accept_language = header("accept-language").filter(|v| !v.trim().is_empty());
        let referer_url = header("referer");
        let app_host = request.host();
        let is_bot = is_bot(&user_agent)
            || (config.require_accept_language && accept_language.is_none())
            || (config.flag_forged_search_referer
                && forged_search_referer(&app_host, referer_url.as_deref()));
        if is_bot && !config.store_bots {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            route,
            method: request.method().to_string(),
            status_code: None,
            ip: request.ip().to_string(),
            geo_headers: GEO_HEADERS
                .iter()
                .filter_map(|&name| header(name).map(|v| (name.to_owned(), v)))
                .collect(),
            user_agent,
            referer_url,
            accept_language,
            app_host,
            is_bot,
            utm: utm(request.uri().query()),
            response_time_ms: None,
        })
    }

    /// Add the response status; `None` when `skip_status_codes` matches it.
    #[must_use]
    pub fn with_status(mut self, config: &PageVisitsConfig, status: u16) -> Option<Self> {
        let skipped = config
            .skip_status_codes
            .iter()
            .any(|code| glob(&code.to_lowercase().replace('x', "*"), &status.to_string()));
        self.status_code = Some(status);
        (!skipped).then_some(self)
    }
}

/// First `limit` characters (columns are sized; strict databases reject longer values).
fn clip(value: Option<String>, limit: usize) -> Option<String> {
    value.map(|v| v.chars().take(limit).collect())
}

fn when<T>(on: bool, value: Option<T>) -> Option<T> {
    value.filter(|_| on)
}

/// Store a captured visit: hashes the IP, parses the user agent, geo-locates, classifies the
/// referer. Returns `None` when it's a datacenter visit and `store_datacenter` is off.
///
/// # Errors
///
/// Fails without a registered `VisitorFingerprintServiceProvider`, or when the insert fails.
pub async fn track(
    config: &PageVisitsConfig,
    capture: Capture,
) -> laravel::Result<Option<PageVisit>> {
    let fingerprint = laravel::container::resolve::<VisitorFingerprint>().await?;
    let geo = if capture.ip.is_empty() {
        laravel_rust_visitor_fingerprint::GeoLocation::default()
    } else {
        let headers: HashMap<String, &str> = capture
            .geo_headers
            .iter()
            .map(|(name, value)| (name.to_lowercase(), value.as_str()))
            .collect();
        fingerprint
            .geo_locate(&capture.ip, |name| {
                headers.get(&name.to_lowercase()).copied()
            })
            .await
    };
    let datacenter = is_datacenter(geo.asn.as_deref(), &config.datacenter_asns);
    if datacenter && !config.store_datacenter {
        return Ok(None);
    }

    let track = &config.track;
    let ip = (track.ip_address && !capture.ip.is_empty() && !config.analytics_only)
        .then_some(capture.ip.as_str());
    let ua = parse_user_agent(&capture.user_agent);
    let referer = when(track.referer_url, capture.referer_url.clone());
    let referer_type = track
        .referer_url
        .then(|| fingerprint.classify_referer(capture.referer_url.as_deref(), &capture.app_host));
    let [utm_source, utm_medium, utm_campaign, utm_term, utm_content] =
        capture.utm.map(|v| clip(v, 255));

    let visit = create!(PageVisit {
        visited_at: Timestamp::now(),
        path: clip(Some(capture.path), 255).unwrap_or_default(),
        route: clip(capture.route, 255),
        method: clip(Some(capture.method), 10).unwrap_or_default(),
        status_code: capture.status_code.map(i32::from),
        ip_hash: ip.map(|ip| fingerprint.hash_ip(ip)),
        ip_anonymized: clip(ip.map(anonymize_ip), 45),
        ip_version: ip
            .and_then(|ip| ip.parse::<IpAddr>().ok())
            .map(|ip| if ip.is_ipv4() { 4 } else { 6 }),
        device_type: when(
            track.device_type,
            Some(device_type(&capture.user_agent).to_owned())
        ),
        browser: when(track.browser, ua.browser.map(str::to_owned)),
        browser_version: clip(when(track.browser_version, ua.browser_version), 255),
        operating_system: when(
            track.operating_system,
            ua.operating_system.map(str::to_owned)
        ),
        operating_system_version: clip(
            when(track.operating_system_version, ua.operating_system_version),
            255
        ),
        country: clip(geo.country, 255),
        country_code: clip(geo.country_code, 2),
        region: clip(geo.region, 255),
        city: clip(geo.city, 255),
        latitude: geo.latitude,
        longitude: geo.longitude,
        timezone: clip(geo.timezone, 255),
        isp: clip(geo.isp, 255),
        asn: clip(geo.asn, 255),
        referer_host: clip(referer.as_deref().and_then(url_host), 255),
        referer_url: clip(referer, 2048),
        referer_type: referer_type.map(str::to_owned),
        browser_language: clip(
            when(
                track.browser_language,
                preferred_language(capture.accept_language.as_deref())
            ),
            20
        ),
        user_agent_hash: (!config.analytics_only)
            .then(|| hex::encode(Sha256::digest(capture.user_agent.as_bytes()))),
        utm_source,
        utm_medium,
        utm_campaign,
        utm_term,
        utm_content,
        is_bot: capture.is_bot,
        is_datacenter: datacenter,
        response_time_ms: capture
            .response_time_ms
            .map(|ms| i32::try_from(ms).unwrap_or(i32::MAX)),
    })
    .await?;
    Ok(Some(visit))
}

/// Captures every tracked `GET` and stores it in a background task, so the response isn't
/// delayed. A tracking failure never fails the request.
#[derive(Clone)]
pub struct TrackPageVisits {
    config: Arc<PageVisitsConfig>,
}

impl TrackPageVisits {
    #[must_use]
    pub fn new(config: PageVisitsConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

impl Middleware for TrackPageVisits {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let started = Instant::now();
        let capture = Capture::from_request(&self.config, &request);
        let response = next.run(request).await;
        if let Some(mut capture) =
            capture.and_then(|c| c.with_status(&self.config, response.status().as_u16()))
        {
            capture.response_time_ms = u64::try_from(started.elapsed().as_millis()).ok();
            let config = Arc::clone(&self.config);
            // ponytail: in-process, not durable (lost on crash); a queued job if that matters.
            let _ =
                laravel::task::background(async move { track(&config, capture).await.map(|_| ()) });
        }
        Ok(response)
    }
}

fn hour(at: Timestamp) -> String {
    (at.as_second().rem_euclid(86_400) / 3_600).to_string()
}

fn count<'a>(rows: impl Iterator<Item = Option<&'a str>>) -> Option<Json<Counts>> {
    let mut counts = Counts::new();
    for label in rows.flatten().filter(|label| !label.is_empty()) {
        *counts.entry(label.to_owned()).or_default() += 1;
    }
    Some(Json(counts))
}

/// Nearest-rank stats over the response times; `None` when there are none.
fn response_times(mut times: Vec<u64>) -> Option<Json<Counts>> {
    if times.is_empty() {
        return None;
    }
    times.sort_unstable();
    let n = times.len() as u64;
    let rank = |p: u64| times[usize::try_from((p * n).div_ceil(100).max(1) - 1).unwrap_or(0)];
    let sum: u64 = times.iter().sum();
    Some(Json(Counts::from([
        ("count".into(), n),
        ("avg".into(), (sum + n / 2) / n),
        ("min".into(), times[0]),
        ("max".into(), times[times.len() - 1]),
        ("p50".into(), rank(50)),
        ("p95".into(), rank(95)),
        ("p99".into(), rank(99)),
    ])))
}

fn as_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Fold one UTC day of visits into `page_visit_daily_stats` (replacing that day's row).
///
/// Bots and user-agent farms go to `bot_visits_count`; non-bot datacenter visits to
/// `datacenter_visits_count`; everything else is the audience (`visits_count`, unique IPs and
/// every breakdown).
///
/// # Errors
///
/// Fails when a query fails.
pub async fn aggregate(
    config: &PageVisitsConfig,
    date: Date,
) -> laravel::Result<PageVisitDailyStat> {
    let from: Timestamp = format!("{date}T00:00:00Z").parse()?;
    let to = from + Duration::from_secs(86_400);
    // ponytail: loads the day into memory; move to GROUP BY queries if a day gets too big.
    let rows = PageVisit::query()
        .filter(PageVisit::visited_at.ge(from) & PageVisit::visited_at.lt(to))
        .get()
        .await?;

    let mut ips: HashMap<&str, HashSet<&str>> = HashMap::new();
    for row in &rows {
        if let (Some(ua), Some(ip)) = (&row.user_agent_hash, &row.ip_hash) {
            ips.entry(ua).or_default().insert(ip);
        }
    }
    let farm: HashSet<&str> = config
        .farm_ua_ip_threshold
        .map_or_else(HashSet::new, |max| {
            ips.into_iter()
                .filter(|(_, ips)| ips.len() > max)
                .map(|(ua, _)| ua)
                .collect()
        });
    let bot = |row: &PageVisit| {
        row.is_bot
            || row
                .user_agent_hash
                .as_deref()
                .is_some_and(|ua| farm.contains(ua))
    };
    let humans: Vec<&PageVisit> = rows
        .iter()
        .filter(|r| !bot(r) && !r.is_datacenter)
        .collect();
    let by = |column: fn(&PageVisit) -> Option<&str>| count(humans.iter().map(|r| column(r)));
    let unique: HashSet<&str> = humans.iter().filter_map(|r| r.ip_hash.as_deref()).collect();

    PageVisitDailyStat::query()
        .filter(PageVisitDailyStat::date.eq(date))
        .delete()
        .await?;
    create!(PageVisitDailyStat {
        date,
        visits_count: as_i64(humans.len()),
        unique_visits_count: as_i64(unique.len()),
        bot_visits_count: as_i64(rows.iter().filter(|r| bot(r)).count()),
        datacenter_visits_count: as_i64(rows.iter().filter(|r| !bot(r) && r.is_datacenter).count()),
        device_stats: by(|r| r.device_type.as_deref()),
        browser_stats: by(|r| r.browser.as_deref()),
        os_stats: by(|r| r.operating_system.as_deref()),
        country_stats: by(|r| r.country_code.as_deref()),
        city_stats: by(|r| r.city.as_deref()),
        referer_stats: by(|r| r.referer_host.as_deref()),
        referer_type_stats: by(|r| r.referer_type.as_deref()),
        utm_source_stats: by(|r| r.utm_source.as_deref()),
        utm_medium_stats: by(|r| r.utm_medium.as_deref()),
        utm_campaign_stats: by(|r| r.utm_campaign.as_deref()),
        language_stats: by(|r| r.browser_language.as_deref()),
        hourly_stats: {
            let hours: Vec<String> = humans.iter().map(|r| hour(r.visited_at)).collect();
            count(hours.iter().map(|h| Some(h.as_str())))
        },
        response_time_stats: response_times(
            rows.iter()
                .filter_map(|r| r.response_time_ms.and_then(|ms| u64::try_from(ms).ok()))
                .collect()
        ),
    })
    .await
}

/// Delete visits older than `retention_days`. Returns how many.
///
/// # Errors
///
/// Fails when the delete fails.
pub async fn prune(retention_days: u64) -> laravel::Result<u64> {
    let cutoff = Timestamp::now() - Duration::from_secs(retention_days * 86_400);
    PageVisit::query()
        .filter(PageVisit::visited_at.lt(cutoff))
        .delete()
        .await
}

impl PageVisit {
    /// Every visit recorded for `ip` (matched by its salted hash), for a data-subject export.
    ///
    /// # Errors
    ///
    /// Fails without a registered `VisitorFingerprintServiceProvider`, or when the query fails.
    pub async fn for_ip(ip: &str) -> laravel::Result<Vec<Self>> {
        let hash = laravel::container::resolve::<VisitorFingerprint>()
            .await?
            .hash_ip(ip);
        Self::query()
            .filter(Self::ip_hash.eq(Some(hash)))
            .get()
            .await
    }

    /// Delete every visit recorded for `ip` (right to erasure). Returns how many.
    ///
    /// # Errors
    ///
    /// As [`Self::for_ip`].
    pub async fn forget_ip(ip: &str) -> laravel::Result<u64> {
        let hash = laravel::container::resolve::<VisitorFingerprint>()
            .await?
            .hash_ip(ip);
        Self::query()
            .filter(Self::ip_hash.eq(Some(hash)))
            .delete()
            .await
    }
}

/// `page-visits:aggregate-and-prune [--date YYYY-MM-DD]` (default: yesterday).
#[derive(clap::Parser)]
#[command(
    name = "page-visits:aggregate-and-prune",
    about = "Aggregate visits into page_visit_daily_stats and prune expired visit rows"
)]
pub struct AggregateAndPruneCommand {
    /// Date to aggregate (YYYY-MM-DD), defaults to yesterday.
    #[arg(long)]
    date: Option<String>,
}

async fn aggregate_and_prune(date: Option<Date>) -> laravel::Result<(PageVisitDailyStat, u64)> {
    let config = laravel::config::config()
        .section::<PageVisitsConfig>()
        .clone();
    let date = match date {
        Some(date) => date,
        None => laravel::time::today().yesterday()?,
    };
    let stats = aggregate(&config, date).await?;
    Ok((stats, prune(config.retention_days).await?))
}

#[laravel::console::command]
impl AggregateAndPruneCommand {
    async fn handle(self) -> laravel::Result<()> {
        let date = self.date.as_deref().map(str::parse).transpose()?;
        let (stats, pruned) = aggregate_and_prune(date).await?;
        println!(
            "Aggregated {}: {} visits. Pruned {pruned} visit row(s).",
            stats.date, stats.visits_count
        );
        Ok(())
    }
}

/// Reads `PAGE_VISITS_*`, registers the migration, the middleware (`web` group), the
/// `page-visits:aggregate-and-prune` command and its daily schedule.
pub struct PageVisitsServiceProvider;

impl ServiceProvider for PageVisitsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let defaults = PageVisitsConfig::default();
        let flag = |name: &str, default: bool| env.get::<bool>(name).unwrap_or(default);
        let scheduled = flag("PAGE_VISITS_SCHEDULE_AGGREGATE_AND_PRUNE", true);
        config.set(PageVisitsConfig {
            store_bots: flag("PAGE_VISITS_STORE_BOTS", defaults.store_bots),
            require_accept_language: flag(
                "PAGE_VISITS_REQUIRE_ACCEPT_LANGUAGE",
                defaults.require_accept_language,
            ),
            flag_forged_search_referer: flag(
                "PAGE_VISITS_FLAG_FORGED_SEARCH_REFERER",
                defaults.flag_forged_search_referer,
            ),
            farm_ua_ip_threshold: env
                .get::<usize>("PAGE_VISITS_FARM_UA_IP_THRESHOLD")
                .filter(|&n| n > 0),
            store_datacenter: flag("PAGE_VISITS_STORE_DATACENTER", defaults.store_datacenter),
            retention_days: env
                .get("PAGE_VISITS_RETENTION_DAYS")
                .unwrap_or(defaults.retention_days),
            schedule_at: scheduled.then(|| {
                env.get("PAGE_VISITS_SCHEDULE_AGGREGATE_AND_PRUNE_TIME")
                    .unwrap_or_else(|| "02:30".into())
            }),
            analytics_only: flag("PAGE_VISITS_ANALYTICS_ONLY", defaults.analytics_only),
            ..defaults
        });
    }

    fn register(&self, app: &mut Registrar) {
        let config = app.config().section::<PageVisitsConfig>().clone();
        app.migrations().add(migrations());
        app.commands().add::<AggregateAndPruneCommand>();
        if let Some(at) = &config.schedule_at {
            app.schedule()
                .call(|| async { aggregate_and_prune(None).await.map(|_| ()) })
                .name("page-visits:aggregate-and-prune")
                .daily_at(at);
        }
        if config.middleware {
            let middleware = TrackPageVisits::new(config);
            app.middleware().web(move |web| {
                web.append(middleware);
            });
        }
    }
}

laravel::db::migrations!(fn migrations = "database/migrations");
