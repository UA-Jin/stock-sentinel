//! 数据模型：商家、套餐、目标、账号、规则、事件、订单。
//!
//! 设计原则：
//! - 套餐（Product）是「这家有什么」，由适配器抓回来，属于事实层，每次全量覆盖。
//! - 目标（Target）是「我要盯哪几个」，是用户意图，引用套餐，不复制套餐。
//! - 规则（Rule）是「满足什么条件就下单」，挂在目标上，一条目标可以没有规则（只盯不买）。
//! - 事件（Event）是「状态翻转了」，带单调递增 seq，是唯一的历史真相。
//! - 订单（Order）是「下到待付款了」，带幂等键，同一目标同一轮只允许一张。

use serde::{Deserialize, Serialize};
use sqlx::FromRow;

// ───────────────────────── 商家 ─────────────────────────

/// 商家适配器类型。每家页面结构不同，用 enum 分派到具体实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    /// RAKsmart：走 `rak-ec-service.raksmart.com` 的接口，需要浏览器登录态。
    Raksmart,
    /// BandwagonHost：抓 store 页面，`Out of Stock` 徽标判缺货。
    Bwh,
    /// 聚合源：`stockping.meowvps.com`，只取 `id`+`status`，url 一律不信。
    Stockping,
    /// 通用：用户给一个 JSON 接口 + JSONPath，取 `in_stock`/`stock_qty`。
    GenericJson,
    /// 通用：抓 HTML 页面，用正则判「缺货」或抓「N 可用」里的数字。
    GenericHtml,
    Ovh,
    Dartnode,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Merchant {
    pub id: String,
    pub name: String,
    pub adapter: AdapterKind,
    /// 适配器配置（JSON），不同 adapter 读不同字段。
    pub config: String,
    /// 轮询间隔（秒）。
    pub poll_interval_s: i64,
    pub enabled: bool,
    pub base_url: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

// ───────────────────────── 套餐 ─────────────────────────

/// 归一化后的套餐规格。所有适配器都必须填到这张表里，填不了的留 None。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub cpu: Option<i64>,
    pub ram_mb: Option<i64>,
    pub disk_gb: Option<i64>,
    pub disk_type: Option<String>,
    pub port_mbps: Option<i64>,
    pub traffic_gb: Option<i64>,
    pub traffic_unlimited: Option<bool>,
    pub ipv4: Option<i64>,
    pub location: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Price {
    /// 月付美元。不同商家币种不同，适配器负责换算成 USD。
    pub usd_monthly: Option<f64>,
    /// 原始价格文本，例如 `$49.99/年`、`¥35/月`。
    pub raw: Option<String>,
    /// 计费周期原文：monthly / quarterly / annually / biennially ...
    pub cycle: Option<String>,
}

/// 适配器抓回来的单个套餐。这是「这家现在有什么」的原子单位。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductSnapshot {
    /// 商家内唯一，例如 `1889:2c2g-cn2`。
    pub key: String,
    pub name: String,
    pub line: Option<String>,
    pub status: StockStatus,
    pub stock_qty: Option<i64>,
    pub spec: Spec,
    pub price: Price,
    /// 适配器给的下单地址。**只作参考，下单引擎不会用它拼付款页**。
    pub url: Option<String>,
    pub extra: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StockStatus {
    InStock,
    SoldOut,
    Unknown,
}

impl StockStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            StockStatus::InStock => "in_stock",
            StockStatus::SoldOut => "sold_out",
            StockStatus::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "in_stock" => StockStatus::InStock,
            "sold_out" => StockStatus::SoldOut,
            _ => StockStatus::Unknown,
        }
    }
}

/// 持久化后的套餐行。`last_seen_in_stock_at` 是「上一次有货是什么时候」，用于前端显示「×天前有货」。
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Product {
    pub merchant_id: String,
    pub key: String,
    pub name: String,
    pub line: Option<String>,
    pub status: String,
    pub stock_qty: Option<i64>,
    pub spec_json: String,
    pub price_json: String,
    pub url: Option<String>,
    pub extra_json: String,
    pub first_seen_at: String,
    pub last_seen_in_stock_at: Option<String>,
    pub last_checked_at: String,
    pub in_stock_since: Option<String>,
}

