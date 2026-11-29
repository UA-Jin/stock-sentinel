//! 适配器：把各家五花八门的页面/接口，归一化成同一个 `ProductSnapshot`。
//!
//! 每家一个 struct，实现 `Adapter` trait。新加一家只需要：
//! 1. 在 `AdapterKind` 里加一个变体
//! 2. 写一个 struct 实现 `fetch`
//! 3. 在 `build()` 里 match 一行

use crate::models::{Merchant, Price, ProductSnapshot, Spec, StockStatus};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;

/// 一次抓取的结果。
#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub products: Vec<ProductSnapshot>,
    /// 抓取过程中的非致命提示，例如「跳过了 2 个解析失败的套餐」。
    pub warnings: Vec<String>,
}

#[async_trait]
pub trait Adapter: Send + Sync {
    async fn fetch(&self, client: &reqwest::Client, merchant: &Merchant) -> Result<FetchOutcome>;
}

/// 根据商家配置造出对应适配器。
pub fn build(m: &Merchant) -> Result<Box<dyn Adapter>> {
    let cfg: Value = serde_json::from_str(&m.config).context("商家 config 不是合法 JSON")?;
    Ok(match m.adapter {
        AdapterKind::Raksmart => Box::new(RaksmartAdapter::from_cfg(&cfg)?),
        AdapterKind::Bwh => Box::new(BwhAdapter::from_cfg(&cfg)?),
        AdapterKind::Stockping => Box::new(StockpingAdapter::from_cfg(&cfg)?),
        AdapterKind::GenericJson => Box::new(GenericJsonAdapter::from_cfg(&cfg)?),
        AdapterKind::GenericHtml => Box::new(GenericHtmlAdapter::from_cfg(&cfg)?),
        AdapterKind::Ovh => Box::new(OvhAdapter::from_cfg(&m.id, &cfg)),
        AdapterKind::Dartnode => Box::new(DartnodeAdapter::from_cfg(&cfg)),
    })
}

use crate::models::AdapterKind;

/// 构造带代理与超时的 HTTP 客户端。所有适配器共用，方便统一走代理。
/// 验证登录态用的最小配置：29330 Plan=322485（2C2G）。只借它打一次测价，看 is_guest。
pub const RAKSMART_PROBE_CONFIG: &str = r#"{"29329":"322219","29330":"322485","29331":"363316","29332":"322225","29333":"346588","29334":"322229","29343":"322246","31352":"346151","31354":"0","31356":"1","31358":"346158","31383":"346207","31384":"346220","31385":"346235","31386":"346244","31387":"346257","31450":"346591","31451":"0","31452":"346611","31555":"348525","33050":"373777","33081":"373809","33110":"386738","33311":"376318","33358":"376365","33371":"387530","33382":"378155","33386":"378176","33393":"384965","33685":"394694"}"#;
pub const RAKSMART_DEFAULT_PRODUCT_ID: &str = "prod_01JMDSD0NVTZYWAW3X2TMZDYS7";

pub fn http_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .connect_timeout(Duration::from_secs(10))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .gzip(true)
        .brotli(true);
    if let Some(p) = proxy {
        let px = reqwest::Proxy::all(p).map_err(|e| anyhow!("代理地址无效 {p}: {e}"))?;
        b = b.proxy(px);
    }
    Ok(b.build()?)
}

// ═══════════════════════════ RAKsmart ═══════════════════════════

/// RAKsmart：配置器型商家。库存不在产品定义里（`stocklevel` 是产品级的 100，`stockcontrol` 是 false），
/// 真正的判定在测价接口 `POST /store/custom/price/get-product-price`：
/// `allow_add_cart` 为 false 就是缺货（加购会回「库存不足」），`discounted_price` 是秒杀后的价。
/// 这个接口不需要登录态。下单需要。
#[derive(Debug, Clone)]
pub struct RaksmartAdapter {
    /// WHMCS 的 pid（如 1889），用于下单。
    pid: String,
    /// 新商城的 product_id（如 prod_01JMDSD0NVTZYWAW3X2TMZDYS7），用于查库存。
    product_id: String,
    base: String,
    /// 想盯的套餐组合。空＝把「规格」维度下每个选项各当一个套餐。
    /// 每项形如 `{"name":"2C2G 秒杀","plan":"322485","configoptions":{...},"activity_id":"act_..."}`
    variants: Vec<Variant>,
}

/// 一个「套餐」＝一组固定的配置组合。RAKsmart 是配置器，同一 pid 有几十个维度，
/// 真正能买的东西是其中一组取值，所以由配置文件显式列出要盯的组合。
#[derive(Debug, Clone)]
pub struct Variant {
    name: String,
    /// 规格维度的选项 id（29330 这一维）。
    plan: String,
    /// 完整的 configoptions_data（下单时原样用）。
    configoptions: serde_json::Map<String, Value>,
    /// 活动id，有它才是秒杀价。
    activity_id: Option<String>,
    sample_id: Option<String>,
}

