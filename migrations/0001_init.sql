-- 商家：一家一行。config 是适配器私有配置（JSON）。
CREATE TABLE IF NOT EXISTS merchants (
  id              TEXT PRIMARY KEY,
  name            TEXT NOT NULL,
  adapter         TEXT NOT NULL,
  config          TEXT NOT NULL DEFAULT '{}',
  poll_interval_s INTEGER NOT NULL DEFAULT 5,
  enabled         INTEGER NOT NULL DEFAULT 1,
  base_url        TEXT,
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL
);

-- 套餐：这家现在有什么。主键 (merchant_id, key)。
CREATE TABLE IF NOT EXISTS products (
  merchant_id           TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
  key                   TEXT NOT NULL,
  name                  TEXT NOT NULL,
  line                  TEXT,
  status                TEXT NOT NULL,
  stock_qty             INTEGER,
  spec_json             TEXT NOT NULL DEFAULT '{}',
  price_json            TEXT NOT NULL DEFAULT '{}',
  url                   TEXT,
  extra_json            TEXT NOT NULL DEFAULT '{}',
  first_seen_at         TEXT NOT NULL,
  last_seen_in_stock_at TEXT,
  last_checked_at       TEXT NOT NULL,
  in_stock_since        TEXT,
  PRIMARY KEY (merchant_id, key)
);
CREATE INDEX IF NOT EXISTS idx_products_status ON products(status);
CREATE INDEX IF NOT EXISTS idx_products_price ON products(price_json);

-- 目标：我要盯哪几个。
CREATE TABLE IF NOT EXISTS targets (
  id          TEXT PRIMARY KEY,
  merchant_id TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
  product_key TEXT NOT NULL,
  note        TEXT,
  enabled     INTEGER NOT NULL DEFAULT 1,
  created_at  TEXT NOT NULL,
  UNIQUE (merchant_id, product_key)
);

-- 账号：加密凭据。
CREATE TABLE IF NOT EXISTS accounts (
  id          TEXT PRIMARY KEY,
  merchant_id TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
  label       TEXT NOT NULL,
  secret_enc  TEXT NOT NULL,
  username    TEXT,
  verified_at TEXT,
  status      TEXT NOT NULL DEFAULT 'unverified',
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_accounts_merchant ON accounts(merchant_id);

-- 规则：满足什么条件就下单。
CREATE TABLE IF NOT EXISTS rules (
  id            TEXT PRIMARY KEY,
  target_id     TEXT NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
  enabled       INTEGER NOT NULL DEFAULT 1,
  max_price_usd REAL,
  min_stock     INTEGER NOT NULL DEFAULT 1,
  notify        INTEGER NOT NULL DEFAULT 1,
  max_orders    INTEGER NOT NULL DEFAULT 1,
  cooldown_s    INTEGER NOT NULL DEFAULT 300,
  created_at    TEXT NOT NULL,
  last_fired_at TEXT
);

-- 事件：状态翻转历史。seq 单调递增。
CREATE TABLE IF NOT EXISTS events (
  seq              INTEGER PRIMARY KEY AUTOINCREMENT,
  ts               TEXT NOT NULL,
  kind             TEXT NOT NULL,
  merchant_id      TEXT NOT NULL,
  product_key      TEXT NOT NULL,
  product_name     TEXT NOT NULL,
  in_stock_seconds INTEGER,
  detail           TEXT
);
CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts DESC);
CREATE INDEX IF NOT EXISTS idx_events_kind ON events(kind);

-- 订单：下到待付款。
CREATE TABLE IF NOT EXISTS orders (
  id              TEXT PRIMARY KEY,
  target_id       TEXT NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
  merchant_id     TEXT NOT NULL,
  product_key     TEXT NOT NULL,
  product_name    TEXT NOT NULL,
  status          TEXT NOT NULL,
  remote_order_id TEXT,
  pay_url         TEXT,
  price_text      TEXT,
  idempotency_key TEXT NOT NULL UNIQUE,
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL,
  error           TEXT
);
CREATE INDEX IF NOT EXISTS idx_orders_status ON orders(status);

-- 抓取日志：每家每次抓取的成功/失败/耗时，用于前端显示健康度。
CREATE TABLE IF NOT EXISTS poll_log (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  ts         TEXT NOT NULL,
  merchant_id TEXT NOT NULL,
  ok         INTEGER NOT NULL,
  latency_ms INTEGER,
  products   INTEGER,
  error      TEXT
);
CREATE INDEX IF NOT EXISTS idx_poll_log_ts ON poll_log(ts DESC);
