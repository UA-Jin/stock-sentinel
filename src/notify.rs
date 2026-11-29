//! 飞书通知：直发，不经主对话。
//!
//! 凭据只从环境变量读（`SENTINEL_FEISHU_APP_ID` / `SENTINEL_FEISHU_CHAT` / `SENTINEL_FEISHU_APP_SECRET`）。
//! 凭据只从环境变量或 `SENTINEL_FEISHU_SECRET_FILE` 指定的文件里读。
//! （DeepSeek Harness 的凭据文件格式；不用它就只读环境变量）。拿不到就退化为只打日志。

use anyhow::{anyhow, Context, Result};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

#[derive(Clone)]
pub struct Notifier {
    inner: Arc<Mutex<Inner>>,
    client: reqwest::Client,
    proxy: Option<String>,
    /// 构造时冻结的「是否已配置」：纯读，不在 async 线程上加锁。
    configured: bool,
}

struct Inner {
    app_id: String,
    app_secret: String,
    chat_id: String,
    /// 缓存的 tenant_access_token 与过期时刻。
    token: Option<(String, std::time::Instant)>,
}

/// 页面上可改的通知设置：字段缺省表示沿用环境变量里的值。
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct NotifyCfg {
    pub app_id: Option<String>,
    pub chat_id: Option<String>,
    pub app_secret: Option<String>,
}

impl Notifier {
    /// 从环境变量（或密钥文件）取凭据。
    pub fn new(proxy: Option<String>) -> Self {
        let (app_id, app_secret, chat_id) = load_feishu();
        let configured = app_id.is_some() && app_secret.is_some() && chat_id.is_some();
        Self {
            inner: Arc::new(Mutex::new(Inner {
                app_id: app_id.unwrap_or_default(),
                app_secret: app_secret.unwrap_or_default(),
                chat_id: chat_id.unwrap_or_default(),
                token: None,
            })),
            client: reqwest::Client::new(),
            proxy,
            configured,
        }
    }

    fn client(&self) -> reqwest::Client {
        let mut b = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15));
        if let Some(p) = &self.proxy {
            if let Ok(px) = reqwest::Proxy::all(p) {
                b = b.proxy(px);
            }
        }
        b.build().unwrap_or_else(|_| self.client.clone())
    }

    /// 是否配好。读当前 inner —— 页面改过设置之后这里要跟着变。
    pub fn configured(&self) -> bool {
        match self.inner.try_lock() {
            Ok(g) => !g.app_id.is_empty() && !g.app_secret.is_empty() && !g.chat_id.is_empty(),
            Err(_) => self.configured,
        }
    }

    /// 页面改了通知设置就调这个；字段留空表示沿用原值。
    pub async fn apply(&self, cfg: &NotifyCfg) {
        let mut g = self.inner.lock().await;
        if let Some(v) = cfg.app_id.as_deref().filter(|v| !v.is_empty()) {
            g.app_id = v.to_string();
        }
        if let Some(v) = cfg.chat_id.as_deref().filter(|v| !v.is_empty()) {
            g.chat_id = v.to_string();
        }
        if let Some(v) = cfg.app_secret.as_deref().filter(|v| !v.is_empty()) {
            g.app_secret = v.to_string();
            g.token = None;
        }
    }

    async fn token(&self) -> Result<String> {
        let mut g = self.inner.lock().await;
        if let Some((t, exp)) = &g.token {
            if *exp > std::time::Instant::now() + std::time::Duration::from_secs(60) {
                return Ok(t.clone());
            }
        }
        let url = "https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal";
        let r = self
            .client()
            .post(url)
            .json(&json!({"app_id": g.app_id, "app_secret": g.app_secret}))
            .send()
            .await
            .context("请求飞书 token 失败")?;
        let v: serde_json::Value = r.json().await.context("飞书 token 响应不是 JSON")?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(anyhow!("飞书取 token 失败 code={code} msg={}", v.get("msg").and_then(|m| m.as_str()).unwrap_or("")));
        }
        let t = v.get("tenant_access_token").and_then(|t| t.as_str()).ok_or_else(|| anyhow!("响应里没 token"))?.to_string();
        let expire = v.get("expire").and_then(|e| e.as_i64()).unwrap_or(7200);
        g.token = Some((t.clone(), std::time::Instant::now() + std::time::Duration::from_secs(expire as u64)));
        Ok(t)
    }

    /// 发文本。失败只打日志，不向上抛——通知挂了不该影响下单。
    pub async fn send(&self, text: &str) {
        if !self.configured() {
            warn!("飞书未配置，通知只打日志：{text}");
            return;
        }
        let chat_id = self.inner.lock().await.chat_id.clone();
        match self.try_send(&chat_id, text).await {
            Ok(()) => info!("飞书已发：{}", text.lines().next().unwrap_or("")),
            Err(e) => warn!("飞书发送失败：{e:#}｜{text}"),
        }
    }

    async fn try_send(&self, chat_id: &str, text: &str) -> Result<()> {
        let token = self.token().await?;
        let url = format!("https://open.feishu.cn/open-apis/im/v1/messages?receive_id_type=chat_id");
        let body = json!({
            "receive_id": chat_id,
            "msg_type": "text",
            "content": json!({"text": text}).to_string(),
        });
        let r = self.client().post(url).bearer_auth(token).json(&body).send().await.context("请求发消息失败")?;
        let v: serde_json::Value = r.json().await.context("发消息响应不是 JSON")?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(anyhow!("飞书发消息 code={code} msg={}", v.get("msg").and_then(|m| m.as_str()).unwrap_or("")));
        }
        Ok(())
    }

    /// 测试连通性，给「设置」页用。
    pub async fn ping(&self) -> Result<String> {
        let chat_id = self.inner.lock().await.chat_id.clone();
        self.try_send(&chat_id, "🔔 Stock Sentinel 通知测试").await?;
        Ok("已发送测试消息".into())
    }
}

/// 读飞书凭据：**只从环境变量**（`SENTINEL_FEISHU_APP_ID` / `_APP_SECRET` / `_CHAT`），
/// 或用 `SENTINEL_FEISHU_SECRET_FILE` 指一个只放密钥的文件。
/// 仓库里不留任何默认应用与群 ID。
fn load_feishu() -> (Option<String>, Option<String>, Option<String>) {
    let app_id = std::env::var("SENTINEL_FEISHU_APP_ID").ok();
    let chat_id = std::env::var("SENTINEL_FEISHU_CHAT").ok();
    let secret = std::env::var("SENTINEL_FEISHU_APP_SECRET").ok().or_else(|| {
        let path = std::env::var("SENTINEL_FEISHU_SECRET_FILE").ok()?;
        std::fs::read_to_string(path).ok().map(|t| t.trim().to_string())
    });
    // 空串视为没配（env 里设了但为空的情况）
    (app_id, secret.filter(|v| !v.is_empty()), chat_id)
}