impl RaksmartAdapter {
    fn from_cfg(cfg: &Value) -> Result<Self> {
        let mut variants = Vec::new();
        if let Some(vs) = cfg.get("variants").and_then(Value::as_array) {
            for v in vs {
                variants.push(Variant {
                    name: v.get("name").and_then(Value::as_str).unwrap_or("套餐").to_string(),
                    // plan 在 payload 里可能是数字也可能是字符串，两种都接
                    plan: match v.get("plan") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        _ => String::new(),
                    },
                    configoptions: v.get("configoptions").and_then(Value::as_object).cloned().unwrap_or_default(),
                    activity_id: v.get("activity_id").and_then(Value::as_str).map(String::from),
                    sample_id: v.get("sample_id").and_then(Value::as_str).map(String::from),
                });
            }
        }
        Ok(Self {
            pid: cfg.get("pid").and_then(Value::as_str).unwrap_or("1889").to_string(),
            product_id: cfg
                .get("product_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("RAKsmart 需要 product_id（形如 prod_01J…），不是 pid"))?
                .to_string(),
            base: cfg
                .get("base")
                .and_then(Value::as_str)
                .unwrap_or("https://rak-ec-service.raksmart.com")
                .to_string(),
            variants,
        })
    }
}

#[async_trait]
impl Adapter for RaksmartAdapter {
    async fn fetch(&self, client: &reqwest::Client, _m: &Merchant) -> Result<FetchOutcome> {
        let mut out = Vec::new();
        let mut warnings = Vec::new();

        if self.variants.is_empty() {
            // 没配 variants：读产品定义，把「规格」维度下每个选项列出来（无库存概念，只报 Unknown）。
            let url = format!("{}/store/products/{}", self.base, self.product_id);
            let resp = client.get(&url).header("Origin", "https://billing.raksmart.com").send().await.context("请求 /store/products 失败")?;
            if !resp.status().is_success() {
                return Err(anyhow!("RAKsmart /store/products 返回 HTTP {}", resp.status()));
            }
            let v: Value = resp.json().await.context("响应不是 JSON")?;
            let options = v.pointer("/product/metadata/whmcs/configoptions/configoption").and_then(Value::as_array).cloned().unwrap_or_default();
            let plan_opt = options.iter().find(|o| o.get("id").and_then(Value::as_i64) == Some(29330)).ok_or_else(|| anyhow!("产品定义里没有规格维度(29330)"))?;
            let pid = &self.pid;
            for opt in plan_opt.pointer("/options/option").and_then(Value::as_array).into_iter().flatten() {
                let oid = opt.get("id").and_then(Value::as_i64).unwrap_or(0).to_string();
                let name = opt.get("name").and_then(Value::as_str).unwrap_or("?");
                let usd = opt.pointer("/pricing/USD/monthly").and_then(Value::as_f64);
                out.push(ProductSnapshot {
                    key: format!("{pid}:{oid}"),
                    name: name.to_string(),
                    line: Some("SV-VPS/Cloud-VM(Shared)".into()),
                    status: StockStatus::Unknown,
                    stock_qty: None,
                    spec: parse_spec_heuristic(name),
                    price: Price { usd_monthly: usd, raw: usd.map(|u| format!("${u:.2}/月（仅规格加价）")), cycle: Some("monthly".into()) },
                    url: Some(format!("https://billing.raksmart.com/ec/price?pid={pid}&configoption[29330]={oid}")),
                    extra: serde_json::json!({ "plan": oid }),
                });
            }
            warnings.push("未配置 variants：只列出规格选项，库存未知".into());
            return Ok(FetchOutcome { products: out, warnings });
        }

        // 配了 variants：逐个打测价接口。它是唯一同时回「价格」和「能不能加购」的接口，
        // 库存就藏在 allow_add_cart 里（缺货时它是 false，加购会报「库存不足」）。
        for v in &self.variants {
            let body = json!({
                "product_id": self.product_id,
                "billingcycle": "monthly",
                "activity_id": v.activity_id.as_deref().unwrap_or(""),
                "price_list_id": "",
                "quantity": 1,
                "language": "chinese-cn",
                "configoptions": v.configoptions,
                "sample_id": v.sample_id.as_deref().unwrap_or(""),
            });
            let resp = match client
                .post(format!("{}/store/custom/price/get-product-price", self.base))
                .header("Origin", "https://billing.raksmart.com")
                .header("Referer", "https://billing.raksmart.com/")
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => { warnings.push(format!("{} 测价请求失败：{e}", v.name)); continue; }
            };
            if !resp.status().is_success() {
                warnings.push(format!("{} 测价 HTTP {}", v.name, resp.status()));
                continue;
            }
            let p: Value = match resp.json().await {
                Ok(p) => p,
                Err(_) => { warnings.push(format!("{} 测价响应不是 JSON", v.name)); continue; }
            };
            if p.get("result").and_then(Value::as_str) != Some("success") {
                warnings.push(format!("{} 测价 result 不是 success：{}", v.name, p.get("message").and_then(Value::as_str).unwrap_or("?")));
                continue;
            }
            let can_buy = p.get("allow_add_cart").and_then(Value::as_bool).unwrap_or(false);
            let act_ok = p.pointer("/activity_validate/status").and_then(Value::as_bool).unwrap_or(false);
            // 秒杀品：活动有效 + 能加购 ＝ 有货。活动失效或不让加购都算缺货。
            let status = if can_buy && act_ok { StockStatus::InStock } else { StockStatus::SoldOut };
            let price = p.get("discounted_price").or_else(|| p.get("priceoverride")).and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok())
                .or_else(|| p.get("unit_price").and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok()));
            let orig = p.get("original_price").and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok());
            let raw = match (price, orig) {
                (Some(pr), Some(o)) if o > pr => format!("${pr:.2}/月（原 ${o:.2}）"),
                (Some(pr), _) => format!("${pr:.2}/月"),
                _ => "价格未知".into(),
            };
            let spec = parse_spec_heuristic(&v.name);
            out.push(ProductSnapshot {
                key: format!("{}:{}", self.pid, v.plan),
                name: v.name.clone(),
                line: p.get("product_name").and_then(Value::as_str).map(String::from),
                status,
                stock_qty: None,
                spec,
                price: Price { usd_monthly: price, raw: Some(raw), cycle: Some("monthly".into()) },
                url: Some(format!("https://billing.raksmart.com/ec/price?pid={}&configoption[29330]={}", self.pid, v.plan)),
                extra: json!({
                    "plan": v.plan,
                    "activity_id": v.activity_id,
                    "sample_id": v.sample_id,
                    "allow_add_cart": can_buy,
                    "activity_validate": p.get("activity_validate"),
                    "why": if can_buy && act_ok { Value::Null } else if !act_ok { Value::String("活动未生效或已结束".into()) } else { Value::String("不可加购（缺货）".into()) },
                }),
            });
        }
        Ok(FetchOutcome { products: out, warnings })
    }
}

