//! HTTP API + SSE + 内嵌前端。
//!
//! 路由规划：
//! - `GET  /`                      前端单页（内嵌）
//! - `GET  /api/overview`          总览：商家健康、有货数、最近事件、待付款单
//! - `GET  /api/merchants`         商家列表（含每家抓取状态）
//! - `GET  /api/merchants/:id/products` 某家全部套餐
//! - `GET  /api/products?in_stock=1`     全部有货
//! - `GET  /api/targets` / `POST /api/targets` / `DELETE /api/targets/:id`
//! - `GET  /api/rules`  / `POST /api/rules`  / `PATCH /api/rules/:id`
//! - `GET  /api/accounts` / `POST /api/accounts` / `POST /api/accounts/:id/verify`
//! - `GET  /api/events?since=N`    事件流（长轮询）
//! - `GET  /api/orders` / `POST /api/orders/:id/dismiss`
//! - `POST /api/merchants/:id/fetch` 手动触发抓取
//! - `GET  /api/stream`            SSE 实时推送
//! - `POST /api/settings/notify/test`
//!
//! 所有写接口只接受 `127.0.0.1` 来源（绑在本地），没有鉴权——这是本机工具，不对外。

use crate::models::*;
use crate::notify::Notifier;
use crate::rules;
use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response, Sse},
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{collections::HashMap, convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{broadcast, Mutex};
use tower_http::cors::CorsLayer;

#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    pub notify: Notifier,
    pub proxy: Option<String>,
    pub tx: broadcast::Sender<SseEvent>,
    /// 手动触发抓取的信令：merchant_id → 触发时间
    pub kick: Arc<Mutex<HashMap<String, std::time::Instant>>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum SseEvent {
    Flip { seq: i64, kind: String, merchant: String, product: String, ts: String },
    Order { id: String, status: String },
    Ping,
}

pub async fn broadcast(ev: SseEvent) -> usize {
    TX.get().map(|t| t.send(ev).unwrap_or(0)).unwrap_or(0)
}

static TX: std::sync::OnceLock<broadcast::Sender<SseEvent>> = std::sync::OnceLock::new();

pub fn router(db: SqlitePool, notify: Notifier, proxy: Option<String>) -> anyhow::Result<Router> {
    let (tx, _) = broadcast::channel(256);
    let _ = TX.set(tx.clone());
    let kick = Arc::new(Mutex::new(HashMap::new()));
    let state = AppState { db, notify, proxy, tx, kick };

    let api = Router::new()
        .route("/overview", get(overview))
        .route("/merchants", get(merchants_list).post(merchants_upsert))
        .route("/merchants/{id}", axum::routing::delete(merchants_delete).patch(merchants_patch))
        .route("/merchants/{id}/products", get(merchant_products))
        .route("/merchants/{id}/fetch", post(merchant_fetch_now))
        .route("/products", get(products_all))
        .route("/targets", get(targets_list).post(targets_upsert))
        .route("/targets/{id}", axum::routing::delete(targets_delete))
        .route("/rules", get(rules_list).post(rules_upsert))
        .route("/rules/{id}", axum::routing::delete(rules_delete).patch(rules_patch))
        .route("/accounts", get(accounts_list).post(accounts_upsert))
        .route("/accounts/{id}", axum::routing::delete(accounts_delete))
        .route("/accounts/{id}/verify", post(accounts_verify))
        .route("/browser/cookies", get(browser_cookies))
        .route("/events", get(events_since))
        .route("/orders", get(orders_list))
        .route("/orders/{id}/dismiss", post(orders_dismiss))
        .route("/settings", get(settings_get).post(settings_put))
        .route("/settings/notify/test", post(notify_test))
        .route("/stream", get(sse_stream))
        .with_state(state.clone());

    Ok(Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/app.css", get(app_css))
        .nest("/api", api)
        .layer(CorsLayer::permissive())
        .with_state(state))
}

// ───────────────────────── 首页 ─────────────────────────

async fn index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("../ui/index.html"),
    )
}

async fn app_js() -> impl IntoResponse {
    // 开发期改完立刻生效：不让浏览器缓存
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store, must-revalidate"),
        ],
        include_str!("../ui/app.js"),
    )
}

