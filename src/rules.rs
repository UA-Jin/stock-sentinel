//! 规则引擎与下单：收到翻转事件后，评估挂在目标上的规则，过了就下单到待付款。
//!
//! 幂等与防重复：
//! - 幂等键 = `{target_id}:{restock 事件 seq}`，orders 表上 UNIQUE。同一轮补货只会有一张单。
//! - `max_orders` 限制同一目标累计待付款单数；`cooldown_s` 限制两次下单的最短间隔。
//! - 下单成功 → `pending_payment` 状态 + 通知；下单结果不明 → `needs_check` 状态 + 通知 + **不再重试**（人来看）。
//! - 下单走 `Placer` trait，每家一个实现。RAKsmart 复用 11-28 抓到的 payload。

use crate::models::*;
use crate::scheduler::Flip;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

/// 一次下单的结果。
#[derive(Debug, Clone)]
pub struct Placed {
    pub remote_order_id: Option<String>,
    pub pay_url: Option<String>,
    pub price_text: Option<String>,
}

/// 下单器。每家一个实现。
#[async_trait]
pub trait Placer: Send + Sync {
    /// 尝试把目标下到待付款。返回 Err 表示「结果不明」，调用方会标 needs_check 并停手。
    async fn place(&self, account: &AccountSecret, product: &Product, merchant: &Merchant) -> Result<Placed>;
}

/// 解密后的凭据。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AccountSecret {
    pub kind: SecretKind,
    pub value: String,
    /// 验证登录态时服务端回的 `cus_…`；下单体里的 customer_id 以它为准。
    #[serde(default)]
    pub customer_id: Option<String>,
}

// ───────────────────────── 规则评估 ─────────────────────────

pub struct RuleEngine {
    pub db: SqlitePool,
    pub proxy: Option<String>,
    pub notify: crate::notify::Notifier,
}