/// 从套餐名里猜规格。RAKsmart 的名字形如「2 Cores,2 G」「1 Core,1 G」；也兼容「2核2G」。
/// Rust 的 regex 不支持环视，所以「G 不是路径分隔」这类排除改在代码里做。
fn parse_spec_heuristic(name: &str) -> Spec {
    static CPU: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static RAM: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static DISK: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let cpu = CPU.get_or_init(|| Regex::new(r"(\d+)\s*(?:核|Cores?|vCPUs?|CPUs?)\b").unwrap());
    let ram = RAM.get_or_init(|| Regex::new(r"(\d+)\s*(GB|G|MB|MB)\b").unwrap());
    let disk = DISK.get_or_init(|| Regex::new(r"(\d+)\s*G\s*(?:SSD|HDD|NVMe|硬盘|盘)").unwrap());
    let mut s = Spec::default();
    if let Some(c) = cpu.captures(name) {
        s.cpu = c[1].parse().ok();
    }
    if let Some(c) = ram.captures(name) {
        let after = &name[c.get(0).unwrap().end()..];
        if after.starts_with('/') { return s; }
        let n: i64 = c[1].parse().unwrap_or(0);
        s.ram_mb = Some(if &c[2] == "MB" { n } else { n * 1024 });
    }
    if let Some(c) = disk.captures(name) {
        s.disk_gb = c[1].parse().ok();
    }
    s
}

// ═══════════════════════════ BandwagonHost ═══════════════════════════

/// BWH：抓 `bwh81.net/store/xxx` 页面。套餐名在 `<strong>` 里，缺货时旁边有 `Out of Stock`。
/// 这个页面是 Next.js 渲染的，但价格和库存都在 HTML 里，正则够用。
#[derive(Debug, Clone)]
pub struct BwhAdapter {
    store_path: String,
    base: String,
}

impl BwhAdapter {
    fn from_cfg(cfg: &Value) -> Result<Self> {
        Ok(Self {
            store_path: cfg.get("store_path").and_then(Value::as_str).ok_or_else(|| anyhow!("BWH 需要 store_path"))?.to_string(),
            base: cfg.get("base").and_then(Value::as_str).unwrap_or("https://bwh81.net").to_string(),
        })
    }
}

