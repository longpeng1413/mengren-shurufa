//! 语音文本基础规整：口语顺滑、标点归一化与多点版本号 ITN。

use super::is_meaningful_voice_text;

/// 清理真正位于句首或停顿标点后、且紧跟停顿分隔符的独立口头禅（如「嗯，」「那个，」「就是说，」）：
/// - 绝不吞掉正常句末标点（`。`/`？`/`！`）留下悬空标点；
/// - 绝不吞掉问号；
/// - 绝不把单句回答（`嗯。`/`啊？`）删成空串；
/// - 对指示代词「那个」仅在后面跟逗号/顿号时剥离，不因中英空格误删「那个 Docker」「那个 AI」。
pub(crate) fn strip_colloquial_fillers(text: &str) -> String {
    const FILLERS: [(&str, bool); 6] = [
        ("就是说", true),
        ("然后呢", true),
        ("那个", false),
        ("嗯", true),
        ("啊", true),
        ("呃", true),
    ];
    const COMMA_PAUSES: [&str; 3] = ["，", "、", ","];
    const ALL_PAUSES: [&str; 4] = ["，", "、", ",", " "];

    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut at_boundary = true;

    while i < text.len() {
        if at_boundary {
            let rest = &text[i..];
            let mut stripped = None;
            for &(filler, allow_space) in &FILLERS {
                if let Some(after_filler) = rest.strip_prefix(filler) {
                    let pauses: &[&str] = if allow_space {
                        &ALL_PAUSES
                    } else {
                        &COMMA_PAUSES
                    };
                    if let Some(pause) = pauses.iter().find(|p| after_filler.starts_with(*p)) {
                        let tail = after_filler[pause.len()..].trim_start();
                        if tail.chars().next().is_some_and(|c| !is_clause_punct(c)) {
                            stripped = Some(filler.len() + pause.len());
                            break;
                        }
                    }
                }
            }
            if let Some(advance) = stripped {
                i += advance;
                continue;
            }
        }
        let Some(ch) = text.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
        at_boundary = matches!(
            ch,
            '，' | '、' | '。' | '！' | '？' | '；' | ',' | '!' | '?' | ';' | '\n'
        );
    }

    if is_meaningful_voice_text(text) && !is_meaningful_voice_text(&out) {
        return text.to_owned();
    }
    out
}

/// 标点归一化：
/// - 清理连续重复/冲突标点（`。。`/`，，`/`？？`/`！！`/`。，`/`，。` 等）；
/// - 清理句首孤立标点（开头的 `，`、`。`、`、`、`,`，并顺手去掉紧随其后的多余前导空格）；
/// - 严格保留省略号（`……`/`...` 及其后标点如 `...?`/`...!`/`...？`/`..., `）、双点（`../src`/`1..10`）、
///   破折号（`——`）、小数点/版本号（`0.6.9`）以及英文缩写后逗号（`etc., `）。
pub(crate) fn normalize_punctuation(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut merged: Vec<char> = Vec::with_capacity(n);
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if ch == '…' || ch == '—' {
            merged.push(ch);
            i += 1;
            continue;
        }
        if ch == '.' {
            let mut end = i;
            while end < n && chars[end] == '.' {
                end += 1;
            }
            // 保留 `..`（路径/范围如 `../src`、`1..10`）与 `...`（英文省略号）
            if end - i >= 2 {
                merged.extend_from_slice(&chars[i..end]);
                i = end;
                continue;
            }
            let left_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let right_digit = i + 1 < n && chars[i + 1].is_ascii_digit();
            if left_digit && right_digit {
                merged.push('.');
                i += 1;
                continue;
            }
        }

        // 若前部已以 `..` / `...` 结尾，绝不把紧随其后的 `?`/`!`/`？`/`,` 等标点合并吃掉前一个点号
        let after_dot_run =
            merged.len() >= 2 && merged[merged.len() - 1] == '.' && merged[merged.len() - 2] == '.';
        // 保护英文缩写点后紧跟逗号（如 `etc., ` / `e.g., `）
        let after_abbrev_comma = ch == ','
            && merged.len() >= 2
            && merged[merged.len() - 1] == '.'
            && merged[merged.len() - 2].is_ascii_alphabetic();

        if !after_dot_run
            && !after_abbrev_comma
            && is_mergeable_punct(ch)
            && let Some(&prev) = merged.last()
            && is_mergeable_punct(prev)
            && let Some(combined) = merge_punct_pair(prev, ch)
        {
            if let Some(last) = merged.last_mut() {
                *last = combined;
            }
            i += 1;
            continue;
        }
        merged.push(ch);
        i += 1;
    }

    let mut start = 0;
    while start < merged.len() && is_leading_orphan_punct(merged[start]) {
        start += 1;
    }
    if start > 0 {
        while start < merged.len() && merged[start].is_whitespace() {
            start += 1;
        }
    }
    merged[start..].iter().collect()
}