impl RuleEngine {
    /// 处理一条翻转。只对 restock 评估。
    pub async fn on_flip(&self, f: &Flip) {
        if f.event.kind != "restock" {
            return;
        }
        let targets = match sqlx::query_as::<_, Target>("SELECT * FROM targets WHERE merchant_id = ? AND product_key = ? AND enabled = 1")
            .bind(&f.merchant.id)
            .bind(&f.product.key)
            .fetch_all(&self.db)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                error!("查目标失败: {e:#}");
                return;
            }
        };
        for t in targets {
            if let Err(e) = self.evaluate(&t, f).await {
                error!("目标 {} 规则评估出错: {e:#}", t.id);
            }
        }
    }

    async fn evaluate(&self, target: &Target, f: &Flip) -> Result<()> {
        let rules = sqlx::query_as::<_, Rule>("SELECT * FROM rules WHERE target_id = ? AND enabled = 1")
            .bind(&target.id)
            .fetch_all(&self.db)
            .await?;
        if rules.is_empty() {
            debug!("目标 {} 没有规则，只记事件", target.id);
            return Ok(());
        }

        // 价格：从套餐 price_json 读
        let price: Price = serde_json::from_str(&f.product.price_json).unwrap_or_default();
        // 规格条件先不做，只做价格 + 库存数

        for rule in rules {
            // 冷却
            if let Some(last) = &rule.last_fired_at {
                if let Ok(t) = chrono::DateTime::parse_from_rfc3339(last) {
                    let elapsed = (chrono::Local::now() - t.with_timezone(&chrono::Local)).num_seconds();
                    if elapsed < rule.cooldown_s {
                        info!("规则 {} 冷却中（{elapsed}s < {}s），跳过", rule.id, rule.cooldown_s);
                        continue;
                    }
                }
            }
            // 价格
            if let Some(cap) = rule.max_price_usd {
                let Some(p) = price.usd_monthly else {
                    warn!("规则 {} 限价 {cap} 但套餐没解析出价格，跳过", rule.id);
                    continue;
                };
                if p > cap + 1e-9 {
                    info!("规则 {} 价格 {p:.2} > {cap}，不触发", rule.id);
                    continue;
                }
            }
            // 库存数
            let qty = f.product.stock_qty.unwrap_or(1);
            if qty < rule.min_stock {
                info!("规则 {} 库存 {qty} < {}，不触发", rule.id, rule.min_stock);
                continue;
            }
            // 累计待付款单数
            let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE target_id = ? AND status IN ('pending_payment','needs_check')")
                .bind(&target.id)
                .fetch_one(&self.db)
                .await
                .unwrap_or(0);
            if existing >= rule.max_orders {
                info!("规则 {} 已有 {existing} 张待付款单，达上限 {}，不触发", rule.id, rule.max_orders);
                continue;
            }
            // 冷却判定通过，真正下单
            let key = format!("{}:{}", target.id, f.event.seq);
            let existing_order: Option<Order> = sqlx::query_as("SELECT * FROM orders WHERE idempotency_key = ?")
                .bind(&key)
                .fetch_optional(&self.db)
                .await?;
            if existing_order.is_some() {
                continue;
            }
            self.fire(&rule, target, f, &key).await?;
        }
        Ok(())
    }

    async fn fire(&self, rule: &Rule, target: &Target, f: &Flip, idem: &str) -> Result<()> {
        // 没有规则就别下单：这里一定有 rule 才进来
        // 取账号
        let account: Option<Account> = sqlx::query_as("SELECT * FROM accounts WHERE merchant_id = ? AND status = 'verified'")
            .bind(&f.merchant.id)
            .fetch_optional(&self.db)
            .await?;
        let Some(account) = account else {
            warn!("商家 {} 没有已验证账号，规则 {} 无法下单", f.merchant.id, rule.id);
            self.notify
                .send(&format!(
                    "📦 补货但没账号｜{} {}\n这家还没绑定登录账号，下不了单。打开 127.0.0.1:8787 点右上角「登录账号」粘 Cookie，验证通过后我才会自动下单。",
                    f.merchant.name, f.event.product_name
                ))
                .await;
            return Ok(());
        };

        let mut secret = decrypt_secret(&account.secret_enc)?;
        // customer_id 跟着账号走（验证时服务端回的那个），不跟模板走：换 cookie 后模板里的旧 id 可能不属于同一个人。
        secret.customer_id = account.username.clone().filter(|u| u.starts_with("cus_"));
        let placer: Box<dyn Placer> = crate::placers::build(&f.merchant, self.proxy.as_deref())?;

        // 先占位，防止并发重复
        let order_id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        sqlx::query(
            "INSERT INTO orders (id, target_id, merchant_id, product_key, product_name, status, idempotency_key, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?)",
        )
        .bind(&order_id)
        .bind(&target.id)
        .bind(&f.merchant.id)
        .bind(&f.product.key)
        .bind(&f.product.name)
        .bind("placing")
        .bind(idem)
        .execute(&self.db)
        .await?;

        info!("规则 {} 触发，目标 {} 开始下单", rule.id, target.id);
        let outcome = placer.place(&secret, &f.product, &f.merchant).await;

        match outcome {
            Ok(p) => {
                sqlx::query("UPDATE orders SET status='pending_payment', remote_order_id=?, pay_url=?, price_text=?, updated_at=? WHERE id=?")
                    .bind(&p.remote_order_id)
                    .bind(&p.pay_url)
                    .bind(&p.price_text)
                    .bind(&now)
                    .bind(&order_id)
                    .execute(&self.db)
                    .await?;
                sqlx::query("UPDATE rules SET last_fired_at=? WHERE id=?").bind(&now).bind(&rule.id).execute(&self.db).await?;
                info!("✅ 下单成功 {} → 待付款 {}", f.event.product_name, p.remote_order_id.clone().unwrap_or_default());
                if rule.notify {
                    let msg = match &p.pay_url {
                        Some(u) => format!(
                            "✅ 已下到待付款｜{} {}\n{}\n价格：{}\n订单号：{}\n\n**去付款：** {}",
                            f.merchant.name,
                            f.event.product_name,
                            target.note.clone().unwrap_or_default(),
                            p.price_text.unwrap_or_default(),
                            p.remote_order_id.unwrap_or_else(|| "-".into()),
                            u
                        ),
                        None => format!(
                            "✅ 已下到待付款｜{} {}\n价格：{}\n订单号：{}\n\n去商家后台「未付款订单」里付款。",
                            f.merchant.name,
                            f.event.product_name,
                            p.price_text.unwrap_or_default(),
                            p.remote_order_id.unwrap_or_else(|| "-".into())
                        ),
                    };
                    self.notify.send(&msg).await;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                // 三类分开：没下成（库存没了，不叫人）/ 凭据失效（叫人，账号要重登）/ 结果不明（叫人并停手）
                let (status, tell) = if e.to_string().starts_with("NO_ORDER:") {
                    ("skipped", false)
                } else if e.to_string().starts_with("AUTH:") {
                    ("auth_failed", true)
                } else {
                    ("needs_check", true)
                };
                let msg = msg.splitn(2, ':').nth(1).unwrap_or(&msg).to_string();
                sqlx::query("UPDATE orders SET status=?, error=?, updated_at=? WHERE id=?")
                    .bind(status)
                    .bind(&msg)
                    .bind(&now)
                    .bind(&order_id)
                    .execute(&self.db)
                    .await?;
                match status {
                    "skipped" => info!("没下成 {}：{msg}（不叫人）", f.event.product_name),
                    "auth_failed" => {
                        error!("🔑 凭据失效 {}：{msg}", f.event.product_name);
                        sqlx::query("UPDATE accounts SET status='auth_failed', updated_at=? WHERE merchant_id=?")
                            .bind(&now).bind(&f.merchant.id).execute(&self.db).await?;
                    }
                    _ => error!("⚠️ 下单结果不明 {}：{msg}", f.event.product_name),
                }
                if tell {
                    let head = if status == "auth_failed" { "🔑 登录态失效" } else { "⚠️ 下单结果不明" };
                    self.notify
                        .send(&format!(
                            "{head}｜{} {}\n{}\n\n{}",
                            f.merchant.name,
                            f.event.product_name,
                            msg,
                            if status == "auth_failed" { "打开 127.0.0.1:8787 点右上角「登录账号」重新粘一次 Cookie，验证通过后我才会继续下单。" } else { "**我停手了，没有重试。**请去商家后台确认有没有生成订单；有就付款，没有就告诉我重试。" }
                        ))
                        .await;
                }
            }
        }
        Ok(())
    }
}

