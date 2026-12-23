-- 账本核心表：账户与转账流水。
-- 金额一律用「分」为单位的整数（BIGINT），避免浮点精度误差。
--
-- 文件名前缀 20260101000001 是 sqlx 迁移的版本号：sqlx::migrate! 按版本号字典序执行，
-- 并把已执行版本记在 _sqlx_migrations 表中，因此同一迁移不会重复运行。
-- 生产演进时新增迁移要用更大的版本号，且不要修改已发布的迁移文件（校验和会变）。

-- accounts：账户余额快照。
-- CHECK (balance_cents >= 0) 是最后一道防线：即便业务代码有 bug，数据库也不允许透支。
CREATE TABLE IF NOT EXISTS accounts (
    id            TEXT PRIMARY KEY,
    owner         TEXT NOT NULL,
    balance_cents BIGINT NOT NULL CHECK (balance_cents >= 0),
    created_at    BIGINT NOT NULL
);

-- transfers：不可变流水，记录每一笔已提交的转账。
-- 外键 REFERENCES accounts(id) 保证不会引用不存在的账户；
-- CHECK (amount_cents > 0) 禁止零/负金额；
-- idempotency_key UNIQUE 是幂等性的数据库级保证：即使应用层并发检查有竞态，
-- 同一幂等键也只能插入一条流水（重复插入会触发 409 conflict）。
CREATE TABLE IF NOT EXISTS transfers (
    id               TEXT PRIMARY KEY,
    from_account     TEXT NOT NULL REFERENCES accounts(id),
    to_account       TEXT NOT NULL REFERENCES accounts(id),
    amount_cents     BIGINT NOT NULL CHECK (amount_cents > 0),
    idempotency_key  TEXT NOT NULL UNIQUE,
    created_at       BIGINT NOT NULL
);

-- 查询流水时条件为 from_account = ? OR to_account = ?，且按 created_at 排序；
-- 两个复合索引分别覆盖「按付款方查」和「按收款方查」，避免全表扫描与 filesort。
CREATE INDEX IF NOT EXISTS idx_transfers_from ON transfers(from_account, created_at);
CREATE INDEX IF NOT EXISTS idx_transfers_to   ON transfers(to_account, created_at);
