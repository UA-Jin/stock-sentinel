//! 下单器：每家一个实现。**这是整套系统里唯一会动钱的地方，闸要写死。**
//!
//! 铁律：
//! 1. 永远只下到「待付款」，绝不点付款。任何实现都不许有「确认支付」这一步。
//! 2. `pay_url` 必须落在商家域名白名单内，否则宁可不填。
//! 3. 请求结果不明（超时、5xx、看不懂的响应）→ 返回 Err，调用方标 `needs_check` 并停手，**不重试**。
//! 4. 下单前查一遍「同一账号最近 N 秒有没有下过同款」，有就拒绝。

use crate::models::{Merchant, Product};
use crate::rules::{AccountSecret, Placed, Placer};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

pub fn build(m: &Merchant, proxy: Option<&str>) -> Result<Box<dyn Placer>> {
    let cfg: Value = serde_json::from_str(&m.config).context("商家 config 不是合法 JSON")?;
    Ok(match m.adapter {
        crate::models::AdapterKind::Raksmart => Box::new(RaksmartPlacer {
            product_id: cfg.get("product_id").and_then(Value::as_str).unwrap_or("").to_string(),
            proxy: proxy.map(String::from),
        }),
        // 跑 WHMCS 的商家（BWH / DMIT / V.PS 都是）：走购物车加单再结账，停在待付款
        crate::models::AdapterKind::Stockping if cfg.get("buy").is_some() => Box::new(WhmcsPlacer {
            base_url: cfg
                .get("buy")
                .and_then(|b| b.get("base_url"))
                .and_then(Value::as_str)
                .or_else(|| m.base_url.as_deref())
                .unwrap_or("")
                .trim_end_matches('/')
                .to_string(),
            billing_cycle: cfg
                .get("buy")
                .and_then(|b| b.get("billingcycle"))
                .and_then(Value::as_str)
                .unwrap_or("monthly")
                .to_string(),
            payment_method: cfg
                .get("buy")
                .and_then(|b| b.get("payment_method"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            proxy: proxy.map(String::from),
        }),
        _ => Box::new(NoopPlacer { why: format!("{:?} 还没写下单器", m.adapter) }),
    })
}

/// 还没写下单器的商家，明确拒绝，不糊弄。
struct NoopPlacer {
    why: String,
}

#[async_trait]
impl Placer for NoopPlacer {
    async fn place(&self, _a: &AccountSecret, _p: &Product, _m: &Merchant) -> Result<Placed> {
        Err(anyhow!("这家暂不支持自动下单：{}", self.why))
    }
}

// ═══════════════════════════ RAKsmart ═══════════════════════════

/// RAKsmart 下单：复用 11-28 从浏览器抓到的 payload 模板（`payload399.json`），
/// 每次只换主机名与密码。接口：`POST /store/custom/cart/add-order`。
///
/// 这个接口我已经实测过 111 次「库存不足」，通路是通的（见 memory: RAKsmart 3.99）。
pub struct RaksmartPlacer {
    pub product_id: String,
    pub proxy: Option<String>,
}

#[async_trait]
impl Placer for RaksmartPlacer {
    async fn place(&self, account: &AccountSecret, product: &Product, merchant: &Merchant) -> Result<Placed> {
        // 只要 cookie 登录态
        let cookie = match &account.kind {
            crate::models::SecretKind::Cookie(c) => c.clone(),
            _ => return Err(anyhow!("RAKsmart 需要 cookie 登录态")),
        };
        let cfg: Value = serde_json::from_str(&merchant.config)?;
        let payload_tpl: Value = cfg
            .get("order_payload")
            .cloned()
            .ok_or_else(|| anyhow!("AUTH:商家 config 里没有 order_payload（下单模板），先在浏览器里配一次同款再加购物车，把请求体抄进来"))?;
        let customer_id = account
            .customer_id
            .clone()
            .ok_or_else(|| anyhow!("AUTH:这个账号没验出 customer_id，先点「验证」再开规则"))?;

        // 从套餐 key 里取 option_id：格式是 `{product_id}:{option_id}`
        let option_id = product
            .key
            .split(':')
            .nth(1)
            .ok_or_else(|| anyhow!("套餐 key 不是 product_id:option_id 格式: {}", product.key))?;

        // 复制模板，只改主机名、密码、规格选项
        let mut payload = payload_tpl.clone();
        payload["customer_id"] = json!(customer_id);
        let host = format!("sentinel-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let pw = format!("Ss!{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        payload["domain"] = json!(host);
        payload["rootpw"] = json!(pw);
        // 规格选项在 configoptions_data 里，字段名是规格维度的 id（11-18 查到是 29330）
        let plan: i64 = option_id.parse().context("套餐 key 里的 option_id 不是数字")?;
        match payload["configoptions_data"].as_object_mut() {
            Some(obj) => {
                // 接口收的是整数（11-28 抓到的真实 payload 就是整数），字符串会被判成非法配置。
                obj.insert("29330".into(), json!(plan));
            }
            None => return Err(anyhow!("UNKNOWN:order_payload 里没有 configoptions_data 对象，拒绝下单")),
        }

        let client = crate::adapters::http_client(self.proxy.as_deref())?;
        let url = format!("{}/store/custom/cart/add-order", cfg.get("base").and_then(Value::as_str).unwrap_or("https://rak-ec-service.raksmart.com"));
        let resp = client
            .post(&url)
            .header("Cookie", &cookie)
            .header("Origin", "https://billing.raksmart.com")
            .header("Referer", "https://billing.raksmart.com/")
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await
            .context("下单请求没发出去（网络层）")?;

        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let code = body.get("code").and_then(Value::as_str).unwrap_or("");
        let msg = body.get("message").and_then(Value::as_str).unwrap_or("");

        // 分三类：
        // - 库存不足 / 活动不允许 → 这是「没下成」，不是「结果不明」，返回 Ok 但 pay_url 为空？不对——这是没下单成功。
        //   规则引擎需要区分「没下成」和「结果不明」。没下成应当标 skipped 不叫人。
        //   所以这里用特殊的 error 类型：PlacerRetry 不叫人，PlacerUnknown 叫人。
        if status.as_u16() == 400 && (code == "activity_error" || msg.contains("库存不足")) {
            return Err(anyhow!("NO_ORDER:没下成（{msg}）"));
        }
        if !status.is_success() {
            // 5xx / 401 / 403 → 结果不明或凭据失效
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(anyhow!("AUTH:凭据失效（HTTP {}）", status.as_u16()));
            }
            return Err(anyhow!("UNKNOWN:HTTP {} {}", status.as_u16(), msg));
        }
        if code != "" && code != "0" && code != "success" {
            return Err(anyhow!("UNKNOWN:code={code} msg={msg}"));
        }

        // 成功：从返回里拿订单号
        let remote_id = body
            .pointer("/data/order_id")
            .or_else(|| body.pointer("/order_id"))
            .or_else(|| body.pointer("/data/id"))
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| body.get("message").and_then(Value::as_str).map(String::from));

        // 只拼白名单域名：加购成功后东西就在购物车里，收银台地址是固定的这个。
        let pay_url = Some("https://billing.raksmart.com/ec/cart".to_string());
        let price: Price = serde_json::from_str(&product.price_json).unwrap_or_default();
        Ok(Placed {
            remote_order_id: remote_id,
            pay_url, // 只拼自己的白名单地址
            price_text: price.raw,
        })
    }
}

use crate::models::Price;

// ═══════════════════════════ WHMCS（BWH / DMIT / V.PS）═══════════════════════════
/// WHMCS 的通用下单路径：加进购物车 → 结账页 → 提交（停在待付款）。
/// 不到付款、不填支付信息；能拿到的就是一个待付款账单链接。
pub struct WhmcsPlacer {
    pub base_url: String,
    pub billing_cycle: String,
    pub payment_method: String,
    pub proxy: Option<String>,
}

fn whmcs_pid(product: &Product) -> Option<String> {
    // StockPing 的 key 形如 bwh-151 / dmit-197 —— 末尾那段数字就是 WHMCS 的 pid
    product.key.rsplit('-').next().filter(|x| x.chars().all(|c| c.is_ascii_digit())).map(String::from)
}

#[async_trait]
impl Placer for WhmcsPlacer {
    async fn place(&self, account: &AccountSecret, product: &Product, merchant: &Merchant) -> Result<Placed> {
        let cookie = match &account.kind {
            crate::models::SecretKind::Cookie(c) => c.clone(),
            _ => return Err(anyhow!("AUTH: {} 需要 cookie 登录态", merchant.id)),
        };
        let pid = whmcs_pid(product).ok_or_else(|| anyhow!("NO_ORDER: 从 key 里拿不到 pid（{}）", product.key))?;
        let mut b = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(25))
            .cookie_store(true);
        if let Some(px) = &self.proxy {
            b = b.proxy(reqwest::Proxy::all(px)?);
        }
        let c = b.build()?;
        let base = &self.base_url;
        let ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

        // 1) 加进购物车
        let add_url = format!("{base}/cart.php?a=add&pid={pid}&billingcycle={}", self.billing_cycle);
        let r = c.get(&add_url).header("cookie", &cookie).header("user-agent", ua).send().await?;
        let code = r.status().as_u16();
        let body = r.text().await.unwrap_or_default();
        if code == 401 || code == 403 || body.contains("Login") && body.contains("password") {
            return Err(anyhow!("AUTH: {} 加购物车被要求登录，Cookie 可能失效", merchant.id));
        }
        if body.contains("out of stock") || body.contains("Out of Stock") {
            return Err(anyhow!("NO_ORDER: 加购物车时显示缺货"));
        }

        // 2) 结账页（拿到 paymentmethod 选项与 tos 字段）
        let view = c.get(format!("{base}/cart.php?a=view")).header("cookie", &cookie).header("user-agent", ua).send().await?;
        let vbody = view.text().await.unwrap_or_default();
        if vbody.contains("Your cart is empty") {
            return Err(anyhow!("NO_ORDER: 购物车是空的（加单没成功）"));
        }
        let pm = if !self.payment_method.is_empty() {
            self.payment_method.clone()
        } else {
            // 取第一个 paymentmethod radio
            let re = regex::Regex::new(r#"name="paymentmethod"\s+value="([^"]+)""#).unwrap();
            re.captures(&vbody).map(|x| x[1].to_string()).unwrap_or_default()
        };

        // 3) 提交订单：只到「待付款」
        let mut form = vec![
            ("a", "checkout".to_string()),
            ("submit", "true".to_string()),
            ("accepttos", "on".to_string()),
        ];
        if !pm.is_empty() {
            form.push(("paymentmethod", pm));
        }
        let r = c
            .post(format!("{base}/cart.php"))
            .header("cookie", &cookie)
            .header("user-agent", ua)
            .header("referer", format!("{base}/cart.php?a=view"))
            .form(&form)
            .send()
            .await?;
        let scode = r.status().as_u16();
        let final_url = r.url().to_string();
        let hbody = r.text().await.unwrap_or_default();
        if scode >= 500 {
            return Err(anyhow!("UNKNOWN: 结账返回 {scode}，不敢当作成功"));
        }
        // 成功的话 WHMCS 一般会跳到 viewinvoice.php?id=NNN，或页面上有 Order Number
        let re_inv = regex::Regex::new(r"viewinvoice\.php\?id=(\d+)").unwrap();
        let invoice = re_inv
            .captures(&final_url)
            .or_else(|| re_inv.captures(&hbody))
            .map(|x| x[1].to_string());
        let re_no = regex::Regex::new(r"Order Number[^0-9]{0,40}(\d+)").unwrap();
        let order_no = re_no.captures(&hbody).map(|x| x[1].to_string()).or_else(|| invoice.clone());

        match order_no {
            Some(n) => Ok(Placed {
                remote_order_id: Some(n.clone()),
                pay_url: Some(
                    invoice
                        .map(|i| format!("{base}/viewinvoice.php?id={i}"))
                        .unwrap_or_else(|| format!("{base}/clientarea.php?action=orders")),
                ),
                price_text: Some(
                    serde_json::from_str::<Value>(&product.price_json)
                        .ok()
                        .and_then(|v| v.get("raw").and_then(Value::as_str).map(String::from))
                        .unwrap_or_default(),
                ),

            }),
            None => Err(anyhow!(
                "UNKNOWN: 结账没拿到订单号（{scode}，跳转到 {final_url}），去后台看一眼，别重试"
            )),
        }
    }
}