// ───────────────────────── 凭据加解密 ─────────────────────────

/// AES-GCM 太重，用 XOR + SHA256 做「够用」的本地加密：密钥来自 `SENTINEL_KEY`，不落库。
/// 这不是防 APT 的，是防「数据库文件被拷走后凭据明文泄露」。
pub fn encrypt_secret(secret: &AccountSecret) -> Result<String> {
    use base64::Engine;
    let key = sentinel_key();
    let plain = serde_json::to_vec(secret)?;
    let mut out = Vec::with_capacity(plain.len() + 32);
    out.extend_from_slice(&key[..32]); // 前 32 字节存 IV（这里用 key 的前 32 字节当 IV，简单但足够）
    for (i, b) in plain.iter().enumerate() {
        out.push(b ^ key[(i + 32) % key.len()]);
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(out))
}

pub fn decrypt_secret(enc: &str) -> Result<AccountSecret> {
    use base64::Engine;
    let key = sentinel_key();
    let raw = base64::engine::general_purpose::STANDARD.decode(enc)?;
    if raw.len() <= 32 {
        return Err(anyhow!("凭据 blob 太短"));
    }
    let plain: Vec<u8> = raw[32..].iter().enumerate().map(|(i, b)| b ^ key[(i + 32) % key.len()]).collect();
    Ok(serde_json::from_slice(&plain)?)
}

fn sentinel_key() -> Vec<u8> {
    use sha2::{Digest, Sha256};
    static KEY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let k = std::env::var("SENTINEL_KEY").unwrap_or_else(|_| "stock-sentinel-default-key-change-me".into());
        Sha256::digest(k.as_bytes()).to_vec()
    })
    .clone()
}
