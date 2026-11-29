mod adapters;
mod models;
mod notify;
mod placers;
mod rules;
mod scheduler;
mod api;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::sync::Arc;

/// Stock Sentinel —— 多商家 VPS 库存监听 + 规则自动下单到待付款 + 飞书通知 + Web UI
#[derive(Parser, Debug)]
#[command(name = "stock-sentinel", version, about)]
struct Cli {
    /// 配置文件路径（TOML）。不传则用默认值 + 环境变量。
    #[arg(short, long, default_value = "config.toml")]
    config: Option<String>,
    /// 数据库路径，覆盖配置文件。
    #[arg(long)]
    db: Option<String>,
    /// 监听地址，覆盖配置文件。
    #[arg(long)]
    listen: Option<String>,
    /// 打印解析后的配置并退出。
    #[arg(long)]
    dump_config: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 只跑一次抓取并打印，不起服务。用于调试适配器。
    FetchOnce {
        /// 商家 id，不传则全部启用的商家。
        #[arg(short, long)]
        merchant: Option<String>,
    },
    /// 发一条测试通知。
    TestNotify,
    /// 生成一个随机的 SENTINEL_KEY。
    GenKey,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,sqlx=warn")),
        )
        .with_target(true)
        .with_timer(tracing_subscriber::fmt::time::OffsetTime::new(
            time::UtcOffset::from_hms(8, 0, 0).expect("固定 +08:00"),
            time::macros::format_description!("[month]-[day] [hour]:[minute]:[second]"),
        ))
        .init();

    let mut settings = load_settings(cli.config.as_deref())?;
    if let Some(d) = &cli.db { settings.db_path = d.clone(); }
    if let Some(l) = &cli.listen { settings.listen = l.clone(); }
    if cli.dump_config {
        println!("{}", toml::to_string_pretty(&settings)?);
        return Ok(());
    }

    match cli.cmd {
        Some(Cmd::GenKey) => {
            let k: String = uuid::Uuid::new_v4().simple().to_string().chars().take(24).collect();
            println!("{k}");
            return Ok(());
        }
        Some(Cmd::TestNotify) => {
            let n = notify::Notifier::new(settings.proxy.clone());
            match n.ping().await {
                Ok(m) => println!("{m}"),
                Err(e) => eprintln!("失败：{e:#}"),
            }
            return Ok(());
        }
        Some(Cmd::FetchOnce { merchant }) => {
            let db = db::open(&settings.db_path).await?;
            seed_merchants(&db).await?;
            let client = adapters::http_client(settings.proxy.as_deref())?;
            let ms = match merchant {
                Some(id) => vec![sqlx::query_as::<_, models::Merchant>("SELECT * FROM merchants WHERE id = ?").bind(id).fetch_one(&db).await?],
                None => sqlx::query_as::<_, models::Merchant>("SELECT * FROM merchants WHERE enabled = 1").fetch_all(&db).await?,
            };
            for m in ms {
                let a = adapters::build(&m)?;
                let t = std::time::Instant::now();
                match a.fetch(&client, &m).await {
                    Ok(o) => {
                        // fetch-once 也落库，方便「先看一眼再决定盯不盯」；不产生事件、不触发规则。
                        if let Err(e) = scheduler::ingest_once(&db, &m, &o).await { eprintln!("落库失败：{e:#}"); }
                        println!("✅ {} 抓到 {} 个套餐，{}ms", m.id, o.products.len(), t.elapsed().as_millis());
                        for p in o.products.iter().take(6) {
                            println!("   [{:?}] {} {} {:?}", p.status, p.key, p.name, p.price.raw);
                        }
                        if o.products.len() > 6 { println!("   … 还有 {} 个", o.products.len() - 6); }
                    }
                    Err(e) => println!("❌ {} 失败：{e:#}", m.id),
                }
            }
            return Ok(());
        }
        None => {}
    }

    run(settings).await
}

fn load_settings(path: Option<&str>) -> Result<models::Settings> {
    let mut s = models::Settings::default();
    if let Some(p) = path {
        if std::path::Path::new(p).exists() {
            let text = std::fs::read_to_string(p)?;
            let v: toml::Value = toml::from_str(&text)?;
            if let Some(l) = v.get("listen").and_then(|x| x.as_str()) { s.listen = l.into(); }
            if let Some(d) = v.get("db_path").and_then(|x| x.as_str()) { s.db_path = d.into(); }
            if let Some(f) = v.get("feishu").and_then(|x| x.as_table()) {
                s.feishu_app_id = f.get("app_id").and_then(|x| x.as_str()).map(String::from);
                s.feishu_app_secret = f.get("app_secret").and_then(|x| x.as_str()).map(String::from);
                s.feishu_chat_id = f.get("chat_id").and_then(|x| x.as_str()).map(String::from);
            }
            if let Some(p) = v.get("proxy").and_then(|x| x.as_str()) { s.proxy = Some(p.into()); }
            if let Some(l) = v.get("log_level").and_then(|x| x.as_str()) { s.log_level = l.into(); }
        }
    }
    if let Ok(l) = std::env::var("SENTINEL_LISTEN") { s.listen = l; }
    if let Ok(d) = std::env::var("SENTINEL_DB") { s.db_path = d; }
    if let Ok(p) = std::env::var("SENTINEL_PROXY") { s.proxy = Some(p); }
    Ok(s)
}

mod db {
    use super::*;
    pub async fn open(path: &str) -> Result<sqlx::SqlitePool> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(4).connect_with(opts).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(pool)
    }
}

