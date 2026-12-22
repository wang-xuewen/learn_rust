//! `KEYS` 命令使用的通配符匹配：`*` 匹配任意字符序列，`?` 匹配单个字符。
//!
//! 采用「双指针 + 回溯星号位置」的迭代实现，最坏时间复杂度 O(m·n)，
//! 不使用递归，避免长模式导致栈溢出；按 `char` 遍历，正确处理 UTF-8 多字节字符。

/// 判断 `text` 是否匹配 `pattern`。
///
/// 算法（经典双指针 + 回溯星号）：
/// - `pi` / `ti` 分别是模式与文本当前位置；
/// - 遇到 `*`，记下它的位置 `star` 和当时文本位置 `star_ti`，先假设它匹配空串；
/// - 后续一旦失配，就回溯让这个 `*` 多吞一个文本字符，再重试。
///
/// 用 `Vec<char>` 而不是 `as_bytes()`：按 Unicode 字符匹配，`?` 不会把
/// 一个多字节汉字拆成半截。返回 `Option` 的 `p.get(pi)` 避免下标越界 panic。
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    // star = 最近一个 '*' 在 pattern 中的下标；star_ti = 回溯时文本应从哪里重新开始。
    let mut star: Option<usize> = None;
    let mut star_ti = 0usize;

    // 主循环由文本驱动：文本每个字符都必须被匹配掉。
    while ti < t.len() {
        match p.get(pi) {
            // 情况 1：模式字符是 '?'（匹配任意单字符）或与文本字符字面相等 → 双指针前进。
            Some(&ch) if ch == '?' || ch == t[ti] => {
                pi += 1;
                ti += 1;
            }
            // 情况 2：遇到 '*' → 记住回溯点，先让它匹配 0 个字符（pi 前进、ti 不动）。
            Some(&'*') => {
                star = Some(pi);
                pi += 1;
                star_ti = ti;
            }
            // 情况 3：失配。若之前出现过 '*'，回溯让它多吞一个字符再试；否则彻底失败。
            _ => {
                if let Some(s) = star {
                    // 回溯：让上一次的 `*` 多吞一个字符。
                    pi = s + 1;
                    star_ti += 1;
                    ti = star_ti;
                } else {
                    return false;
                }
            }
        }
    }

    // 文本已耗尽，模式剩余部分必须全是 '*'（它们可匹配空串）才算完全匹配。
    p.get(pi..)
        .is_some_and(|rest| rest.iter().all(|&ch| ch == '*'))
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn matches_wildcards_and_utf8() {
        assert!(glob_match("user:*", "user:42"));
        assert!(glob_match("user:*", "user:"));
        assert!(glob_match("a?c", "abc"));
        assert!(glob_match("*", ""));
        assert!(glob_match("**", "anything"));
        assert!(glob_match("中文*", "中文键"));
        assert!(!glob_match("user:?", "user:42"));
        assert!(!glob_match("a*b*c*d", "axxxb"));
    }
}