async fn app_css() -> impl IntoResponse {
    // 开发期改完立刻生效：不让浏览器缓存
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store, must-revalidate"),
        ],
        include_str!("../ui/app.css"),
    )
}

// ───────────────────────── 查询接口 ─────────────────────────

#[derive(Serialize)]
struct MerchantView {
    #[serde(flatten)]
    m: Merchant,
    total: i64,
    in_stock: i64,
    last_ok: Option<String>,
    last_err: Option<String>,
    last_latency_ms: Option<i64>,
    consecutive_failures: i64,
}

async fn overview(State(s): State<AppState>) -> Response {
    let merchants: Vec<Merchant> = sqlx::query_as("SELECT * FROM merchants ORDER BY name").fetch_all(&s.db).await.unwrap_or_default();
    let mut mv = Vec::new();
    let mut total_products = 0i64;
    let mut total_in_stock = 0i64;
    for m in merchants {
        let (total, in_stock): (i64, Option<i64>) = sqlx::query_as("SELECT COUNT(*), SUM(CASE WHEN status='in_stock' THEN 1 ELSE 0 END) FROM products WHERE merchant_id=?")
            .bind(&m.id).fetch_one(&s.db).await.unwrap_or((0, Some(0)));
        let last: Option<(String, i64, Option<i64>, Option<String>)> = sqlx::query_as("SELECT ts, ok, latency_ms, error FROM poll_log WHERE merchant_id=? ORDER BY id DESC LIMIT 1")
            .bind(&m.id).fetch_optional(&s.db).await.ok().flatten();
        // 连续失败数：从最近一条往回数 ok=0
        let fails: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM poll_log WHERE merchant_id=? AND id > COALESCE((SELECT MAX(id) FROM poll_log WHERE merchant_id=? AND ok=1), 0)")
            .bind(&m.id).bind(&m.id).fetch_one(&s.db).await.unwrap_or(0);
        total_products += total;
        total_in_stock += in_stock.unwrap_or(0);
        mv.push(MerchantView {
            m,
            total,
            in_stock: in_stock.unwrap_or(0),
            last_ok: last.as_ref().filter(|l| l.1 == 1).map(|l| l.0.clone()),
            last_err: last.as_ref().filter(|l| l.1 == 0).and_then(|l| l.3.clone()),
            last_latency_ms: last.as_ref().and_then(|l| l.2),
            consecutive_failures: fails,
        });
    }
    let events: Vec<Event> = sqlx::query_as("SELECT * FROM events ORDER BY seq DESC LIMIT 30").fetch_all(&s.db).await.unwrap_or_default();
    let orders: Vec<Order> = sqlx::query_as("SELECT * FROM orders WHERE status IN ('pending_payment','needs_check','auth_failed') ORDER BY created_at DESC").fetch_all(&s.db).await.unwrap_or_default();
    let targets: Vec<Target> = sqlx::query_as("SELECT * FROM targets WHERE enabled=1").fetch_all(&s.db).await.unwrap_or_default();
    Json(json!({
        "merchants": mv,
        "totals": { "products": total_products, "in_stock": total_in_stock, "targets": targets.len() },
        "events": events,
        "orders": orders,
        "notify_configured": s.notify.configured(),
    }))
    .into_response()
}

async fn merchants_list(State(s): State<AppState>) -> Response {
    let rows: Vec<Merchant> = sqlx::query_as("SELECT * FROM merchants ORDER BY name").fetch_all(&s.db).await.unwrap_or_default();
    Json(rows).into_response()
}

#[derive(serde::Deserialize)]
struct MerchantIn {
    id: Option<String>,
    name: String,
    adapter: String,
    config: Value,
    poll_interval_s: Option<i64>,
    enabled: Option<bool>,
    base_url: Option<String>,
}

