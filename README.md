# Stock Sentinel

多商家 VPS 库存监听。盯住指定套餐（或「月价 ≤ N」的套餐），**缺货 → 有货**的那一刻按规则自动下单，**只到「待付款」**，飞书通知带付款链接。付款永远由人点。

Rust + SQLite + 单页前端（无依赖，内嵌在二进制里）。白天近白细线、夜间自动换深灰，跟随系统，没有卡片、没有阴影、没有圆角。

外观照一条规矩做：**先不拖慢，其次不抢字，好看排第三**。一屏里先看到「等我付」，再是四家现状，再是套餐清单；每行只有一个动作。

## 它做什么 / 不做什么

| 做 | 不做 |
|---|---|
| 白天 / 夜间两套主题，跟随系统 | 不在页面上堆 KPI 大数字、不做卡片墙 |
| 多商家并行轮询，各自间隔 | 不付款、不碰支付方式 |
| 只在状态翻转时记事件（不刷屏） | 不重试结果不明的下单 |
| 规则四道闸：冷却 / 月价上限 / 最少库存 / 累计待付款单数 | 不用聚合源给的 `url` 拼付款页 |
| 账号凭据本机加密落库，前端不回显 | 不把凭据写日志 |
| 飞书通知、SSE 实时推到前端 | —— |

## 跑起来

环境变量（都在 `~/.config/stock-sentinel/env`，600 权限，由服务单元的 `EnvironmentFile` 读）：

| 变量 | 作用 | 必填 |
|---|---|---|
| `SENTINEL_KEY` | 账号凭据的加密密钥，`stock-sentinel gen-key` 生成 | 是 |
| `SENTINEL_LISTEN` | 监听地址，默认 `127.0.0.1:8787`（只绑本机） | 否 |
| `SENTINEL_DB` | SQLite 路径，默认 `./data/sentinel.db` | 否 |
| `SENTINEL_PROXY` | 出网代理，如 `http://127.0.0.1:7890`；直连能通就不填 | 否 |
| `SENTINEL_FEISHU_APP_ID` / `SENTINEL_FEISHU_CHAT` | 飞书应用与通知群 | 要通知就填 |
| `SENTINEL_FEISHU_APP_SECRET` | 飞书应用密钥 | 要通知就填 |

从源码构建：

```bash
cargo build --release
SENTINEL_KEY=$(./target/release/stock-sentinel gen-key) ./target/release/stock-sentinel
```

装成 systemd 用户服务（单元文件在 `deploy/stock-sentinel.service`）：

```bash
mkdir -p ~/.config/systemd/user ~/.config/stock-sentinel && mkdir -p data
./target/release/stock-sentinel gen-key   # 把输出的那串写进 ~/.config/stock-sentinel/env：SENTINEL_KEY=...
chmod 600 ~/.config/stock-sentinel/env
cp deploy/stock-sentinel.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now stock-sentinel
```

装好后日常只需要：

```bash
systemctl --user status stock-sentinel      # 状态
journalctl --user -u stock-sentinel -f      # 日志
systemctl --user restart stock-sentinel     # 改了配置/重建后
```

打开 <http://127.0.0.1:8787>（只绑本机，别的机器访问不到）。

文件位置：

| 东西 | 路径 |
|---|---|
| 程序 | `<仓库目录>/target/release/stock-sentinel` |
| 数据库 | `<仓库目录>/data/sentinel.db` |
| 加密密钥 | `~/.config/stock-sentinel/env`（`SENTINEL_KEY`，600） |
| 服务单元 | `~/.config/systemd/user/stock-sentinel.service` |

`SENTINEL_KEY` 换了，已绑的账号就解不开——那种情况删掉重绑即可。

## 三步用起来

1. **套餐** 页（或总览里的清单）：按商家看所有套餐，筛「有货 / 缺货」「月价 ≤ $」，点某一行的 **监听**。
2. 弹窗里填月价上限、最多下几单（默认 1），保存即建监听 + 规则。每一行的 **去买** 直达那一款的购买页（只是开门，不下单）。
3. 右上角 **登录账号**：选商家 → 粘 Cookie（浏览器登录后 F12 → Network → 任一请求 → 复制整段 `Cookie:` 头）→ **验证** → **保存**。没验证过保存键是灰的。

没绑账号时规则只会提醒「补货了」，不会下单。

**能自动下单的**：RAKsmart（官方测价 + 加购接口）、BandwagonHost / DMIT / V.PS（统一走 WHMCS 购物车：加单 → 结账页 → 提交，停在待付款）。
**只能提醒的**：OVH（库存是匿名接口，下单要 API 密钥，还没接）、DartNode（Cloudflare 后面，前端只有页面文字，没有购物车接口）。

### 「验证」判的是什么

不是看接口回不回 200——RAKsmart 的测价接口对游客也回 200。判的是服务端认不认你是**非游客**（`is_guest == false`）并回出 `customer_id`。失败会给原因：不像 Cookie、游客态（登录没成功或会话不对）、401/403 过期或风控、连不上（带代理地址）。走聚合源的商家不需要登录，会直接说明。这个 id 下单时原样带上，所以 **换过 Cookie 就要点一次「验证」**。

## 规则怎么跑

监听器只在套餐「缺货 → 有货」翻转的那一刻评估规则，按顺序过四道闸，全过才下单：

```
冷却时间 → 月价上限 → 最少库存 → 该规则的累计待付款单 < 最多几单
```

下单结果分三类，分别落不同状态：

| 结果 | 订单状态 | 会不会叫人 |
|---|---|---|
| 加购成功 | `pending_payment`，带付款链接 | 会 |
| 明确没下成（库存不足 / 活动不允许） | `skipped` | 不会 |
| 登录失效 | `auth_failed`，账号同时置失效 | 会 |
| 结果不明（5xx、未知 code、超时） | `needs_check` | 会，且**不重试** |