async fn run(settings: models::Settings) -> Result<()> {
    let db = db::open(&settings.db_path).await?;
    seed_merchants(&db).await?;

    let notifier = notify::Notifier::new(settings.proxy.clone());
    let (engine, mut flip_rx) = scheduler::Engine::new(db.clone(), settings.proxy.clone());
    let engine = engine.clone();
    let handles = engine.spawn_all();

    // 规则引擎：收翻转，评估规则
    let rule_eng = Arc::new(rules::RuleEngine { db: db.clone(), proxy: settings.proxy.clone(), notify: notifier.clone() });
    let rule_task = tokio::spawn(async move {
        while let Some(f) = flip_rx.recv().await {
            rule_eng.on_flip(&f).await;
            // SSE 广播
            let _ = api::broadcast(api::SseEvent::Flip {
                seq: f.event.seq, kind: f.event.kind.clone(), merchant: f.merchant.name.clone(),
                product: f.event.product_name.clone(), ts: f.event.ts.clone(),
            }).await;
        }
    });

    // 清理任务
    let cleanup_db = db.clone();
    let cleanup = tokio::spawn(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            let _ = iv.tick().await;
            scheduler::cleanup(cleanup_db.clone()).await;
        }
    });

    let app = api::router(db.clone(), notifier.clone(), settings.proxy.clone())?;
    let listener = tokio::net::TcpListener::bind(&settings.listen).await?;
    tracing::info!("🚀 Stock Sentinel 监听 http://{}", settings.listen);
    axum::serve(listener, app).await?;
    for h in handles { h.abort(); }
    rule_task.abort();
    cleanup.abort();
    Ok(())
}

/// 首次启动预置两家：RAKsmart（3.99）+ StockPing 聚合（BWH）。
async fn seed_merchants(db: &sqlx::SqlitePool) -> Result<()> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM merchants").fetch_one(db).await?;
    if n > 0 { return Ok(()); }
    let now = models::now_iso();
    let rows = [
        ("raksmart", "RAKsmart", "raksmart", r#"{"pid":"1889","product_id":"prod_01JMDSD0NVTZYWAW3X2TMZDYS7","variants":[{"name":"2C2G 精品CN2 1T 秒杀","plan":322485,"configoptions":{"29329":322219,"29330":322485,"29331":363316,"29332":322225,"29333":346588,"29334":322229,"29343":322246,"31352":346151,"31354":"0","31356":"1","31358":346158,"31383":346207,"31384":346220,"31385":346235,"31386":346244,"31387":346257,"31450":346591,"31451":"0","31452":346611,"31555":348525,"33050":373777,"33081":373809,"33110":386738,"33311":376318,"33358":376365,"33371":387530,"33382":378155,"33386":378176,"33393":384965,"33685":394694},"activity_id":"act_01M4T3RJV0T8ZJXJWNPVGFVNFE","sample_id":"psam_01M1DCAZ9M39Y4VX31G2ZZAA1F"}],"order_payload":{"pid":"1889","product_id":"prod_01JMDSD0NVTZYWAW3X2TMZDYS7","billingcycle":"One Time/Monthly","quantity":1,"activity_id":"act_01M4T3RJV0T8ZJXJWNPVGFVNFE","price_list_id":"","configoptions_data":{"29329":322219,"29330":322485,"29331":363316,"29332":322225,"29333":346588,"29334":322229,"29343":322246,"31352":346151,"31354":"0","31356":"1","31358":346158,"31383":346207,"31384":346220,"31385":346235,"31386":346244,"31387":346257,"31450":346591,"31451":"0","31452":346611,"31555":348525,"33050":373777,"33081":373809,"33110":386738,"33311":376318,"33358":376365,"33371":387530,"33382":378155,"33386":378176,"33393":384965,"33685":394694},"customfields_data":{"16283":"on","18502":"on","18564":"on"},"sample_id":"psam_01M1DCAZ9M39Y4VX31G2ZZAA1F","aff_id":0,"aff_rtype":"","language":"chinese-cn","group_id":"","notes":"","agree_terms":1,"credentials":"include"}}"#, 60, "https://billing.raksmart.com"),
        ("bwh", "BandwagonHost", "stockping", r#"{"merchant":"bwh","base":"https://stockping.meowvps.com"}"#, 15, "https://bwh81.net"),
        ("dmit", "DMIT", "stockping", r#"{"merchant":"dmit","base":"https://stockping.meowvps.com"}"#, 15, "https://www.dmit.io"),
        ("vps", "V.PS", "stockping", r#"{"merchant":"vps","base":"https://stockping.meowvps.com"}"#, 15, "https://v.ps"),
        // OVH：公开可用性接口，不需要登录；下单要 API 密钥（待填）
        ("ovh", "OVH", "ovh", r#"{"plan_code":"27skle06-v1","base":"https://eu.api.ovh.com","datacenters":["gra","rbx","sbg","bhs","fra","lon","waw"]}"#, 60, "https://www.ovh.com"),
        // DartNode：Cloudflare 后面，靠本机 Chrome 取页面
        ("dartnode", "DartNode", "dartnode", r#"{"url":"https://dartnode.com/landing/black-friday","base":"https://dartnode.com"}"#, 120, "https://dartnode.com"),
    ];
    for (id, name, adapter, cfg, iv, base) in rows {
        sqlx::query("INSERT OR IGNORE INTO merchants (id,name,adapter,config,poll_interval_s,enabled,base_url,created_at,updated_at) VALUES (?,?,?,?,?,1,?,?,?)")
            .bind(id).bind(name).bind(adapter).bind(cfg).bind(iv).bind(base).bind(&now).bind(&now)
            .execute(db).await?;
    }
    tracing::info!("预置了 {} 家商家", rows.len());
    Ok(())
}
