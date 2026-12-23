//! 属性测试（proptest）：不枚举样例，而是让框架生成成百上千组输入验证**不变量**。
//!
//! 与普通单元测试互补：单元测试验证「某个具体例子」，属性测试验证
//! 「对所有满足条件的输入，某条性质都成立」，特别擅长发现边界/编码漏洞。
//!
//! ## `proptest!` 宏怎么用
//!
//! - 每个函数参数后的 `in ...` 是**策略（Strategy）**，描述输入的生成范围：
//!   `"[A-Za-z0-9_-]{1,64}"` 是正则风格字符串，`i64::MIN..=0` 是数值范围；
//! - 断言用 `prop_assert!` / `prop_assert_eq!`，失败时 proptest 会自动**收缩（shrink）**
//!   输入，给出一个最小的反例（例如把 100 字符缩到刚好 65 字符），便于定位 bug；
//! - 默认每个属性跑 256 组用例，可用 `PROPTEST_CASES` 环境变量调整。

// 这里的 DTO 只含 String/i64，serde 序列化不可能失败；
// 局部放开 expect 让属性测试保持简洁，失败时也能给出明确信息。
#![allow(clippy::expect_used)]

use ledger::model::{is_valid_id, CreateAccountRequest, Transfer, TransferRequest};
use proptest::prelude::*;

proptest! {
    /// 1..=64 个可见 ASCII 字符一定通过 id 校验（正向性质）。
    #[test]
    fn id_validator_accepts_visible_ascii(id in "[A-Za-z0-9_-]{1,64}") {
        prop_assert!(is_valid_id(&id));
    }

    /// 超过 64 字符一定被拒绝（长度上界）。
    #[test]
    fn id_validator_rejects_overlong(id in "[A-Za-z0-9]{65,100}") {
        prop_assert!(!is_valid_id(&id));
    }

    /// 含空白字符一定被拒绝：用前后缀策略拼出「任意位置含空格」的输入。
    #[test]
    fn id_validator_rejects_whitespace(prefix in "[A-Za-z]{0,10}", suffix in "[A-Za-z]{0,10}") {
        let id = format!("{prefix} {suffix}");
        prop_assert!(!is_valid_id(&id));
    }

    /// 非正金额无论其它字段如何都校验失败。
    /// 注意 `amount in i64::MIN..=0` 会把 i64 下界也纳入，验证不会溢出/漏判。
    #[test]
    fn transfer_rejects_nonpositive_amount(
        amount in i64::MIN..=0,
        from in "[a-z]{1,16}",
        to in "[a-z]{1,16}",
        key in "[a-z0-9]{1,16}",
    ) {
        let req = TransferRequest {
            from_account: from,
            to_account: to,
            amount_cents: amount,
            idempotency_key: key,
        };
        prop_assert!(req.validate().is_err());
    }

    /// 同一账户互转总是校验失败（与金额无关）。
    #[test]
    fn transfer_rejects_self_transfer(
        account in "[a-z]{1,16}",
        amount in 1i64..=1_000_000,
        key in "[a-z0-9]{1,16}",
    ) {
        let req = TransferRequest {
            from_account: account.clone(),
            to_account: account,
            amount_cents: amount,
            idempotency_key: key,
        };
        prop_assert!(req.validate().is_err());
    }

    /// 负数初始余额总是校验失败。
    #[test]
    fn account_rejects_negative_balance(
        id in "[a-z]{1,16}",
        owner in "[A-Za-z ]{1,16}",
        initial in i64::MIN..=-1,
    ) {
        let req = CreateAccountRequest { id, owner, initial_cents: initial };
        prop_assert!(req.validate().is_err());
    }

    /// 合法 DTO 的 JSON 往返必须逐字段相等（serde 派生正确性）。
    #[test]
    fn account_json_roundtrip(
        id in "[a-z0-9]{1,16}",
        owner in "[A-Za-z ]{1,16}",
        initial in 0i64..=1_000_000_000,
    ) {
        let original = CreateAccountRequest {
            id: id.clone(),
            owner: owner.clone(),
            initial_cents: initial,
        };
        let json = serde_json::to_string(&original).expect("序列化合法 DTO 不应失败");
        let back: CreateAccountRequest = serde_json::from_str(&json).expect("反序列化应成功");
        prop_assert_eq!(back.id, id);
        prop_assert_eq!(back.owner, owner);
        prop_assert_eq!(back.initial_cents, initial);
    }

    /// 请求与由它生成的转账记录，幂等匹配必须为真（自反性）。
    #[test]
    fn transfer_matches_its_own_record(
        from in "[a-z]{1,16}",
        to in "[a-z]{1,16}",
        amount in 1i64..=1_000_000,
        key in "[a-z0-9]{1,16}",
    ) {
        let req = TransferRequest {
            from_account: from.clone(),
            to_account: to.clone(),
            amount_cents: amount,
            idempotency_key: key.clone(),
        };
        let record = Transfer {
            id: "uuid".to_owned(),
            from_account: from,
            to_account: to,
            amount_cents: amount,
            idempotency_key: key,
            created_at: 0,
        };
        prop_assert!(req.matches(&record));
    }
}
