use std::time::Duration;

use laravel::config::Env;
use laravel::testing::prelude::*;
use laravel_rust_page_visits::{
    Capture, PageVisit, PageVisitsConfig, PageVisitsServiceProvider, aggregate,
    forged_search_referer, is_datacenter, prune, track,
};
use laravel_rust_visitor_fingerprint::VisitorFingerprintServiceProvider;

const CHROME: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const FIREFOX: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0";

fn app(db: &str) -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            (
                "APP_KEY",
                "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            ),
            ("SESSION_DRIVER", "memory"),
            ("DB_CONNECTION", "primary"),
            (
                "DATABASE_URL",
                &format!("sqlite://target/page-visits-{db}.sqlite?mode=rwc"),
            ),
        ]))
        .with_providers(|providers| {
            providers.add(VisitorFingerprintServiceProvider);
            providers.add(PageVisitsServiceProvider);
        })
        .with_routing(|route, _| {
            route.web(|route| {
                route.get("/", || async { "home" });
                route.get("/posts/{post}", || async { "post" });
                route.get("/admin", || async { "admin" });
            });
        })
        .refresh_database()
        .create()
}

async fn visits(app: &Application, at_least: usize) -> Vec<PageVisit> {
    // The middleware stores in a background task: wait for it.
    for _ in 0..100 {
        let rows = app
            .scope(async || PageVisit::query().get().await.unwrap())
            .await;
        if rows.len() >= at_least {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {at_least} visit(s)");
}

#[tokio::test]
async fn the_middleware_stores_page_views() {
    let app = app("middleware");
    app.get("/posts/7?utm_source=news&utm_campaign=launch")
        .header("user-agent", CHROME)
        .header("accept-language", "pt-BR,pt;q=0.9")
        .header("referer", "https://www.google.com/search?q=x")
        .header("cf-ipcountry", "BR")
        .await
        .assert_ok();
    app.get("/admin")
        .header("user-agent", CHROME)
        .header("accept-language", "en")
        .await
        .assert_ok();
    app.get("/")
        .header("user-agent", "curl/8.0")
        .await
        .assert_ok();

    let rows = visits(&app, 2).await;
    assert_eq!(rows.len(), 2, "/admin is excluded");
    let post = rows.iter().find(|r| r.path == "posts/7").unwrap();
    assert_eq!(post.route.as_deref(), Some("/posts/{post}"));
    assert_eq!(post.method, "GET");
    assert_eq!(post.status_code, Some(200));
    assert!(!post.is_bot);
    assert_eq!(post.browser.as_deref(), Some("Chrome"));
    assert_eq!(post.operating_system.as_deref(), Some("Windows"));
    assert_eq!(post.device_type.as_deref(), Some("desktop"));
    assert_eq!(post.browser_language.as_deref(), Some("pt-BR"));
    assert_eq!(post.country_code.as_deref(), Some("BR"));
    assert_eq!(post.referer_host.as_deref(), Some("www.google.com"));
    assert_eq!(post.referer_type.as_deref(), Some("search"));
    assert_eq!(post.utm_source.as_deref(), Some("news"));
    assert_eq!(post.utm_campaign.as_deref(), Some("launch"));
    assert_eq!(post.ip_hash.as_ref().map(String::len), Some(64));
    assert!(post.response_time_ms.is_some());

    let home = rows.iter().find(|r| r.path == "/").unwrap();
    assert!(home.is_bot, "curl, and no Accept-Language");
}

fn capture(ip: &str, user_agent: &str, ms: u64) -> Capture {
    Capture {
        path: "/".into(),
        method: "GET".into(),
        status_code: Some(200),
        ip: ip.into(),
        user_agent: user_agent.into(),
        accept_language: Some("en".into()),
        app_host: "example.com".into(),
        response_time_ms: Some(ms),
        ..Capture::default()
    }
}

#[tokio::test]
async fn aggregate_splits_audience_bots_and_farms_then_prune() {
    let app = app("aggregate");
    app.scope(async || {
        let config = PageVisitsConfig {
            farm_ua_ip_threshold: Some(1),
            ..PageVisitsConfig::default()
        };
        // Firefox from two IPs = a farm at threshold 1; Chrome from one IP twice = audience.
        for (ip, ua, ms) in [
            ("10.0.0.1", CHROME, 10),
            ("10.0.0.1", CHROME, 30),
            ("10.0.0.2", FIREFOX, 20),
            ("10.0.0.3", FIREFOX, 40),
        ] {
            track(&config, capture(ip, ua, ms)).await?.unwrap();
        }
        let bot = Capture {
            is_bot: true,
            ..capture("10.0.0.9", "curl/8.0", 50)
        };
        track(&config, bot).await?.unwrap();

        let stats = aggregate(&config, laravel::time::today()).await?;
        assert_eq!(stats.visits_count, 2);
        assert_eq!(stats.unique_visits_count, 1);
        assert_eq!(stats.bot_visits_count, 3);
        assert_eq!(stats.datacenter_visits_count, 0);
        let browsers = &stats.browser_stats.as_ref().unwrap().0;
        assert_eq!(browsers.get("Chrome"), Some(&2));
        assert!(!browsers.contains_key("Firefox"));
        let times = &stats.response_time_stats.as_ref().unwrap().0;
        assert_eq!(
            [
                times["count"],
                times["avg"],
                times["min"],
                times["max"],
                times["p50"]
            ],
            [5, 30, 10, 50, 30]
        );

        // Re-running replaces the day's row.
        aggregate(&PageVisitsConfig::default(), laravel::time::today()).await?;
        let rerun = aggregate(&PageVisitsConfig::default(), laravel::time::today()).await?;
        assert_eq!(rerun.visits_count, 4, "no farm threshold");

        assert_eq!(PageVisit::for_ip("10.0.0.1").await?.len(), 2);
        assert_eq!(PageVisit::forget_ip("10.0.0.1").await?, 2);
        assert_eq!(prune(400).await?, 0);
        assert_eq!(prune(0).await?, 3);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[test]
fn forged_referers_and_datacenter_asns() {
    let forged = |host, referer| forged_search_referer(host, Some(referer));
    assert!(forged("example.dev.br", "https://www.google.dev.br/"));
    assert!(!forged("example.dev.br", "https://www.google.com/"));
    assert!(!forged("example.com.br", "https://www.google.com.br/"));
    assert!(!forged("example.io", "https://www.google.io/"));

    let list = vec!["AS15169".to_owned(), "24940".to_owned()];
    assert!(is_datacenter(Some("AS15169 Google LLC"), &list));
    assert!(is_datacenter(Some("as24940"), &list));
    assert!(!is_datacenter(Some("AS1"), &list));
    assert!(!is_datacenter(None, &list));
}
