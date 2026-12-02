// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
// Copyright (c) 2026 zongge —— 非商业使用免费；商业使用（含商业培训）须事先书面授权，见仓库根目录 LICENSE。


//! 输出格式化：把 `f64` 渲染成人眼友好的字符串。
//!
//! 直接 `println!("{}", 0.1 + 0.2)` 会打印 `0.30000000000000004`，
//! 这里做一次「紧凑化」：整数不带小数点、小数最多 10 位、极大极小值走科学计数法。

/// 把浮点数格式化为紧凑、可读的字符串。
///
/// # 例子
///
/// ```
/// use calc::format_number;
///
/// assert_eq!(format_number(3.0), "3");
/// assert_eq!(format_number(0.5), "0.5");
/// assert_eq!(format_number(-0.0), "0");
/// ```
#[must_use]
pub fn format_number(value: f64) -> String {
    // NaN = Not a Number（非数值），是 IEEE 754 浮点数标准中定义的一种特殊值
    // NaN ≠ NaN：这是 IEEE 754 的规定，任何 NaN 与自身比较都不相等
    // f64 没有实现 Eq 和 Ord，只实现了 PartialEq 和 PartialOrd，正是因为 NaN 破坏了全序关系。
    // 这也是为什么 f64 不能直接用作 HashMap 的 key 或放进 BTreeMap，需要额外包装。
    // 判断用 is_nan()，不要用 ==/!=。
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    // -0.0 与 0.0 都显示成 0
    if value == 0.0 {
        return "0".to_string();
    }

    // 这是 Rust format! 宏（以及整个 std::fmt 格式化系统）内置支持的格式说明符
    let abs = value.abs();
    if !(1e-9..1e15).contains(&abs) {
        // {value:.6e} 表示科学计数法，保留 6 位小数，例如 1.234567e+16、3.000000e-10
        // .6：表示精度（precision
        // e：是格式类型（type），表示科学计数法
        return format!("{value:.6e}");
    }
    // value.fract() 返回小数部分（value - value.trunc()），例如 3.0.fract() == 0.0，3.7.fract() == 0.7
    if value.fract() == 0.0 {
        // 如果小数部分为 0（说明它在浮点意义上是个"整数值"，如 42.0），
        // 就格式化为不带小数点、保留 0 位小数：format!("{value:.0}") 会把 42.0 输出成 "42"
        // 没有指定类型（如 e 或 f），默认走 Display trait 的浮点格式化逻辑。
        // 结合精度 .0，它会把浮点数格式化成不带小数点的整数字符串（例如把 42.0 输出为 "42"）。
        return format!("{value:.0}");
    }

    // 用 Display 格式化，精度 .10 表示小数点后保留 10 位。
    // 例如 value = 3.14 → text = "3.1400000000"
    let text = format!("{value:.10}");
    // trim_end_matches('0')：从末尾删掉所有连续的 '0'
    // "3.1400000000" → "3.14"
    // 再 .trim_end_matches('.')：从末尾删掉 .（如果存在）
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    // 如果去掉后变成空字符串，就返回原始的 text；否则返回 trimmed 的 String 副本
    if trimmed.is_empty() {
        text
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_have_no_decimal_point() {
        assert_eq!(format_number(3.0), "3");
        assert_eq!(format_number(-42.0), "-42");
    }

    #[test]
    fn negative_zero_is_normalized() {
        assert_eq!(format_number(-0.0), "0");
    }

    #[test]
    fn decimals_are_trimmed() {
        assert_eq!(format_number(0.5), "0.5");
        assert_eq!(format_number(1.25), "1.25");
        assert_eq!(format_number(1.0 / 3.0), "0.3333333333");
    }

    #[test]
    fn floating_point_noise_is_hidden() {
        assert_eq!(format_number(0.1 + 0.2), "0.3");
    }

    #[test]
    fn very_large_and_small_use_scientific_notation() {
        assert_eq!(format_number(1e20), "1.000000e20");
        assert!(format_number(1e-12).contains("e-12"));
    }

    #[test]
    fn special_values() {
        assert_eq!(format_number(f64::NAN), "NaN");
        assert_eq!(format_number(f64::INFINITY), "inf");
        assert_eq!(format_number(f64::NEG_INFINITY), "-inf");
    }
}