fn is_clause_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '、' | '。' | '！' | '？' | '；' | ',' | '.' | '!' | '?' | ';'
    )
}

fn is_mergeable_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '、' | ',' | '。' | '？' | '！' | '；' | '.' | '?' | '!' | ';'
    )
}

fn is_leading_orphan_punct(c: char) -> bool {
    matches!(c, '，' | '。' | '、' | ',')
}

fn punct_strength(c: char) -> u8 {
    match c {
        '？' | '?' | '！' | '!' => 3,
        '。' | '.' | '；' | ';' => 2,
        '，' | '、' | ',' => 1,
        _ => 0,
    }
}

fn merge_punct_pair(prev: char, next: char) -> Option<char> {
    if prev == next {
        return Some(prev);
    }
    let sp = punct_strength(prev);
    let sn = punct_strength(next);
    if sp == 3 && sn == 3 {
        let same_kind = matches!(
            (prev, next),
            ('？', '?') | ('?', '？') | ('！', '!') | ('!', '！')
        );
        return same_kind.then_some(prev);
    }
    if sp > sn {
        Some(prev)
    } else if sn > sp {
        Some(next)
    } else {
        Some(prev)
    }
}

/// 规整至少包含两个「点」的中文版本号（例如「零点六点二」->「0.6.2」），不影响「三点半」「一点都不」等日常用语。
pub(crate) fn normalize_dotted_versions(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        if let Some((ver, next_i)) = parse_dotted_version(&chars, i) {
            out.push_str(&ver);
            i = next_i;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn parse_dotted_version(chars: &[char], start: usize) -> Option<(String, usize)> {
    let (first, mut pos) = parse_cn_segment(chars, start)?;
    let mut parts = vec![first];
    while pos < chars.len() && chars[pos] == '点' {
        let Some((seg, next)) = parse_cn_segment(chars, pos + 1) else {
            break;
        };
        parts.push(seg);
        pos = next;
    }
    if parts.len() >= 3 && chars.get(pos) != Some(&'点') {
        Some((parts.join("."), pos))
    } else {
        None
    }
}

fn parse_cn_segment(chars: &[char], start: usize) -> Option<(String, usize)> {
    if start >= chars.len() {
        return None;
    }
    let digit = |c: char| -> Option<u32> {
        match c {
            '零' | '〇' => Some(0),
            '一' => Some(1),
            '二' => Some(2),
            '三' => Some(3),
            '四' => Some(4),
            '五' => Some(5),
            '六' => Some(6),
            '七' => Some(7),
            '八' => Some(8),
            '九' => Some(9),
            _ => None,
        }
    };
    if chars[start] == '十' {
        if start + 1 < chars.len()
            && let Some(ones) = digit(chars[start + 1])
            && ones > 0
        {
            return Some(((10 + ones).to_string(), start + 2));
        }
        return Some(("10".to_owned(), start + 1));
    }
    if let Some(d1) = digit(chars[start]) {
        if d1 > 0 && start + 1 < chars.len() && chars[start + 1] == '十' {
            if start + 2 < chars.len()
                && let Some(d2) = digit(chars[start + 2])
                && d2 > 0
            {
                return Some(((d1 * 10 + d2).to_string(), start + 3));
            }
            return Some(((d1 * 10).to_string(), start + 2));
        }
        // `0` 单独成段，绝不把「一点零点零一直」拼成 `01`
        if d1 == 0 {
            return Some(("0".to_owned(), start + 1));
        }
        // 支持逐位念出的两位及以上小写版本段（如「零点六点一零」->「0.6.10」），
        // 严禁吞噬后续固定词中的「一」（如「一直」「一下」「一般」「一天」）
        let mut end = start + 1;
        let mut buf = d1.to_string();
        while end < chars.len() && end - start < 4 {
            let Some(next_d) = digit(chars[end]) else {
                break;
            };
            if chars[end] == '一' && chars.get(end + 1).is_some_and(|&c| is_yi_phrase_follow(c)) {
                break;
            }
            buf.push(char::from(b'0' + next_d as u8));
            end += 1;
        }
        return Some((buf, end));
    }
    None
}

fn is_yi_phrase_follow(c: char) -> bool {
    matches!(
        c,
        '直' | '下'
            | '般'
            | '起'
            | '天'
            | '年'
            | '个'
            | '点'
            | '步'
            | '次'
            | '切'
            | '致'
            | '共'
            | '旦'
            | '边'
            | '面'
            | '会'
            | '些'
            | '样'
            | '定'
            | '块'
            | '同'
            | '路'
            | '秒'
            | '分'
            | '小'
            | '百'
            | '千'
            | '万'
            | '亿'
    )
}

#[cfg(test)]
mod tests {
    use super::{normalize_dotted_versions, normalize_punctuation, strip_colloquial_fillers};

    #[test]
    fn normalizes_dotted_versions_without_touching_daily_phrases() {
        assert_eq!(
            normalize_dotted_versions("升级到零点六点二版本"),
            "升级到0.6.2版本"
        );
        assert_eq!(
            normalize_dotted_versions("发布一点十二点六正式版"),
            "发布1.12.6正式版"
        );
        assert_eq!(
            normalize_dotted_versions("下午三点半开会，我一点都不急"),
            "下午三点半开会，我一点都不急"
        );
        // 缺陷 4 回归：尾随孤立「点」绝不误转版本号；版本尾段连读严禁吞噬固定词「一」与大写数字
        assert_eq!(normalize_dotted_versions("一点二点三点"), "一点二点三点");
        assert_eq!(normalize_dotted_versions("零点一点二点"), "零点一点二点");
        assert_eq!(
            normalize_dotted_versions("上午九点十点十一点都有空"),
            "上午九点十点十一点都有空"
        );
        assert_eq!(
            normalize_dotted_versions("下午三点四点五点都行"),
            "下午三点四点五点都行"
        );
        assert_eq!(
            normalize_dotted_versions("零点六点二一直很稳"),
            "0.6.2一直很稳"
        );
        assert_eq!(
            normalize_dotted_versions("零点六点二一下就好了"),
            "0.6.2一下就好了"
        );
        assert_eq!(
            normalize_dotted_versions("零点六点二一般不卡"),
            "0.6.2一般不卡"
        );
        assert_eq!(
            normalize_dotted_versions("一点零点零一直很好用"),
            "1.0.0一直很好用"
        );
        assert_eq!(
            normalize_dotted_versions("升级到零点六点一零一天了"),
            "升级到0.6.10一天了"
        );
        assert_eq!(
            normalize_dotted_versions("零点六点九陆陆续续更新"),
            "0.6.9陆陆续续更新"
        );
        assert_eq!(normalize_dotted_versions("零点六点二一百人"), "0.6.2一百人");
        assert_eq!(normalize_dotted_versions("零点六点二一万次"), "0.6.2一万次");
    }

    #[test]
    fn smooth_colloquial_keeps_sentence_final_questions_and_demonstratives() {
        assert_eq!(strip_colloquial_fillers("我说，那个。"), "我说，那个。");
        assert_eq!(
            strip_colloquial_fillers("好吧。嗯？你去哪"),
            "好吧。嗯？你去哪"
        );
        assert_eq!(strip_colloquial_fillers("嗯。"), "嗯。");
        assert_eq!(strip_colloquial_fillers("啊？"), "啊？");
        assert_eq!(strip_colloquial_fillers("嗯，我觉得可以"), "我觉得可以");
        assert_eq!(strip_colloquial_fillers("那个 Docker"), "那个 Docker");
        assert_eq!(strip_colloquial_fillers("那个 AI 很好用"), "那个 AI 很好用");
    }

    #[test]
    fn normalizes_punctuation_and_preserves_ellipsis_ranges_and_abbreviations() {
        assert_eq!(normalize_punctuation("，你好。。"), "你好。");
        assert_eq!(normalize_punctuation(", hello"), "hello");
        assert_eq!(normalize_punctuation("。测试，，世界！！"), "测试，世界！");
        assert_eq!(
            normalize_punctuation("、第一点。，第二点？？"),
            "第一点。第二点？"
        );
        assert_eq!(
            normalize_punctuation("等等……升级到0.6.9..."),
            "等等……升级到0.6.9..."
        );
        assert_eq!(normalize_punctuation("...?"), "...?");
        assert_eq!(normalize_punctuation("...!"), "...!");
        assert_eq!(normalize_punctuation("...？"), "...？");
        assert_eq!(normalize_punctuation("..., next"), "..., next");
        assert_eq!(
            normalize_punctuation("../src and 1..10"),
            "../src and 1..10"
        );
        assert_eq!(
            normalize_punctuation("apples, etc., and more"),
            "apples, etc., and more"
        );
    }
}
