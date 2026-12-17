//! 跨段语音文本衔接：严格区分停顿切分与超时强切，保守降级伪句号并清理边界重复及孤立标点。

use super::CutKind;

/// 停顿切分下仅对几乎不可能独立结句的纯前导连词/介词降级伪句号，避免误杀正常中文结句。
const PAUSE_DANGLING_SUFFIXES: &[&str] = &[
    "关于", "如果", "因为", "虽然", "而且", "并且", "或者", "以及", "根据", "针对", "对于", "按照",
    "除了", "不仅",
];

/// 超时强切时，若前段停在这些紧连粘着助词/介词上，直接去除伪句号无缝续接。
const TIGHT_GLUE_SUFFIXES: &[&str] = &["的", "地", "得", "和", "与", "在", "把", "被"];

/// 默认按自然停顿语义拼接两段识别文本。
#[cfg(test)]
pub fn join(head: &str, tail: &str) -> String {
    join_with_cut_kind(head, tail, CutKind::Pause)
}

/// 按切分类型拼接两段识别文本：
/// - 清理句首孤立标点及拼接处重复/冲突标点；
/// - `CutKind::Pause`（>= 900ms 停顿）仅对极窄纯前导介词/连词降级伪句号（及如 `关于？` 伪问号），绝不误伤正常短句、问句与感叹句；
/// - `CutKind::Forced`（超长强切）将强切造成的伪句号降级（紧连虚词直接去掉，其余降级为逗号），同时保留正常问号/感叹号；
/// - 英文单词或半角标点接英文单词间自动补空格。
pub fn join_with_cut_kind(head: &str, tail: &str, cut_kind: CutKind) -> String {
    let clean_head = normalize_trailing_punct(strip_leading_orphan_punct(head.trim()));
    let clean_tail = strip_leading_orphan_punct(tail.trim());

    if clean_head.is_empty() {
        return clean_tail.to_owned();
    }
    if clean_tail.is_empty() {
        return clean_head;
    }

    let adjusted_head = adjust_head_punctuation(&clean_head, clean_tail, cut_kind);
    let adjusted_head = normalize_trailing_punct(&adjusted_head);
    if adjusted_head.is_empty() {
        return clean_tail.to_owned();
    }

    if needs_ascii_space(&adjusted_head, clean_tail) {
        format!("{adjusted_head} {clean_tail}")
    } else {
        format!("{adjusted_head}{clean_tail}")
    }
}

/// 剥离句首孤立标点（保留开引号、书名号与左括号）。
pub fn strip_leading_orphan_punct(text: &str) -> &str {
    let mut rest = text.trim_start();
    loop {
        let Some(first) = rest.chars().next() else {
            return "";
        };
        if is_orphan_leading_punct(first) {
            rest = rest[first.len_utf8()..].trim_start();
        } else {
            return rest;
        }
    }
}

/// 规整尾部连续重复或冲突标点（如 `。。`、`，，`、`。，`、`，。`），保留省略号 `……`/`...`。
fn normalize_trailing_punct(text: &str) -> String {
    let trimmed = text.trim_end();
    if trimmed.ends_with("……") || trimmed.ends_with("...") {
        return trimmed.to_owned();
    }
    let mut chars: Vec<char> = trimmed.chars().collect();
    while chars.len() >= 2 {
        let last = chars[chars.len() - 1];
        let prev = chars[chars.len() - 2];
        if !is_collapsible_punct(last) || !is_collapsible_punct(prev) {
            break;
        }
        let keep_last = (is_period_like(prev) && is_comma_like(last))
            || ((is_comma_like(prev) || is_period_like(prev)) && is_question_or_exclaim(last));
        if keep_last {
            chars.remove(chars.len() - 2);
        } else {
            chars.pop();
        }
    }
    chars.into_iter().collect()
}

fn adjust_head_punctuation(head: &str, tail: &str, cut_kind: CutKind) -> String {
    let Some(last) = head.chars().last() else {
        return String::new();
    };
    let stem = &head[..head.len() - last.len_utf8()];
    let dangling_prefix = ends_with_pause_dangling(stem);

    match last {
        '。' => downgrade_period(stem, tail, cut_kind, dangling_prefix, true, head),
        '.' if !head.ends_with("...") => downgrade_period(
            stem,
            tail,
            cut_kind,
            dangling_prefix,
            stem.chars().any(is_cjk),
            head,
        ),
        '？' => {
            if dangling_prefix {
                format!("{stem}，")
            } else {
                head.to_owned()
            }
        }
        '?' => {
            if dangling_prefix && stem.chars().any(is_cjk) {
                format!("{stem}，")
            } else {
                head.to_owned()
            }
        }
        _ => head.to_owned(),
    }
}

fn downgrade_period(
    stem: &str,
    tail: &str,
    cut_kind: CutKind,
    dangling_prefix: bool,
    has_cjk: bool,
    original: &str,
) -> String {
    if cut_kind == CutKind::Forced {
        if has_cjk {
            if ends_with_tight_glue(stem) && starts_with_word_char(tail) {
                return stem.to_owned();
            }
            return format!("{stem}，");
        }
        return format!("{stem},");
    }
    if has_cjk && dangling_prefix {
        return format!("{stem}，");
    }
    original.to_owned()
}

fn ends_with_pause_dangling(stem: &str) -> bool {
    let s = stem.trim_end();
    if s.is_empty() {
        return false;
    }
    for &suffix in PAUSE_DANGLING_SUFFIXES {
        if let Some(before) = s.strip_suffix(suffix) {
            if suffix == "根据"
                && before
                    .chars()
                    .last()
                    .is_some_and(|c| matches!(c, '有' | '没' | '无' | '的'))
            {
                return false;
            }
            return true;
        }
    }
    false
}

fn ends_with_tight_glue(stem: &str) -> bool {
    let s = stem.trim_end();
    if s.is_empty() {
        return false;
    }
    TIGHT_GLUE_SUFFIXES.iter().any(|suffix| s.ends_with(suffix))
}

fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}')
}

fn starts_with_word_char(text: &str) -> bool {
    text.chars()
        .next()
        .is_some_and(|c| is_cjk(c) || c.is_ascii_alphanumeric())
}

fn needs_ascii_space(head: &str, tail: &str) -> bool {
    let Some(last) = head.chars().last() else {
        return false;
    };
    let Some(first) = tail.chars().next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && (last.is_ascii_alphanumeric() || matches!(last, ',' | '.' | ';' | ':' | '?' | '!'))
}

fn is_orphan_leading_punct(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '.'
            | ','
            | ';'
            | ':'
            | '?'
            | '!'
            | '…'
            | '—'
    )
}

fn is_collapsible_punct(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，' | '、' | '；' | '：' | '？' | '！' | '.' | ',' | ';' | ':' | '?' | '!'
    )
}

fn is_comma_like(ch: char) -> bool {
    matches!(ch, '，' | ',' | '、' | '；' | ';')
}

fn is_period_like(ch: char) -> bool {
    matches!(ch, '。' | '.')
}

fn is_question_or_exclaim(ch: char) -> bool {
    matches!(ch, '？' | '?' | '！' | '!')
}
