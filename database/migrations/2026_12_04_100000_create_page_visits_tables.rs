use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("page_visits", |table| {
            table.id();
            table.timestamp("visited_at");
            table.string("path");
            // Route pattern, such as `/posts/{post}` (laravel-rust routes have no names).
            table.string("route").nullable();
            table.string("method").length(10);
            table.integer("status_code").nullable();

            table.string("ip_hash").length(64).nullable();
            table.string("ip_anonymized").length(45).nullable();
            table.integer("ip_version").nullable();

            table.string("device_type").length(20).nullable();
            table.string("browser").nullable();
            table.string("browser_version").nullable();
            table.string("operating_system").nullable();
            table.string("operating_system_version").nullable();

            table.string("country").nullable();
            table.string("country_code").length(2).nullable();
            table.string("region").nullable();
            table.string("city").nullable();
            table.double("latitude").nullable();
            table.double("longitude").nullable();
            table.string("timezone").nullable();
            table.string("isp").nullable();
            table.string("asn").nullable();

            table.string("referer_url").length(2048).nullable();
            table.string("referer_host").nullable();
            table.string("referer_type").length(20).nullable();

            table.string("browser_language").length(20).nullable();
            table.string("user_agent_hash").length(64).nullable();

            table.string("utm_source").nullable();
            table.string("utm_medium").nullable();
            table.string("utm_campaign").nullable();
            table.string("utm_term").nullable();
            table.string("utm_content").nullable();

            table.boolean("is_bot").default(false);
            table.boolean("is_datacenter").default(false);
            table.integer("response_time_ms").nullable();

            table.index(["visited_at"]);
            table.index(["path"]);
        })
        .await?;

    tx.schema()
        .create("page_visit_daily_stats", |table| {
            table.id();
            table.date("date").unique();
            table.big_integer("visits_count").default(0);
            table.big_integer("unique_visits_count").default(0);
            table.big_integer("bot_visits_count").default(0);
            table.big_integer("datacenter_visits_count").default(0);
            for column in [
                "device_stats",
                "browser_stats",
                "os_stats",
                "country_stats",
                "city_stats",
                "referer_stats",
                "referer_type_stats",
                "utm_source_stats",
                "utm_medium_stats",
                "utm_campaign_stats",
                "language_stats",
                "hourly_stats",
                "response_time_stats",
            ] {
                table.json(column).nullable();
            }
            table.timestamps();
        })
        .await?;
    Ok(())
}
