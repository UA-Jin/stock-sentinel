//! 调度器：每家一条独立节奏的抓取循环，抓回来后做状态比对、落事件、触发规则。
//!
//! 设计要点：
//! - **每家一个 tokio task**，不是单进程轮询。这样 1 秒的不会被 10 秒的拖慢（StockPing 就是单循环，所以它的 1s 家实际 2–4s）。
//! - **失败退避**：连续失败按 2 倍拉长间隔，上限 5 分钟；成功一次就恢复。
//! - **状态比对只看翻转**：`SoldOut → InStock` 落 restock，`InStock → SoldOut` 落 soldout 并算「这次活了多久」。
//! - **Unknown 不算翻转**：抓取失败的 `Unknown` 不会把「有货」误记成「售罄」。
//! - **规则在翻转时评估**，不是每轮都评估，避免重复下单。

use crate::adapters::{build, http_client, Adapter};
use crate::models::*;
use anyhow::Result;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, error, info, warn};

/// 一次翻转。调度器发给「规则引擎」和「通知」的统一消息。
#[derive(Debug, Clone)]
pub struct Flip {
    pub event: Event,
    pub product: Product,
    pub merchant: Merchant,
}

/// 所有需要共享的状态。
pub struct Engine {
    pub db: SqlitePool,
    pub proxy: Option<String>,
    pub flips: mpsc::Sender<Flip>,
    /// 每家的连续失败次数，用于退避。
    pub failures: Arc<Mutex<HashMap<String, u32>>>,
}

impl Engine {
    pub fn new(db: SqlitePool, proxy: Option<String>) -> (Arc<Self>, mpsc::Receiver<Flip>) {
        let (tx, rx) = mpsc::channel(64);
        (
            Arc::new(Self { db, proxy, flips: tx, failures: Arc::new(Mutex::new(HashMap::new())) }),
            rx,
        )
    }

    /// 启动所有启用的商家循环。返回 JoinHandle 以便优雅关停。
    pub fn spawn_all(self: Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        let eng = self.clone();
        let supervisor = tokio::spawn(async move {
            // 启动时把所有商家拉一遍；之后每 30 秒重读一次，支持前端热改配置。
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            let mut running: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
            loop {
                let merchants = match sqlx::query_as::<_, Merchant>("SELECT * FROM merchants WHERE enabled = 1")
                    .fetch_all(&eng.db)
                    .await
                {
                    Ok(m) => m,
                    Err(e) => {
                        error!("读商家列表失败: {e:#}");
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        continue;
                    }
                };
                let now_ids: std::collections::HashSet<String> = merchants.iter().map(|m| m.id.clone()).collect();
                // 停掉被删/被禁的
                for id in running.keys().filter(|id| !now_ids.contains(*id)).cloned().collect::<Vec<_>>() {
                    if let Some(h) = running.remove(&id) {
                        h.abort();
                        info!("商家 {id} 已停用，停止抓取");
                    }
                }
                // 起新的
                for m in merchants {
                    if !running.contains_key(&m.id) {
                        let h = tokio::spawn(poll_loop(eng.clone(), m.clone()));
                        running.insert(m.id.clone(), h);
                        info!("商家 {} ({:?}) 开始抓取，间隔 {}s", m.id, m.adapter, m.poll_interval_s);
                    }
                }
                let _ = interval.tick().await;
            }
        });
        vec![supervisor]
    }
}

/// 只把抓取结果写进 products 表（upsert），不记事件、不发翻转。给 fetch-once 用。
pub async fn ingest_once(db: &sqlx::SqlitePool, m: &Merchant, o: &crate::adapters::FetchOutcome) -> anyhow::Result<()> {
    let now = crate::models::now_iso();
    for p in &o.products {
        let spec_json = serde_json::to_string(&p.spec)?;
        let price_json = serde_json::to_string(&p.price)?;
        let extra_json = serde_json::to_string(&p.extra)?;
        let stock_qty: Option<i64> = p.stock_qty;
        sqlx::query(r#"INSERT INTO products (merchant_id,key,name,line,status,stock_qty,spec_json,price_json,url,extra_json,first_seen_at,last_seen_in_stock_at,last_checked_at,in_stock_since)
            VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)
            ON CONFLICT(merchant_id,key) DO UPDATE SET name=excluded.name, line=excluded.line, status=excluded.status, stock_qty=excluded.stock_qty,
              spec_json=excluded.spec_json, price_json=excluded.price_json, url=excluded.url, extra_json=excluded.extra_json, last_checked_at=excluded.last_checked_at,
              last_seen_in_stock_at=CASE WHEN excluded.status='in_stock' THEN excluded.last_checked_at ELSE products.last_seen_in_stock_at END,
              in_stock_since=CASE WHEN excluded.status='in_stock' AND products.in_stock_since IS NULL THEN excluded.last_checked_at
                                  WHEN excluded.status='in_stock' THEN products.in_stock_since ELSE NULL END"#)
            .bind(&m.id).bind(&p.key).bind(&p.name).bind(&p.line).bind(p.status.as_str()).bind(stock_qty)
            .bind(spec_json).bind(price_json).bind(&p.url).bind(extra_json).bind(&now).bind(&now).bind(&now).bind(&now)
            .execute(db).await?;
    }
    Ok(())
}

