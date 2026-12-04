![Laravel Rust Page Visits](banners/laravel-rust-page-visits.png)

# Laravel Rust Page Visits

[![Release](https://img.shields.io/github/v/release/jeffersongoncalves/laravel-rust-page-visits?style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-page-visits/releases)
[![Tests](https://img.shields.io/github/actions/workflow/status/jeffersongoncalves/laravel-rust-page-visits/tests.yml?branch=main&label=tests&style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-page-visits/actions/workflows/tests.yml)
[![License](https://img.shields.io/github/license/jeffersongoncalves/laravel-rust-page-visits?style=flat-square)](LICENSE.md)

Page-view tracking for [Laravel for Rust](https://laravel.com/rust). For every `GET` on your `web` routes it stores:

- device, browser and OS (with versions)
- geo (country, region, city, coordinates, timezone, ISP, ASN)
- referer URL, host and type (direct, internal, social, email, search)
- browser language, UTM tags and response time
- a salted IP hash plus the anonymized IP
- a bot flag and a datacenter flag

A daily command folds each day into `page_visit_daily_stats` and prunes old rows. The stats hold totals, unique visitors, bots and per-dimension breakdowns.

Rust port of [jeffersongoncalves/laravel-page-visits](https://github.com/jeffersongoncalves/laravel-page-visits). Fingerprinting comes from [laravel-rust-visitor-fingerprint](https://github.com/jeffersongoncalves/laravel-rust-visitor-fingerprint).

> Laravel for Rust is in beta (0.x). This crate follows it and may break with it until 1.0.

## Installation

```toml
[dependencies]
laravel-rust-page-visits = { git = "https://github.com/jeffersongoncalves/laravel-rust-page-visits" }
laravel-rust-visitor-fingerprint = { git = "https://github.com/jeffersongoncalves/laravel-rust-visitor-fingerprint" }
```

```rust
use laravel_rust_page_visits::PageVisitsServiceProvider;
use laravel_rust_visitor_fingerprint::VisitorFingerprintServiceProvider;

.with_providers(|providers| {
    providers.add(VisitorFingerprintServiceProvider);
    providers.add(PageVisitsServiceProvider);
})
```

Then run `migrate`. The provider registers:

- the migration (`page_visits`, `page_visit_daily_stats`)
- the `TrackPageVisits` middleware, appended to the `web` group
- the `page-visits:aggregate-and-prune` command, scheduled daily at 02:30

Geo-IP, the IP hash salt and the referer lists come from the visitor-fingerprint config (`VISITOR_FINGERPRINT_*`).

## Configuration

| Env | Default |
|---|---|
| `PAGE_VISITS_STORE_BOTS` | `true` (false = bot requests aren't stored) |
| `PAGE_VISITS_REQUIRE_ACCEPT_LANGUAGE` | `true` (no `Accept-Language` = bot) |
| `PAGE_VISITS_FLAG_FORGED_SEARCH_REFERER` | `true` (`www.google.<your suffix>` = bot) |
| `PAGE_VISITS_FARM_UA_IP_THRESHOLD` | off (a user agent from more IPs than this in a day counts as a bot) |
| `PAGE_VISITS_STORE_DATACENTER` | `true` (false = datacenter ASNs aren't stored) |
| `PAGE_VISITS_RETENTION_DAYS` | `400` |
| `PAGE_VISITS_SCHEDULE_AGGREGATE_AND_PRUNE` | `true` |
| `PAGE_VISITS_SCHEDULE_AGGREGATE_AND_PRUNE_TIME` | `02:30` |
| `PAGE_VISITS_ANALYTICS_ONLY` | `false` (true = no IP hash, anonymized IP or user-agent hash) |

Set the rest of `PageVisitsConfig` in your app's `with_config`:

- `track`: per-field toggles. A field that is off is stored as `NULL`.
- `exclude`: path globs. Defaults are `admin/*`, `app/*`, `robots.txt` and the like.
- `exclude_routes`: route pattern globs.
- `skip_status_codes`: for example `404` or `5xx`.
- `datacenter_asns`: defaults are AWS, GCP, Azure, Tencent, Huawei, DigitalOcean, OVH and Hetzner.
- `middleware`: set it to `false` and attach `TrackPageVisits` yourself.

## Usage

Visits record themselves. Read them with the models:

```rust
use laravel_rust_page_visits::{PageVisit, PageVisitDailyStat};

let since = Timestamp::now() - Duration::from_secs(3600);
let last_hour = PageVisit::query()
    .filter(PageVisit::visited_at.ge(since) & PageVisit::is_bot.eq(false))
    .count()
    .await?;
let last_30 = PageVisitDailyStat::query()
    .order_by(PageVisitDailyStat::date.desc())
    .limit(30)
    .get()
    .await?;
```

To fold a specific day by hand:

```bash
cargo run -- page-visits:aggregate-and-prune --date 2026-12-01
```

How a day is counted:

- **Audience:** `visits_count`, `unique_visits_count` and every breakdown leave out bots, user-agent farms and datacenter traffic.
- **Bots:** `bot_visits_count` holds bots and user-agent farms. Datacenter visits that aren't bots go to `datacenter_visits_count`.
- **Response times:** `response_time_stats` gives count, avg, min, max, p50, p95 and p99 in ms. It includes bots, because it measures server load.

For data-subject requests:

- `PageVisit::for_ip(ip)` exports the visits recorded for an IP.
- `PageVisit::forget_ip(ip)` deletes them.

Both match the IP by its salted hash.

## Differences from the PHP package

- **Storage happens in-process.** The capture is stored in a background task (`laravel::task::background`), not a queued job, so the response isn't delayed. A crash can lose a few visits.
- **No route names.** Laravel for Rust routes have no names. The `route` column holds the route pattern (`/posts/{post}`), and `exclude_routes` globs on it.
- **Column changes.** There is no `locale` column, because the framework has no app locale; `browser_language` covers it. The PHP `is_vpn`, `is_proxy` and `is_tor` columns, which were always false, are dropped.
- **Fixed table names:** `page_visits` and `page_visit_daily_stats`.
- **Aggregation reads the day into memory.** Re-running a day replaces its row.

## Testing

```bash
cargo test
```

## License

The MIT License (MIT). See [LICENSE](LICENSE.md).