#[async_trait]
impl Adapter for BwhAdapter {
    async fn fetch(&self, client: &reqwest::Client, _m: &Merchant) -> Result<FetchOutcome> {
        let url = format!("{}{}", self.base, self.store_path);
        let html = client.get(&url).send().await.context("请求 store 页失败")?.error_for_status()?.text().await?;
        let mut out = Vec::new();
        // 每个套餐块以 <div class="packagebox"> 开头
        for block in html.split("<div class=\"packagebox\">").skip(1) {
            let block = block.split("</div>\n</div>").next().unwrap_or(block);
            let name = Regex::new(r"<strong>([^<]{3,120})</strong>")
                .unwrap()
                .captures(block)
                .map(|c| c[1].trim().to_string())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let sold_out = block.contains("Out of Stock") || block.contains("out of stock");
            let price_usd = Regex::new(r"\$\s*(\d+(?:\.\d+)?)\s*(?:<[^>]+>\s*)*(?:/year|/yr|USD/Year|annually)")
                .unwrap()
                .captures(block)
                .and_then(|c| c[1].parse::<f64>().ok())
                .map(|y| y / 12.0);
            let key = slug(&name);
            out.push(ProductSnapshot {
                key: key.clone(),
                name: name.clone(),
                line: None,
                status: if sold_out { StockStatus::SoldOut } else { StockStatus::InStock },
                stock_qty: None,
                spec: parse_spec_heuristic(&name),
                price: Price {
                    usd_monthly: price_usd,
                    raw: price_usd.map(|p| format!("${:.2}/月(年付折算)", p)),
                    cycle: Some("annually".into()),
                },
                url: Some(format!("{}{}", self.base, self.store_path)),
                extra: serde_json::json!({ "source": "html" }),
            });
        }
        if out.is_empty() {
            return Err(anyhow!("BWH 页面里没解析到任何套餐（页面结构可能变了）"));
        }
        Ok(FetchOutcome { products: out, warnings: vec![] })
    }
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    while out.ends_with('-') { out.pop(); }
    out
}

// ═══════════════════════════ Stockping 聚合源 ═══════════════════════════

/// Stockping：`stockping.meowvps.com`。免费无 key，只读。
/// **安全铁律**：只取 `id` 和 `status` 和 `spec`/`price`，`url` 字段一律丢弃，由我们自己拼。
#[derive(Debug, Clone)]
pub struct StockpingAdapter {
    merchant: String,
    base: String,
}

impl StockpingAdapter {
    fn from_cfg(cfg: &Value) -> Result<Self> {
        Ok(Self {
            merchant: cfg.get("merchant").and_then(Value::as_str).ok_or_else(|| anyhow!("Stockping 需要 merchant"))?.to_string(),
            base: cfg.get("base").and_then(Value::as_str).unwrap_or("https://stockping.meowvps.com").to_string(),
        })
    }
}

#[async_trait]
impl Adapter for StockpingAdapter {
    async fn fetch(&self, client: &reqwest::Client, _m: &Merchant) -> Result<FetchOutcome> {
        let url = format!("{}/v1/products?merchant={}", self.base, self.merchant);
        let v: Value = client.get(&url).send().await.context("请求 stockping 失败")?.error_for_status()?.json().await?;
        let mut out = Vec::new();
        for p in v.get("products").and_then(Value::as_array).cloned().unwrap_or_default() {
            let id = p.get("id").and_then(Value::as_str).unwrap_or("");
            let name = p.get("name").and_then(Value::as_str).unwrap_or(id).to_string();
            let in_stock = p.get("in_stock").and_then(Value::as_bool).unwrap_or(false);
            let sp = p.get("spec").cloned().unwrap_or(Value::Null);
            let pr = p.get("price").cloned().unwrap_or(Value::Null);
            out.push(ProductSnapshot {
                key: slug(id),
                name,
                line: p.get("line").and_then(Value::as_str).map(String::from),
                status: if in_stock { StockStatus::InStock } else { StockStatus::SoldOut },
                stock_qty: p.get("stock_qty").and_then(Value::as_i64),
                spec: Spec {
                    cpu: sp.get("cpu").and_then(Value::as_i64),
                    ram_mb: sp.get("ram_mb").and_then(Value::as_i64),
                    disk_gb: sp.get("disk_gb").and_then(Value::as_i64),
                    disk_type: sp.get("disk_type").and_then(Value::as_str).map(String::from),
                    port_mbps: sp.get("port_mbps").and_then(Value::as_i64),
                    traffic_gb: sp.get("traffic_gb").and_then(Value::as_i64),
                    traffic_unlimited: sp.get("traffic_unlimited").and_then(Value::as_bool),
                    ipv4: None,
                    location: None,
                },
                price: stockping_price(&pr),
                url: None, // 铁律：不信它的 url
                extra: serde_json::json!({ "stockping_id": id }),
            });
        }
        Ok(FetchOutcome { products: out, warnings: vec![] })
    }
}