/// 单个商家的抓取循环。
async fn poll_loop(eng: Arc<Engine>, merchant: Merchant) {
    // 错开启动，避免同时打 22 家
    let jitter = rand::random::<u64>() % 1500;
    tokio::time::sleep(Duration::from_millis(jitter)).await;

    let client = match http_client(eng.proxy.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            error!("商家 {} 造 HTTP 客户端失败: {e:#}", merchant.id);
            return;
        }
    };
    let adapter: Arc<dyn Adapter> = match build(&merchant) {
        Ok(a) => Arc::from(a),
        Err(e) => {
            error!("商家 {} 适配器配置无效: {e:#}", merchant.id);
            return;
        }
    };

    let base_interval = Duration::from_secs(merchant.poll_interval_s.max(1) as u64);
    loop {
        let started = std::time::Instant::now();
        let result = adapter.fetch(&client, &merchant).await;
        let latency_ms = started.elapsed().as_millis() as i64;

        match result {
            Ok(outcome) => {
                eng.failures.lock().await.insert(merchant.id.clone(), 0);
                let n = outcome.products.len();
                for w in &outcome.warnings {
                    warn!("商家 {} 抓取提示: {}", merchant.id, w);
                }
                if let Err(e) = ingest(&eng, &merchant, outcome.products).await {
                    error!("商家 {} 入库失败: {e:#}", merchant.id);
                }
                log_poll(&eng.db, &merchant.id, true, latency_ms, n as i64, None).await;
                debug!("商家 {} 抓到 {n} 个套餐，{latency_ms}ms", merchant.id);
                tokio::time::sleep(base_interval).await;
            }
            Err(e) => {
                let n = {
                    let mut f = eng.failures.lock().await;
                    let n = f.entry(merchant.id.clone()).or_insert(0);
                    *n = (*n).saturating_add(1);
                    *n
                };
                let backoff = backoff_for(n);
                warn!("商家 {} 抓取失败(第 {} 次): {e:#}，{}s 后重试", merchant.id, n, backoff.as_secs());
                log_poll(&eng.db, &merchant.id, false, latency_ms, 0, Some(&format!("{e:#}"))).await;
                tokio::time::sleep(backoff).await;
            }
        }
    }
}

/// 连续失败 n 次后的退避：n=1 → 10s, n=2 → 20s, n=3 → 40s ... 上限 300s
fn backoff_for(n: u32) -> Duration {
    let secs = (10u64).saturating_mul(1u64 << n.min(5)).min(300);
    Duration::from_secs(secs)
}