// ───────────────────────── 目标 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Target {
    pub id: String,
    pub merchant_id: String,
    pub product_key: String,
    /// 用户备注，例如「3.99 那个」。
    pub note: Option<String>,
    pub enabled: bool,
    pub created_at: String,
}

// ───────────────────────── 账号 ─────────────────────────

/// 账号凭据。明文不落库，只存加密后的 blob；密钥来自 `SENTINEL_KEY` 环境变量。
/// 对 RAKsmart 这类用 cookie 登录态的，存的是 cookie 串；对 BWH 这类用密码的，存密码。
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Account {
    pub id: String,
    pub merchant_id: String,
    pub label: String,
    /// 加密后的凭据 blob（base64）。
    pub secret_enc: String,
    pub username: Option<String>,
    /// 上次验证凭据有效的时间；为空表示从没验过。
    pub verified_at: Option<String>,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSecret {
    pub kind: SecretKind,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// `{"kind":"cookie","value":"…"}`。注意不能用新类型变体 `Cookie(String)`：
/// serde 的内部 tagged 表示不支持包字符串的 newtype variant（会在序列化时 panic/报错）。
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum SecretKind {
    /// 浏览器 cookie 串，直接塞进 `Cookie:` 头。
    Cookie(String),
    /// API token，塞进 `Authorization: Bearer`。
    Token(String),
}

// ───────────────────────── 规则 ─────────────────────────

/// 下单规则。条件之间是 AND。
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Rule {
    pub id: String,
    pub target_id: String,
    pub enabled: bool,
    /// 月付上限（USD），None 表示不限价。
    pub max_price_usd: Option<f64>,
    /// 库存数量达到多少才触发，默认 1。
    pub min_stock: i64,
    /// 下单后是否自动通知。
    pub notify: bool,
    /// 同一目标最多下几张待付款单（防重复）。
    pub max_orders: i64,
    /// 冷却：两次下单之间至少间隔多少秒。
    pub cooldown_s: i64,
    pub created_at: String,
    pub last_fired_at: Option<String>,
}

// ───────────────────────── 事件 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Event {
    pub seq: i64,
    pub ts: String,
    pub kind: String,
    pub merchant_id: String,
    pub product_key: String,
    pub product_name: String,
    /// 对 soldout 事件：这次有货持续了多少秒。
    pub in_stock_seconds: Option<i64>,
    pub detail: Option<String>,
}

// ───────────────────────── 订单 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Order {
    pub id: String,
    pub target_id: String,
    pub merchant_id: String,
    pub product_key: String,
    pub product_name: String,
    pub status: String,
    /// 商家返回的订单号。
    pub remote_order_id: Option<String>,
    /// 待付款页面地址。**只存商家域名白名单内的地址**。
    pub pay_url: Option<String>,
    pub price_text: Option<String>,
    /// 幂等键：`{target_id}:{触发事件 seq}`。同一键只允许一张单。
    pub idempotency_key: String,
    pub created_at: String,
    pub updated_at: String,
    pub error: Option<String>,
}

// ───────────────────────── 设置 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub listen: String,
    pub db_path: String,
    /// 飞书应用 id。
    pub feishu_app_id: Option<String>,
    pub feishu_app_secret: Option<String>,
    pub feishu_chat_id: Option<String>,
    /// 代理，例如 `http://127.0.0.1:7890`。抓取与通知都走它。
    pub proxy: Option<String>,
    pub log_level: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".into(),
            db_path: "./data/sentinel.db".into(),
            feishu_app_id: None,
            feishu_app_secret: None,
            feishu_chat_id: None,
            proxy: Some("http://127.0.0.1:7890".into()),
            log_level: "info".into(),
        }
    }
}

pub fn now_iso() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}