/// StockPing 的 price 是 `{amount, currency, cycle, text}`。cycle 有 month / quarterly / semiannual / annually …
/// 折算成「美元每月」方便规则比价；汇率写死一个保守值（只用于排序与阈值，不用于付款）。
fn stockping_price(pr: &Value) -> Price {
    let amount = pr.get("amount").and_then(Value::as_f64);
    let cur = pr.get("currency").and_then(Value::as_str).unwrap_or("USD");
    let cycle = pr.get("cycle").and_then(Value::as_str).unwrap_or("month");
    let text = pr.get("text").and_then(Value::as_str).map(String::from);
    let months: f64 = match cycle {
        "quarterly" => 3.0,
        "semiannual" | "semiannually" => 6.0,
        "annually" | "annual" | "year" => 12.0,
        "biennially" => 24.0,
        "triennially" => 36.0,
        _ => 1.0,
    };
    let fx = match cur {
        "EUR" => 1.08,
        "GBP" => 1.27,
        "CNY" => 0.138,
        "CAD" => 0.73,
        "JPY" => 0.0066,
        _ => 1.0,
    };
    Price { usd_monthly: amount.map(|a| a / months * fx), raw: text, cycle: Some(cycle.to_string()) }
}

// ═══════════════════════════ 通用 JSON ═══════════════════════════

/// 用户自己给一个 JSON 接口和取法。配置：
/// ```json
/// { "url": "...", "items_path": "/data/plans",
///   "key_path": "/id", "name_path": "/name",
///   "stock_path": "/stockAvailable", "stock_is_bool": true,
///   "qty_path": "/qty", "price_path": "/price", "line_path": "/area" }
/// ```
#[derive(Debug, Clone)]
pub struct GenericJsonAdapter {
    url: String,
    items_path: String,
    key_path: String,
    name_path: String,
    stock_path: String,
    stock_is_bool: bool,
    qty_path: Option<String>,
    price_path: Option<String>,
    line_path: Option<String>,
}

impl GenericJsonAdapter {
    fn from_cfg(cfg: &Value) -> Result<Self> {
        let s = |k: &str, d: &str| cfg.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
        Ok(Self {
            url: s("url", ""),
            items_path: s("items_path", ""),
            key_path: s("key_path", "/id"),
            name_path: s("name_path", "/name"),
            stock_path: s("stock_path", "/in_stock"),
            stock_is_bool: cfg.get("stock_is_bool").and_then(Value::as_bool).unwrap_or(true),
            qty_path: cfg.get("qty_path").and_then(Value::as_str).map(String::from),
            price_path: cfg.get("price_path").and_then(Value::as_str).map(String::from),
            line_path: cfg.get("line_path").and_then(Value::as_str).map(String::from),
        })
    }
}

#[async_trait]
impl Adapter for GenericJsonAdapter {
    async fn fetch(&self, client: &reqwest::Client, _m: &Merchant) -> Result<FetchOutcome> {
        if self.url.is_empty() {
            return Err(anyhow!("GenericJson 需要 url"));
        }
        let v: Value = client.get(&self.url).send().await?.error_for_status()?.json().await?;
        let items: Vec<Value> = if self.items_path.is_empty() {
            v.as_array().cloned().unwrap_or_default()
        } else {
            v.pointer(&self.items_path).and_then(Value::as_array).cloned().unwrap_or_default()
        };
        let mut out = Vec::new();
        for it in items {
            let key = it.pointer(&self.key_path).map(|x| x.to_string().trim_matches('"').to_string()).unwrap_or_default();
            if key.is_empty() {
                continue;
            }
            let name = it.pointer(&self.name_path).and_then(Value::as_str).unwrap_or(&key).to_string();
            let status = if self.stock_is_bool {
                match it.pointer(&self.stock_path).and_then(Value::as_bool) {
                    Some(true) => StockStatus::InStock,
                    Some(false) => StockStatus::SoldOut,
                    None => StockStatus::Unknown,
                }
            } else {
                match it.pointer(&self.stock_path).and_then(Value::as_i64) {
                    Some(q) if q > 0 => StockStatus::InStock,
                    Some(_) => StockStatus::SoldOut,
                    None => StockStatus::Unknown,
                }
            };
            let price = self.price_path.as_ref().and_then(|p| it.pointer(p)).and_then(Value::as_f64);
            out.push(ProductSnapshot {
                key,
                name,
                line: self.line_path.as_ref().and_then(|p| it.pointer(p)).and_then(Value::as_str).map(String::from),
                status,
                stock_qty: self.qty_path.as_ref().and_then(|p| it.pointer(p)).and_then(Value::as_i64),
                spec: Spec::default(),
                price: Price { usd_monthly: price, raw: price.map(|p| format!("${p:.2}")), cycle: None },
                url: None,
                extra: it.clone(),
            });
        }
        Ok(FetchOutcome { products: out, warnings: vec![] })
    }
}