/// 把抓回来的套餐与库里的做比对，更新套餐表，落翻转事件，把翻转发给规则引擎。
async fn ingest(eng: &Arc<Engine>, merchant: &Merchant, products: Vec<ProductSnapshot>) -> Result<()> {
    let now = now_iso();
    let old_rows = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE merchant_id = ?")
        .bind(&merchant.id)
        .fetch_all(&eng.db)
        .await?;
    let old: HashMap<String, Product> = old_rows.into_iter().map(|p| (p.key.clone(), p)).collect();

    let mut tx = eng.db.begin().await?;
    let mut flips = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for p in &products {
        seen.insert(p.key.clone());
        let spec_json = serde_json::to_string(&p.spec)?;
        let price_json = serde_json::to_string(&p.price)?;
        let extra_json = serde_json::to_string(&p.extra)?;
        let status = p.status.as_str();
        let prev = old.get(&p.key);

        match prev {
            None => {
                // 第一次见到
                let in_stock_since = if p.status == StockStatus::InStock { Some(now.clone()) } else { None };
                let last_in_stock = if p.status == StockStatus::InStock { Some(now.clone()) } else { None };
                sqlx::query(
                    "INSERT INTO products (merchant_id, key, name, line, status, stock_qty, spec_json, price_json, url, extra_json, first_seen_at, last_seen_in_stock_at, last_checked_at, in_stock_since)
                     VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                )
                .bind(&merchant.id)
                .bind(&p.key)
                .bind(&p.name)
                .bind(&p.line)
                .bind(status)
                .bind(p.stock_qty)
                .bind(&spec_json)
                .bind(&price_json)
                .bind(&p.url)
                .bind(&extra_json)
                .bind(&now)
                .bind(last_in_stock)
                .bind(&now)
                .bind(in_stock_since)
                .execute(&mut *tx)
                .await?;
            }
            Some(o) => {
                let old_status = StockStatus::parse(&o.status);
                let (in_stock_since, last_in_stock) = match (old_status, p.status) {
                    (_, StockStatus::Unknown) => (o.in_stock_since.clone(), o.last_seen_in_stock_at.clone()),
                    (StockStatus::SoldOut | StockStatus::Unknown, StockStatus::InStock) => (Some(now.clone()), Some(now.clone())),
                    (StockStatus::InStock, StockStatus::InStock) => (o.in_stock_since.clone(), Some(now.clone())),
                    (_, StockStatus::SoldOut) => (None, o.last_seen_in_stock_at.clone()),
                };
                sqlx::query(
                    "UPDATE products SET name=?, line=?, status=?, stock_qty=?, spec_json=?, price_json=?, url=?, extra_json=?, last_seen_in_stock_at=?, last_checked_at=?, in_stock_since=? WHERE merchant_id=? AND key=?",
                )
                .bind(&p.name)
                .bind(&p.line)
                .bind(status)
                .bind(p.stock_qty)
                .bind(&spec_json)
                .bind(&price_json)
                .bind(&p.url)
                .bind(&extra_json)
                .bind(&last_in_stock)
                .bind(&now)
                .bind(&in_stock_since)
                .bind(&merchant.id)
                .bind(&p.key)
                .execute(&mut *tx)
                .await?;

                // 翻转判定
                if old_status != p.status && p.status != StockStatus::Unknown {
                    let (kind, lived) = match (old_status, p.status) {
                        (StockStatus::SoldOut, StockStatus::InStock) => ("restock", None),
                        (StockStatus::InStock, StockStatus::SoldOut) => {
                            let lived = o
                                .in_stock_since
                                .as_ref()
                                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                                .map(|t| (chrono::Local::now() - t.with_timezone(&chrono::Local)).num_seconds().max(0))
                                .unwrap_or(0);
                            ("soldout", Some(lived))
                        }
                        _ => continue,
                    };
                    let res = sqlx::query(
                        "INSERT INTO events (ts, kind, merchant_id, product_key, product_name, in_stock_seconds, detail) VALUES (?,?,?,?,?,?,?)",
                    )
                    .bind(&now)
                    .bind(kind)
                    .bind(&merchant.id)
                    .bind(&p.key)
                    .bind(&p.name)
                    .bind(lived)
                    .bind(p.stock_qty.map(|q| format!("stock_qty={q}")))
                    .execute(&mut *tx)
                    .await?;
                    let seq = res.last_insert_rowid();
                    let updated = Product {
                        merchant_id: merchant.id.clone(),
                        key: p.key.clone(),
                        name: p.name.clone(),
                        line: p.line.clone(),
                        status: status.to_string(),
                        stock_qty: p.stock_qty,
                        spec_json: spec_json.clone(),
                        price_json: price_json.clone(),
                        url: p.url.clone(),
                        extra_json: extra_json.clone(),
                        first_seen_at: o.first_seen_at.clone(),
                        last_seen_in_stock_at: last_in_stock,
                        last_checked_at: now.clone(),
                        in_stock_since,
                    };
                    flips.push(Flip {
                        event: Event {
                            seq,
                            ts: now.clone(),
                            kind: kind.to_string(),
                            merchant_id: merchant.id.clone(),
                            product_key: p.key.clone(),
                            product_name: p.name.clone(),
                            in_stock_seconds: lived,
                            detail: p.stock_qty.map(|q| format!("stock_qty={q}")),
                        },
                        product: updated,
                        merchant: merchant.clone(),
                    });
                }
            }
        }
    }
    tx.commit().await?;

    for f in flips {
        info!("[{}] {} {} {}", f.event.seq, f.event.kind, f.merchant.name, f.event.product_name);
        let _ = eng.flips.send(f).await;
    }
    Ok(())
}

async fn log_poll(db: &SqlitePool, merchant_id: &str, ok: bool, latency_ms: i64, products: i64, error: Option<&str>) {
    let _ = sqlx::query("INSERT INTO poll_log (ts, merchant_id, ok, latency_ms, products, error) VALUES (?,?,?,?,?,?)")
        .bind(now_iso())
        .bind(merchant_id)
        .bind(ok)
        .bind(latency_ms)
        .bind(products)
        .bind(error)
        .execute(db)
        .await;
}

/// 清理 7 天前的抓取日志，防止表无限长。
pub async fn cleanup(db: SqlitePool) {
    let cutoff = (chrono::Local::now() - chrono::Duration::days(7)).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let n = sqlx::query("DELETE FROM poll_log WHERE ts < ?").bind(cutoff).execute(&db).await.map(|r| r.rows_affected()).unwrap_or(0);
    if n > 0 {
        debug!("清理了 {n} 条旧抓取日志");
    }
}