async fn merchants_upsert(State(s): State<AppState>, Json(b): Json<MerchantIn>) -> Response {
    let id = b.id.clone().unwrap_or_else(|| slug_id(&b.name));
    let adapter = match b.adapter.as_str() {
        "raksmart" => AdapterKind::Raksmart,
        "stockping" => AdapterKind::Stockping,
        "bwh" => AdapterKind::Bwh,
        "generic_json" => AdapterKind::GenericJson,
        "generic_html" => AdapterKind::GenericHtml,
        _ => return err_json(400, &format!("不认识的 adapter: {}", b.adapter)),
    };
    let adapter_s = adapter;
    let now = now_iso();
    let r = sqlx::query("INSERT INTO merchants (id,name,adapter,config,poll_interval_s,enabled,base_url,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name, adapter=excluded.adapter, config=excluded.config, poll_interval_s=excluded.poll_interval_s, enabled=excluded.enabled, base_url=excluded.base_url, updated_at=excluded.updated_at")
        .bind(&id).bind(&b.name).bind(adapter_s).bind(b.config.to_string()).bind(b.poll_interval_s.unwrap_or(15)).bind(b.enabled.unwrap_or(true) as i64).bind(&b.base_url).bind(&now).bind(&now)
        .execute(&s.db).await;
    match r {
        Ok(_) => Json(json!({"ok": true, "id": id})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn merchants_delete(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match sqlx::query("DELETE FROM merchants WHERE id=?").bind(&id).execute(&s.db).await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn merchants_patch(State(s): State<AppState>, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    let enabled = b.get("enabled").and_then(Value::as_bool);
    let iv = b.get("poll_interval_s").and_then(Value::as_i64);
    let r = sqlx::query("UPDATE merchants SET enabled=COALESCE(?,enabled), poll_interval_s=COALESCE(?,poll_interval_s), updated_at=? WHERE id=?")
        .bind(enabled.map(|e| e as i64)).bind(iv).bind(now_iso()).bind(&id).execute(&s.db).await;
    match r {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn merchant_products(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    let rows: Vec<Product> = sqlx::query_as("SELECT * FROM products WHERE merchant_id=? ORDER BY status='in_stock' DESC, price_json").bind(&id).fetch_all(&s.db).await.unwrap_or_default();
    Json(product_views(rows)).into_response()
}

#[derive(serde::Deserialize)]
struct ProductsQ { in_stock: Option<i64>, max_price: Option<f64>, q: Option<String> }
async fn products_all(State(s): State<AppState>, Query(q): Query<ProductsQ>) -> Response {
    let mut rows: Vec<Product> = if q.in_stock == Some(1) {
        sqlx::query_as("SELECT * FROM products WHERE status='in_stock' ORDER BY last_seen_in_stock_at DESC").fetch_all(&s.db).await.unwrap_or_default()
    } else {
        sqlx::query_as("SELECT * FROM products ORDER BY merchant_id, name").fetch_all(&s.db).await.unwrap_or_default()
    };
    if let Some(cap) = q.max_price {
        rows.retain(|p| { let pr: Price = serde_json::from_str(&p.price_json).unwrap_or_default(); pr.usd_monthly.map(|u| u <= cap).unwrap_or(false) });
    }
    if let Some(kw) = q.q.as_ref().filter(|k| !k.is_empty()) {
        let kw = kw.to_lowercase();
        rows.retain(|p| p.name.to_lowercase().contains(&kw) || p.key.to_lowercase().contains(&kw) || p.line.as_ref().map(|l| l.to_lowercase().contains(&kw)).unwrap_or(false));
    }
    Json(product_views(rows)).into_response()
}

/// 给前端的套餐视图：把 `*_json` 原串展开成对象，避免前端二次解析。
#[derive(Serialize)]
struct ProductView {
    #[serde(flatten)]
    p: Product,
    spec: Value,
    price: Value,
    extra: Value,
}
fn product_views(rows: Vec<Product>) -> Vec<ProductView> {
    rows.into_iter().map(|p| {
        // 先把三段原串解析成值，再把行本身挪进视图——顺序反了就是 borrow-after-move。
        let parse = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
        let spec = parse(&p.spec_json);
        let price = parse(&p.price_json);
        let extra = parse(&p.extra_json);
        ProductView { p, spec, price, extra }
    }).collect()
}

async fn merchant_fetch_now(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    s.kick.lock().await.insert(id.clone(), std::time::Instant::now());
    Json(json!({"ok": true, "msg": "已触发，下一次轮询会立刻执行"})).into_response()
}

async fn targets_list(State(s): State<AppState>) -> Response {
    let rows: Vec<Target> = sqlx::query_as("SELECT * FROM targets ORDER BY created_at DESC").fetch_all(&s.db).await.unwrap_or_default();
    Json(rows).into_response()
}

#[derive(serde::Deserialize)]
struct TargetIn { merchant_id: String, product_key: String, note: Option<String> }
async fn targets_upsert(State(s): State<AppState>, Json(b): Json<TargetIn>) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let r = sqlx::query("INSERT INTO targets (id,merchant_id,product_key,note,enabled,created_at) VALUES (?,?,?,?,1,?) ON CONFLICT(merchant_id,product_key) DO UPDATE SET note=excluded.note, enabled=1")
        .bind(&id).bind(&b.merchant_id).bind(&b.product_key).bind(&b.note).bind(now_iso())
        .execute(&s.db).await;
    match r {
        Ok(_) => {
            let t: Target = sqlx::query_as("SELECT * FROM targets WHERE merchant_id=? AND product_key=?").bind(&b.merchant_id).bind(&b.product_key).fetch_one(&s.db).await.unwrap();
            Json(t).into_response()
        }
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn targets_delete(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match sqlx::query("DELETE FROM targets WHERE id=?").bind(&id).execute(&s.db).await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn rules_list(State(s): State<AppState>) -> Response {
    let rows: Vec<Rule> = sqlx::query_as("SELECT * FROM rules ORDER BY created_at DESC").fetch_all(&s.db).await.unwrap_or_default();
    Json(rows).into_response()
}

#[derive(serde::Deserialize)]
struct RuleIn { target_id: String, max_price_usd: Option<f64>, min_stock: Option<i64>, notify: Option<bool>, max_orders: Option<i64>, cooldown_s: Option<i64>, enabled: Option<bool> }
async fn rules_upsert(State(s): State<AppState>, Json(b): Json<RuleIn>) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let r = sqlx::query("INSERT INTO rules (id,target_id,enabled,max_price_usd,min_stock,notify,max_orders,cooldown_s,created_at) VALUES (?,?,?,?,?,?,?,?,?)")
        .bind(&id).bind(&b.target_id).bind(b.enabled.unwrap_or(true) as i64).bind(b.max_price_usd).bind(b.min_stock.unwrap_or(1)).bind(b.notify.unwrap_or(true) as i64).bind(b.max_orders.unwrap_or(1)).bind(b.cooldown_s.unwrap_or(300)).bind(now_iso())
        .execute(&s.db).await;
    match r {
        Ok(_) => Json(json!({"ok": true, "id": id})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}
async fn rules_patch(State(s): State<AppState>, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    let r = sqlx::query("UPDATE rules SET enabled=COALESCE(?,enabled), max_price_usd=COALESCE(?,max_price_usd), min_stock=COALESCE(?,min_stock), notify=COALESCE(?,notify), max_orders=COALESCE(?,max_orders), cooldown_s=COALESCE(?,cooldown_s) WHERE id=?")
        .bind(b.get("enabled").and_then(Value::as_bool).map(|e| e as i64))
        .bind(b.get("max_price_usd").and_then(Value::as_f64))
        .bind(b.get("min_stock").and_then(Value::as_i64))
        .bind(b.get("notify").and_then(Value::as_bool).map(|e| e as i64))
        .bind(b.get("max_orders").and_then(Value::as_i64))
        .bind(b.get("cooldown_s").and_then(Value::as_i64))
        .bind(&id).execute(&s.db).await;
    match r { Ok(_) => Json(json!({"ok": true})).into_response(), Err(e) => err_json(500, &format!("{e:#}")) }
}
async fn rules_delete(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match sqlx::query("DELETE FROM rules WHERE id=?").bind(&id).execute(&s.db).await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

// ───────────────────────── 账号 ─────────────────────────

#[derive(Serialize)]
struct AccountView {
    id: String,
    merchant_id: String,
    label: String,
    username: Option<String>,
    verified_at: Option<String>,
    status: String,
    has_secret: bool,
}

async fn accounts_list(State(s): State<AppState>) -> Response {
    let rows: Vec<Account> = sqlx::query_as("SELECT * FROM accounts ORDER BY created_at DESC").fetch_all(&s.db).await.unwrap_or_default();
    let v: Vec<AccountView> = rows.into_iter().map(|a| AccountView { id: a.id, merchant_id: a.merchant_id, label: a.label, username: a.username.clone(), verified_at: a.verified_at, status: a.status, has_secret: true }).collect();
    Json(v).into_response()
}

#[derive(serde::Deserialize)]
struct AccountIn { merchant_id: String, #[serde(default)] label: Option<String>, #[serde(default)] kind: Option<String>, value: String, #[serde(default)] username: Option<String> }
async fn accounts_upsert(State(s): State<AppState>, Json(b): Json<AccountIn>) -> Response {
    // kind 不传就按内容判：带「名=值;」形状的是 Cookie，其余当 Token
    let kind = match b.kind.as_deref() {
        Some("cookie") => SecretKind::Cookie(b.value.clone()),
        Some("token") => SecretKind::Token(b.value.clone()),
        Some(_) => return err_json(400, "kind 必须是 cookie/token"),
        None => if b.value.contains('=') && (b.value.contains("; ") || b.value.trim_end().ends_with(';') || b.value.split(';').count() > 1) { SecretKind::Cookie(b.value.clone()) } else { SecretKind::Token(b.value.clone()) },
    };
    let label = b.label.clone().unwrap_or_else(|| "账号".to_string());
    if b.value.trim().is_empty() { return err_json(400, "凭据是空的"); }
    let enc = match rules::encrypt_secret(&rules::AccountSecret { kind, value: b.value.clone(), customer_id: None }) {
        Ok(e) => e,
        Err(e) => return err_json(500, &format!("{e:#}")),
    };
    let id = uuid::Uuid::new_v4().to_string();
    let now = now_iso();
    let r = sqlx::query("INSERT INTO accounts (id,merchant_id,label,secret_enc,username,status,created_at,updated_at) VALUES (?,?,?,?,?,'unverified',?,?) ON CONFLICT(merchant_id) DO UPDATE SET label=excluded.label, secret_enc=excluded.secret_enc, username=excluded.username, status='unverified', updated_at=excluded.updated_at")
        .bind(&id).bind(&b.merchant_id).bind(&label).bind(&enc).bind(&b.username).bind(&now).bind(&now)
        .execute(&s.db).await;
    match r {
        Ok(_) => {
            // ON CONFLICT 时新 id 并不是行里的 id → 回查真实 id
            let real: Option<(String,)> = sqlx::query_as("SELECT id FROM accounts WHERE merchant_id=?").bind(&b.merchant_id).fetch_optional(&s.db).await.ok().flatten();
            Json(json!({"ok": true, "id": real.map(|x| x.0).unwrap_or(id)})).into_response()
        }
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn accounts_delete(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match sqlx::query("DELETE FROM accounts WHERE id=?").bind(&id).execute(&s.db).await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

/// 验证凭据：对 RAKsmart 用 cookie 调一次「我的订单」或「购物车」接口，看回不回 200。
async fn accounts_verify(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    let a: Account = match sqlx::query_as("SELECT * FROM accounts WHERE id=?").bind(&id).fetch_optional(&s.db).await {
        Ok(Some(a)) => a, Ok(None) => return err_json(404, "账号不存在"), Err(e) => return err_json(500, &format!("{e:#}")),
    };
    let m: Merchant = match sqlx::query_as("SELECT * FROM merchants WHERE id=?").bind(&a.merchant_id).fetch_optional(&s.db).await {
        Ok(Some(m)) => m, Ok(None) => return err_json(404, "商家不存在"), Err(e) => return err_json(500, &format!("{e:#}")),
    };
    let secret = match rules::decrypt_secret(&a.secret_enc) { Ok(s) => s, Err(e) => return err_json(500, &format!("解密失败：{e:#}")) };
    // 验证结果带上服务端认出来的身份（customer_id），下单时以它为准。
    let (ok, who, why): (bool, Option<String>, String) = match m.adapter {
        AdapterKind::Raksmart => verify_raksmart(&s, &secret).await,
        AdapterKind::Stockping => (false, None, "这家走的是聚合源，不需要登录；要自动下单得接它自家的下单接口（暂不支持）".into()),
        _ => (false, None, "这家暂不支持验证登录态".into()),
    };
    let status = if ok { "verified" } else { "auth_failed" };
    let _ = sqlx::query("UPDATE accounts SET status=?, verified_at=?, updated_at=?, username=COALESCE(?, username) WHERE id=?")
        .bind(status).bind(now_iso()).bind(now_iso()).bind(&who).bind(&id).execute(&s.db).await;
    Json(json!({"ok": ok, "status": status, "customer_id": who, "why": why})).into_response()
}

/// 回 (是否登录态有效, 服务端认出的 customer_id)。判定必须是「不是游客」且带数字/非 guest 的 customer_id。
async fn verify_raksmart(s: &AppState, secret: &rules::AccountSecret) -> (bool, Option<String>, String) {
    let cookie = match &secret.kind { SecretKind::Cookie(c) => c, _ => return (false, None, "RAKsmart 要的是 Cookie，不是 Token".into()) };
    if !cookie.contains('=') { return (false, None, "这不像一串 Cookie（应有「名=值; 名=值」的形状）".into()); }
    let client = match crate::adapters::http_client(s.proxy.as_deref()) { Ok(c) => c, Err(e) => return (false, None, format!("建不出 HTTP 客户端：{e}")) };
    // 判定依据必须是「不是游客」，不能是 HTTP 200：/store/custom/price 对游客也回 200，
    // /store/custom/price 本身只回 null。只有 get-product-price 会明说 is_guest。
    // （11-29 01:08 实测：假 cookie 曾被标成 verified，就是这个洞。）
    let url = "https://rak-ec-service.raksmart.com/store/custom/price/get-product-price";
    // configoptions 必须是对象，不能把 JSON 原串塞进去（接口会 400）
    let cfg: Value = serde_json::from_str(crate::adapters::RAKSMART_PROBE_CONFIG).unwrap_or_else(|_| json!({}));
    let body = json!({
        "product_id": crate::adapters::RAKSMART_DEFAULT_PRODUCT_ID,
        "billingcycle": "monthly", "price_list_id": "", "quantity": 1, "language": "chinese-cn",
        "configoptions": cfg, "sample_id": ""
    });
    let sent = client.post(url).header("Cookie", cookie).header("Origin", "https://billing.raksmart.com").header("Referer", "https://billing.raksmart.com/").json(&body).send().await;
    match sent {
        Err(e) => (false, None, format!("连不上 RAKsmart（{}）——检查代理 {}，或稍后再试", e.status().map(|s| s.to_string()).unwrap_or_else(|| "网络错误".into()), s.proxy.as_deref().unwrap_or("（未设）"))),
        Ok(r) => {
            if r.status() == reqwest::StatusCode::FORBIDDEN || r.status() == reqwest::StatusCode::UNAUTHORIZED {
                return (false, None, "RAKsmart 拒绝了这串 Cookie（401/403）：已过期或被风控，重新登录后再复制".into());
            }
            if !r.status().is_success() { return (false, None, format!("RAKsmart 回了 HTTP {}，不是登录态问题，稍后再试", r.status())); }
            let v: Value = match r.json().await { Ok(v) => v, Err(_) => return (false, None, "RAKsmart 回的不是 JSON：可能被风控页拦了".into()) };
            if v.get("result").and_then(Value::as_str) != Some("success") {
                let msg = v.get("msg").or_else(|| v.get("message")).and_then(Value::as_str).unwrap_or("（没给原因）");
                return (false, None, format!("RAKsmart 说没成功：{msg}"));
            }
            // 三道都要满足：业务成功、不是游客、有数字或非 guest 的 customer_id
            let not_guest = v.get("is_guest").and_then(Value::as_bool) == Some(false);
            let who = v.get("customer_id").and_then(|c| {
                if c.is_number() { c.as_i64().map(|n| n.to_string()) }
                else { c.as_str().filter(|s| !s.is_empty() && *s != "guest").map(String::from) }
            });
            if !not_guest { return (false, None, "这串 Cookie 是游客态（is_guest=true）：登录没成功，或登录页和 billing.raksmart.com 不是同一个会话".into()); }
            let who = match who { Some(w) => w, None => return (false, None, "登录态有效，但没拿到 customer_id：换一个请求再复制一次 Cookie".into()) };
            (true, Some(who.clone()), format!("登录态有效，账号 {who}"))
        }
    }
}

// ───────────────────────── 事件 / 订单 / 设置 ─────────────────────────

#[derive(serde::Deserialize)]
struct EventsQ { since: Option<i64>, wait: Option<u64>, limit: Option<i64> }
async fn events_since(State(s): State<AppState>, Query(q): Query<EventsQ>) -> Response {
    let since = q.since.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let deadline = std::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(30));
    loop {
        let rows: Vec<Event> = sqlx::query_as("SELECT * FROM events WHERE seq > ? ORDER BY seq LIMIT ?").bind(since).bind(limit).fetch_all(&s.db).await.unwrap_or_default();
        let next = if let Some(r) = rows.last() { r.seq } else {
            // 没有新事件也把游标推到当前最大，防止客户端卡死（学 StockPing 的设计）
            let mx: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq),0) FROM events").fetch_one(&s.db).await.unwrap_or(since);
            mx.max(since)
        };
        if !rows.is_empty() || std::time::Instant::now() >= deadline {
            return Json(json!({"events": rows, "next": next, "count": rows.len()})).into_response();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn orders_list(State(s): State<AppState>) -> Response {
    let rows: Vec<Order> = sqlx::query_as("SELECT * FROM orders ORDER BY created_at DESC LIMIT 200").fetch_all(&s.db).await.unwrap_or_default();
    Json(rows).into_response()
}

async fn orders_dismiss(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match sqlx::query("UPDATE orders SET status='dismissed', updated_at=? WHERE id=?").bind(now_iso()).bind(&id).execute(&s.db).await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

/// 通知设置的展示：密钥只说有没有，不回显。
#[derive(serde::Serialize)]
struct SettingsView {
    feishu_app_id: String,
    feishu_chat_id: String,
    feishu_has_secret: bool,
    notify_configured: bool,
    /// 这些值是从哪来的：`db` = 页面改过，`env` = 环境变量
    source_app_id: String,
    source_chat_id: String,
    source_secret: String,
}

/// 从本机已经登录的 Chrome 里把 Cookie 捞出来（Cloudflare 站只能用这个办法）。
/// 用法：GET /api/browser/cookies?merchant=raksmart
async fn browser_cookies(State(s): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mid = match q.get("merchant") {
        Some(v) => v.clone(),
        None => return err_json(400, "缺少 merchant 参数"),
    };
    // 域名优先取商家 config 里的 login_domain，没有就按 id 猜
    let cfg: Option<(String,)> = sqlx::query_as("SELECT config FROM merchants WHERE id=?")
        .bind(&mid)
        .fetch_optional(&s.db)
        .await
        .ok()
        .flatten();
    let domain = cfg
        .and_then(|(c,)| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v.get("login_domain").and_then(|x| x.as_str().map(|x| x.to_string())))
        .unwrap_or_else(|| match mid.as_str() {
            "raksmart" => "raksmart.com".into(),
            "bwh" => "bwh81.net".into(),
            "dmit" => "dmit.io".into(),
            "vps" => "vps.hosting".into(),
            "ovh" => "ovh.com".into(),
            "dartnode" => "dartnode.com".into(),
            other => other.to_string(),
        });
    let script = crate::adapters::cdp_script();
    let out = tokio::task::spawn_blocking({
        let d = domain.clone();
        move || std::process::Command::new("python3").arg(&script).arg("cookies").arg(&d).output()
    })
    .await;
    let val = match out {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(Ok(o)) => return err_json(502, &format!("取 Cookie 失败：{}", String::from_utf8_lossy(&o.stderr).chars().take(200).collect::<String>())),
        _ => return err_json(500, "跑取 Cookie 的脚本失败"),
    };
    let map: serde_json::Value = serde_json::from_str(&val).unwrap_or(serde_json::json!({}));
    let n = map.as_object().map(|o| o.len()).unwrap_or(0);
    if n == 0 {
        return err_json(
            404,
            &format!("浏览器里没有 {domain} 的 Cookie。先用「打开官方登录页」登录一次再回来取。"),
        );
    }
    let cookie = map
        .as_object()
        .map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|v| format!("{k}={v}"))).collect::<Vec<_>>().join("; "))
        .unwrap_or_default();
    Json(serde_json::json!({ "merchant": mid, "domain": domain, "count": n, "cookie": cookie })).into_response()
}

#[derive(serde::Deserialize)]
struct SettingsIn {
    feishu_app_id: Option<String>,
    feishu_chat_id: Option<String>,
    feishu_app_secret: Option<String>,
}

async fn read_setting(db: &sqlx::SqlitePool, k: &str) -> Option<String> {
    sqlx::query_scalar::<_, String>("SELECT v FROM settings WHERE k=?")
        .bind(k)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .filter(|v| !v.is_empty())
}

async fn settings_get(State(s): State<AppState>) -> Response {
    let (a, c, sec) = (
        read_setting(&s.db, "feishu_app_id").await,
        read_setting(&s.db, "feishu_chat_id").await,
        read_setting(&s.db, "feishu_app_secret").await,
    );
    let view = SettingsView {
        feishu_app_id: a.clone().or_else(|| std::env::var("SENTINEL_FEISHU_APP_ID").ok()).unwrap_or_default(),
        feishu_chat_id: c.clone().or_else(|| std::env::var("SENTINEL_FEISHU_CHAT").ok()).unwrap_or_default(),
        feishu_has_secret: sec.is_some() || std::env::var("SENTINEL_FEISHU_APP_SECRET").is_ok(),
        notify_configured: s.notify.configured(),
        source_app_id: if a.is_some() { "db" } else { "env" }.into(),
        source_chat_id: if c.is_some() { "db" } else { "env" }.into(),
        source_secret: if sec.is_some() { "db" } else { "env" }.into(),
    };
    Json(view).into_response()
}

async fn settings_put(State(s): State<AppState>, Json(inp): Json<SettingsIn>) -> Response {
    let now = now_iso();
    let mut pairs: Vec<(&str, Option<String>)> = vec![
        ("feishu_app_id", inp.feishu_app_id),
        ("feishu_chat_id", inp.feishu_chat_id),
        ("feishu_app_secret", inp.feishu_app_secret),
    ];
    for (k, v) in pairs.drain(..) {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            let _ = sqlx::query("INSERT INTO settings (k, v, updated_at) VALUES (?,?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v, updated_at=excluded.updated_at")
                .bind(k).bind(v).bind(&now).execute(&s.db).await;
        }
    }
    let cfg = crate::notify::NotifyCfg {
        app_id: read_setting(&s.db, "feishu_app_id").await,
        chat_id: read_setting(&s.db, "feishu_chat_id").await,
        app_secret: read_setting(&s.db, "feishu_app_secret").await,
    };
    s.notify.apply(&cfg).await;
    settings_get(State(s)).await
}

async fn notify_test(State(s): State<AppState>) -> Response {
    match s.notify.ping().await {
        Ok(m) => Json(json!({"ok": true, "msg": m})).into_response(),
        Err(e) => err_json(500, &format!("{e:#}")),
    }
}

async fn sse_stream(State(s): State<AppState>) -> Response {
    let rx = s.tx.subscribe();
    let stream = futures_util::StreamExt::map(tokio_stream::wrappers::BroadcastStream::new(rx), |r| {
        let ev = r.unwrap_or(SseEvent::Ping);
        let data = serde_json::to_string(&ev).unwrap_or_default();
        Ok::<_, Infallible>(axum::response::sse::Event::default().event("msg").data(data))
    });
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))).into_response()
}

fn err_json(code: u16, msg: &str) -> Response {
    (StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(json!({"error": msg, "status": code}))).into_response()
}

fn slug_id(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() { out.push(ch.to_ascii_lowercase()); } else if ch == ' ' && !out.ends_with('-') && !out.is_empty() { out.push('-'); }
    }
    if out.is_empty() { uuid::Uuid::new_v4().simple().to_string() } else { out }
}