// ═══════════════════════════ 通用 HTML ═══════════════════════════

/// 抓 HTML 页面，正则切套餐块，再判缺货。配置：
/// ```json
/// { "url": "...", "block_start": "<div class=\"pkg\">", "block_end": "</div>",
///   "name_regex": "<strong>([^<]+)</strong>",
///   "oos_regex": "Out of Stock|缺货|售罄",
///   "count_regex": "(\\d+)\\s*(?:Available|可用)" }
/// ```
#[derive(Debug, Clone)]
pub struct GenericHtmlAdapter {
    url: String,
    block_start: String,
    block_end: String,
    name_regex: Regex,
    oos_regex: Option<Regex>,
    count_regex: Option<Regex>,
    price_regex: Option<Regex>,
}

impl GenericHtmlAdapter {
    fn from_cfg(cfg: &Value) -> Result<Self> {
        let s = |k: &str| cfg.get(k).and_then(Value::as_str);
        let rx = |k: &str| -> Result<Option<Regex>> {
            match s(k) {
                Some(p) => Ok(Some(Regex::new(p).with_context(|| format!("{k} 正则无效: {p}"))?)),
                None => Ok(None),
            }
        };
        Ok(Self {
            url: s("url").ok_or_else(|| anyhow!("GenericHtml 需要 url"))?.to_string(),
            block_start: s("block_start").unwrap_or("<div class=\"package\">").to_string(),
            block_end: s("block_end").unwrap_or("</div>").to_string(),
            name_regex: Regex::new(s("name_regex").unwrap_or(r"<strong>([^<]{2,120})</strong>"))?,
            oos_regex: rx("oos_regex")?,
            count_regex: rx("count_regex")?,
            price_regex: rx("price_regex")?,
        })
    }
}

#[async_trait]
impl Adapter for GenericHtmlAdapter {
    async fn fetch(&self, client: &reqwest::Client, _m: &Merchant) -> Result<FetchOutcome> {
        let html = client.get(&self.url).send().await?.error_for_status()?.text().await?;
        let mut out = Vec::new();
        for block in html.split(&self.block_start).skip(1) {
            let block = block.split(&self.block_end).next().unwrap_or(block);
            let Some(c) = self.name_regex.captures(block) else { continue };
            let name = c.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let qty = self.count_regex.as_ref().and_then(|r| r.captures(block)).and_then(|c| c[1].parse::<i64>().ok());
            let status = if let Some(q) = qty {
                if q > 0 { StockStatus::InStock } else { StockStatus::SoldOut }
            } else if self.oos_regex.as_ref().map(|r| r.is_match(block)).unwrap_or(false) {
                StockStatus::SoldOut
            } else {
                StockStatus::InStock
            };
            let price = self.price_regex.as_ref().and_then(|r| r.captures(block)).and_then(|c| c[1].parse::<f64>().ok());
            out.push(ProductSnapshot {
                key: slug(&name),
                name: name.clone(),
                line: None,
                status,
                stock_qty: qty,
                spec: parse_spec_heuristic(&name),
                price: Price { usd_monthly: price, raw: price.map(|p| format!("${p:.2}")), cycle: None },
                url: Some(self.url.clone()),
                extra: serde_json::json!({ "source": "html" }),
            });
        }
        if out.is_empty() {
            return Err(anyhow!("GenericHtml 没解析到任何套餐，检查 block_start / name_regex"));
        }
        Ok(FetchOutcome { products: out, warnings: vec![] })
    }
}

// ═══════════════════ OVH（dedicated / Kimsufi 系列）═══════════════════
// 公开的可用性接口，不需要登录态；下单才要 API 密钥。
// GET https://eu.api.ovh.com/v1/dedicated/server/datacenter/availabilities?planCode=27skle06-v1
// 返回每个 fqn（内存+盘型组合）在各机房的 availability：
//   "unavailable" | "1H-high" | "24H-high" | ...
#[derive(Debug, Clone)]
pub struct OvhAdapter {
    pub plan_code: String,
    pub base: String,
}

impl OvhAdapter {
    pub fn from_cfg(_pid: &str, cfg: &serde_json::Value) -> Self {
        Self {
            plan_code: cfg.get("plan_code").and_then(|v| v.as_str()).unwrap_or("27skle06-v1").to_string(),
            base: cfg.get("base").and_then(|v| v.as_str()).unwrap_or("https://eu.api.ovh.com").to_string(),
        }
    }
}