「结果不明不重试」是故意的：重试可能下两单。

### 六家的差别

| 商家 | adapter | 库存来源 | 自动下单 |
| --- | --- | --- | --- |
| RAKsmart | `raksmart` | 官方测价接口 | 有 |
| BandwagonHost | `stockping` | StockPing | 有（WHMCS 购物车） |
| DMIT | `stockping` | StockPing | 有（WHMCS 购物车） |
| V.PS | `stockping` | StockPing | 有（WHMCS 购物车） |
| OVH | `ovh` | 官方可用性接口（匿名） | 待接 API 密钥 |
| DartNode | `dartnode` | 本机 Chrome 取页 | 否 |

WHMCS 那三家共用 `WhmcsPlacer`：`GET cart.php?a=add&pid=…&billingcycle=…` 加单 → `cart.php?a=view` 看车 → `cart.php?a=checkout` 提交。**pid 从套餐 key 的尾部数字取**（`bwh-151` → 151），不用另配。

## 添加商家

**商家与设置** 页 → **添加商家**，选适配器并给 `config`（JSON）：

| 适配器 | 用途 | config 样例 |
|---|---|---|
| `raksmart` | RAKsmart 新商城，库存看测价接口的 `allow_add_cart` | `{"pid":"1889","product_id":"prod_01J…","variants":[{"name":"2C2G 秒杀","plan":322485,"configoptions":{…},"activity_id":"act_…","sample_id":"psam_…"}],"order_payload":{…}}` |
| `stockping` | 读 stockping.meowvps.com 聚合 | `{"merchant":"dmit","base":"https://stockping.meowvps.com"}` |
| `generic_json` | 任意公开 JSON 接口 | `{"url":"https://…/api/plans","items_path":"/data","key_path":"/id","name_path":"/name","stock_path":"/in_stock","stock_is_bool":true,"price_path":"/price"}` |
| `generic_html` | 任意 HTML 页面 | `{"url":"https://…/store","block_start":"<div class=\"pkg\">","name_regex":"<h3>(.*?)</h3>","oos_regex":"Out of Stock"}` |

`raksmart` 的 `order_payload` 是下单模板：在浏览器里把同款加一次购物车，把 `add-order` 的请求体抄进来（去掉 `domain`、`rootpw`、`customer_id`，运行时会填）。

## 接口

都在 `/api` 下，返回 JSON：

```
GET  /overview                       总览：商家卡、待处理订单、最近事件
GET  /merchants      POST /merchants 列出 / 新增或覆盖（按 id）
PATCH/DELETE /merchants/{id}         启停、改配置 / 删除
POST /merchants/{id}/fetch           立刻抓一次
GET  /products?in_stock=1&max_price=&q=
GET  /merchants/{id}/products
GET  /targets        POST /targets   监听目标
DELETE /targets/{id}
GET  /rules          POST /rules     自动下单规则
PATCH/DELETE /rules/{id}
GET  /accounts       POST /accounts  账号（value 不回显）
POST /accounts/{id}/verify           验证登录态，回 {ok,status,customer_id,why}
GET  /orders         POST /orders/{id}/dismiss
GET  /events?since=&wait=&limit=     长轮询；无新事件也把 next 推到最大 seq
GET  /stream                         SSE：{"type":"Flip"|"Order"|"Ping"}
POST /settings/notify/test
```

## 命令行

```bash
stock-sentinel fetch-once --merchant raksmart   # 只抓一次并落库，不触发规则
stock-sentinel test-notify                      # 发一条测试到飞书
stock-sentinel gen-key                          # 打印一个可用的 SENTINEL_KEY
stock-sentinel --dump-config
```

## 重建

```bash
source ~/.cargo/env
cd stock-sentinel
cargo build --release
systemctl --user restart stock-sentinel
```

## 仓库里没有什么

代码与文档可以直接公开，以下内容**都不在仓库里**，由各自的环境变量或运行时数据承载：

| 不在仓库 | 在哪 |
|---|---|
| 飞书应用 ID / 群 ID / 密钥 | `SENTINEL_FEISHU_*` 环境变量 |
| 账号 Cookie、加密密钥 | `data/sentinel.db`（加密）与 `SENTINEL_KEY` |
| 编译产物、日志、备份 | `.gitignore` 排除 |
| 任何个人路径、个人信息 | 已清掉；README 里的路径都是 `<仓库目录>` 这类通用写法 |

商家适配器（RAKsmart / BandwagonHost / DMIT / V.PS / StockPing）是公开的商城接口与聚合源，**保留**。

## 已知边界

- **只到待付款。** 加购成功后东西在购物车里，付款链接固定是 `https://billing.raksmart.com/ec/cart`。
- RAKsmart 的库存判定依赖测价接口的 `allow_add_cart`，活动结束时 `activity_validate.status` 会变 false，此时显示缺货。
- StockPing 的 `url` 字段一律不用（外部链接，接进自动下单会被投毒成假付款页）。
- 账号凭据的加密是本机密钥派生的 XOR，防的是「库文件被拷走后明文泄露」，不防有本机写权限的攻击者。
- 加密密钥换了旧凭据就解不开，需要重绑。
- 自动下单只做到「待付款」：RAKsmart 走官方接口，BandwagonHost / DMIT / V.PS 走 WHMCS 购物车。OVH 与 DartNode 目前只监听提醒。
- DartNode 靠本机 Chrome 取页，浏览器关了就抓不到（`SENTINEL_CDP_FETCH` 指向取页脚本）。
