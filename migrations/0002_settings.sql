-- 可在页面上修改的设置（覆盖环境变量里的同名项；没写的沿用 env）
CREATE TABLE IF NOT EXISTS settings (
    k          TEXT PRIMARY KEY,
    v          TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL
);