#[async_trait]
impl Adapter for OvhAdapter {
    async fn fetch(&self, client: &reqwest::Client, m: &Merchant) -> Result<FetchOutcome> {
        let url = format!(
            "{}/v1/dedicated/server/datacenter/availabilities?planCode={}",
            self.base, self.plan_code
        );
        let txt = client
            .get(&url)
            .header("accept", "application/json")
            .send()
            .await?
            .text()
            .await?;
        let arr: Vec<serde_json::Value> = serde_json::from_str(&txt)
            .map_err(|e| anyhow::anyhow!("OVH 返回不是 JSON：{e}；前 120 字：{}", &txt[..txt.len().min(120)]))?;
        let cfg: serde_json::Value = serde_json::from_str(&m.config).unwrap_or(Value::Null);
        let only: Vec<String> = cfg
            .get("datacenters")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let mut out = Vec::new();
        for g in &arr {
            let fqn = g.get("fqn").and_then(|v| v.as_str()).unwrap_or("");
            let memory = g.get("memory").and_then(|v| v.as_str()).unwrap_or("");
            let storage = g.get("storage").and_then(|v| v.as_str()).unwrap_or("");
            for dc in g.get("datacenters").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
                let dcn = dc.get("datacenter").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !only.is_empty() && !only.iter().any(|x| x == &dcn) {
                    continue;
                }
                let av = dc.get("availability").and_then(|v| v.as_str()).unwrap_or("unavailable");
                let in_stock = av != "unavailable";
                // key 用 fqn.dc：fqn 已经包含内存与盘型，dc 是机房
                let key = format!("{}.{}", fqn, dcn);
                out.push(ProductSnapshot {
                    key,
                    name: format!("{} · {} · {}", self.plan_code, short_mem(memory), short_storage(storage)),
                    line: Some(format!("{} {}", self.plan_code, dcn.to_uppercase())),
                    status: if in_stock { StockStatus::InStock } else { StockStatus::SoldOut },
                    stock_qty: None,
                    spec: Spec {
                        cpu: None,
                        ram_mb: parse_gb(memory).map(|g| g * 1024),
                        disk_gb: parse_storage_total(storage),
                        disk_type: Some(storage.to_string()),
                        port_mbps: None,
                        traffic_gb: None,
                        traffic_unlimited: None,
                        ipv4: None,
                        location: Some(dcn.clone()),
                    },
                    price: Price { usd_monthly: None, raw: Some(self.plan_code.clone()), cycle: Some("month".into()) },
                    url: Some(format!("https://eco.ovhcloud.com/en-ie/kimsufi/{}/", self.plan_code)),
                    extra: json!({ "availability": av, "datacenter": dcn }),
                });
            }
        }
        Ok(FetchOutcome { products: out, warnings: vec![] })
    }
}

fn short_mem(m: &str) -> String {
    // ram-128g-ddr4-ecc-2400 → 128G
    m.split('-').find(|x| x.ends_with('g')).unwrap_or(m).to_uppercase()
}
fn short_storage(s: &str) -> String {
    // hybridsoftraid-2x4000sa-2x500nvme → 2×4000SA+2×500NVMe
    s.split('-').skip(1).collect::<Vec<_>>().join("-")
}
fn parse_gb(m: &str) -> Option<i64> {
    let t = m.split('-').find(|x| x.ends_with('g'))?;
    t.trim_end_matches('g').parse().ok()
}
fn parse_storage_total(s: &str) -> Option<i64> {
    // 2x4000 这类取总和
    let mut total = 0i64;
    for part in s.split('-') {
        if let Some(idx) = part.find('x') {
            let (n, cap) = part.split_at(idx);
            let n: i64 = n.parse().unwrap_or(1);
            let cap: String = cap[1..].chars().take_while(|c| c.is_ascii_digit()).collect();
            total += n * cap.parse::<i64>().unwrap_or(0);
        }
    }
    if total > 0 { Some(total) } else { None }
}


/// 取页脚本的位置：优先环境变量 `SENTINEL_CDP_FETCH`，否则用工作目录下的 tools/cdp_fetch.py。
/// 这个脚本不进仓库（它依赖本机 Chrome 桥），换机器时自己指一下。
pub fn cdp_script() -> String {
    std::env::var("SENTINEL_CDP_FETCH")
        .unwrap_or_else(|_| "tools/cdp_fetch.py".to_string())
}

// ═══════════════════ DartNode（Cloudflare 后面，靠本机浏览器取）═══════════════════
// 用 tools/cdp_fetch.py 借用户已登录的 Chrome 拿页面文字，再按块切。
#[derive(Debug, Clone)]
pub struct DartnodeAdapter {
    pub url: String,
    pub base: String,
}

impl DartnodeAdapter {
    pub fn from_cfg(cfg: &serde_json::Value) -> Self {
        Self {
            url: cfg
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("https://dartnode.com/landing/black-friday")
                .to_string(),
            base: cfg.get("base").and_then(|v| v.as_str()).unwrap_or("https://dartnode.com").to_string(),
        }
    }

    fn fetch_text(&self) -> Result<String> {
        // 页面是重前端，第一次可能还没渲染完：太短就再等一次
        let mut best = String::new();
        for wait in ["10", "16"] {
            let txt = self.fetch_text_once(wait)?;
            if txt.len() > best.len() {
                best = txt;
            }
            if best.len() > 1500 {
                break;
            }
        }
        if best.len() < 200 {
            anyhow::bail!("页面没取到内容（{} 字节），Chrome 可能没开或页面还在加载", best.len());
        }
        Ok(best)
    }

    fn fetch_text_once(&self, wait: &str) -> Result<String> {
        let out = std::process::Command::new("python3")
            .arg(&cdp_script())
            .arg("text")
            .arg(&self.url)
            .arg(wait)
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "cdp_fetch 失败：{}",
                String::from_utf8_lossy(&out.stderr).chars().take(160).collect::<String>()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

#[async_trait]
impl Adapter for DartnodeAdapter {
    async fn fetch(&self, _client: &reqwest::Client, _m: &Merchant) -> Result<FetchOutcome> {
        // cdp_fetch 是同步子进程，放到阻塞线程里跑
        let txt = tokio::task::spawn_blocking({
            let me = self.clone();
            move || me.fetch_text()
        })
        .await
        .map_err(|e| anyhow::anyhow!("线程挂了：{e}"))??;
        let mut out = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        // 页面把每档写成：标题 / 描述 / 价格行 "$10 /yr" / 库存行 "Unlimited stock" 或 "7 left"
        let lines: Vec<&str> = txt.lines().map(|l| l.trim()).collect();
        for (i, l) in lines.iter().enumerate() {
            if !l.starts_with('$') || !l.contains('/') {
                continue;
            }
            // 标题：优先找带「- $」的那一行（DartNode 的标题自带价格），否则往回找第一段像名字的
            let mut name = String::new();
            for j in (0..i).rev().take(14) {
                let c = lines[j];
                if c.contains(" - $") {
                    name = c.to_string();
                    break;
                }
            }
            if name.is_empty() {
                for j in (0..i).rev().take(12) {
                    let c = lines[j];
                    if c.len() > 8 && !c.contains("LIVE NOW") && !c.starts_with('$') && !c.contains("CLAIM IT")
                        && !c.starts_with("Black Friday cornerstone") && !c.ends_with("...")
                    {
                        name = c.to_string();
                        break;
                    }
                }
            }
            if name.is_empty() {
                continue;
            }
            // 价格后面 1–4 行找库存
            let mut stock_line = String::new();
            for j in i + 1..(i + 5).min(lines.len()) {
                let c = lines[j];
                if c.contains("left") || c.contains("Unlimited stock") || c.contains("gone") || c.contains("Pre-order") {
                    stock_line = c.to_string();
                    break;
                }
            }
            let sold = stock_line.contains("gone");
            let qty = stock_line
                .split_whitespace()
                .find(|w| w.chars().all(|c| c.is_ascii_digit()))
                .and_then(|w| w.parse::<i64>().ok());
            let usd = l
                .trim_start_matches('$')
                .split('/')
                .next()
                .and_then(|v| v.trim().replace(',', "").parse::<f64>().ok());
            let mut key = format!("dn:{}", slug(&name));
            let mut n = 2;
            while seen.contains(&key) {
                key = format!("dn:{}-{}", slug(&name), n);
                n += 1;
            }
            seen.insert(key.clone());
            out.push(ProductSnapshot {
                key: key.clone(),
                name: name.clone(),
                line: Some(l.to_string()),
                status: if sold { StockStatus::SoldOut } else { StockStatus::InStock },
                stock_qty: qty,
                spec: parse_spec_heuristic(&name),
                price: Price {
                    usd_monthly: usd.map(|v| if l.contains("/yr") { v / 12.0 } else { v }),
                    raw: Some(l.to_string()),
                    cycle: Some(if l.contains("/yr") { "year".into() } else { "month".into() }),
                },
                url: Some(self.url.clone()),
                extra: json!({ "stock_line": stock_line }),
            });
        }
        Ok(FetchOutcome {
            products: out,
            warnings: vec!["DartNode 走本机 Chrome 取页；Chrome 没开或没登录会取不到".into()],
        })
    }
}
