//! 工业级中文数字 ITN（逆文本正则化），挂载于阶段 B 同音校准之后。
//!
//! 四重防误杀：
//! 1. 阶段 A/B 锁定区间（显式正词、纯热词与替换结果）全量跳过；
//! 2. 序数 `第一`~`第十` 保留中文，仅 `第十一` 及以上转阿拉伯数字；
//! 3. 复用 `sentence::segment_clause_spans` 做 LM 非数字整词护栏 + 内置成语/惯用语/星期/历史词兜底表；
//! 4. 约数（`两三个`/`七八个`/`十几个`/`几百个`）与孤立「一」泛指用法严格保持汉字。

mod guard;
mod parse;
mod tables;

use crate::sentence::LanguageModel;

use guard::{
    build_fixed_protection, collect_lm_non_numeric_spans, is_blocked, is_non_decimal_dot_phrase,
    is_non_decimal_yidian, is_non_time_measure_unit, match_unit_len,
};
use parse::{
    ends_with_any, is_cn_num_char, is_cn_unit, is_compound_unit_qian, lower_digit,
    parse_cardinal_number, parse_decimal_core, parse_hour, parse_minute, parse_month_or_day,
    parse_small_or_cardinal, pure_read_digit, starts_with_str, upper_digit,
};
use tables::TIME_LEADERS;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MatchMode {
    Structured,
    Cardinal { value: u128 },
    DigitRun,
    UnitSingle,
}

pub(super) struct MatchOut {
    pub(super) text: String,
    pub(super) num_start: usize,
    pub(super) num_end: usize,
    pub(super) end: usize,
    /// 需要一并避开 `fixed_prot` 的保护右边界（如单字数字后紧跟的单位字符不得落在已保护词内）。
    pub(super) guard_end: usize,
    pub(super) mode: MatchMode,
}

impl MatchOut {
    fn new(text: String, num_start: usize, num_end: usize, end: usize, mode: MatchMode) -> Self {
        Self {
            text,
            num_start,
            num_end,
            end,
            guard_end: end,
            mode,
        }
    }

    fn with_guard(mut self, guard_end: usize) -> Self {
        self.guard_end = guard_end;
        self
    }
}

/// 仅对非锁定片段执行中文数字逆文本正则化；锁定区间原样保留，已有阿拉伯数字幂等不变。
pub(crate) fn normalize_chinese_numbers(
    text: &str,
    locked_ranges: &[(usize, usize)],
    lm: &dyn LanguageModel,
) -> String {
    if text.is_empty() || !text.chars().any(is_cn_num_char) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    for &(start, end) in locked_ranges {
        let s = start.max(pos).min(text.len());
        let e = end.max(s).min(text.len());
        if s > pos && text.is_char_boundary(pos) && text.is_char_boundary(s) {
            normalize_segment(&text[pos..s], lm, &mut out);
        }
        if e > s && text.is_char_boundary(s) && text.is_char_boundary(e) {
            out.push_str(&text[s..e]);
            pos = e;
        }
    }
    if pos < text.len() && text.is_char_boundary(pos) {
        normalize_segment(&text[pos..], lm, &mut out);
    }
    out
}

fn normalize_segment(seg: &str, lm: &dyn LanguageModel, out: &mut String) {
    if !seg.chars().any(is_cn_num_char) {
        out.push_str(seg);
        return;
    }
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let fixed_prot = build_fixed_protection(&chars);
    let lm_spans = collect_lm_non_numeric_spans(&chars, lm);

    let mut i = 0usize;
    while i < n {
        if fixed_prot[i] {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let matched = try_percent(&chars, i)
            .or_else(|| try_year(&chars, i))
            .or_else(|| try_date(&chars, i))
            .or_else(|| try_time(&chars, i))
            .or_else(|| try_decimal(&chars, i))
            .or_else(|| try_negative(&chars, i))
            .or_else(|| try_cardinal(&chars, i))
            .or_else(|| try_digit_run(&chars, i))
            .or_else(|| try_single_with_unit(&chars, i));

        if let Some(m) = matched
            && !is_blocked(&chars, &fixed_prot, &lm_spans, i, &m)
        {
            out.push_str(&m.text);
            i = m.end;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
}

fn try_percent(chars: &[char], i: usize) -> Option<MatchOut> {
    let neg = chars.get(i) == Some(&'负');
    let p = i + usize::from(neg);
    if !starts_with_str(chars, p, "百分之") {
        return None;
    }
    let num_start = p + 3;
    let sign = if neg { "-" } else { "" };
    if chars.get(num_start) == Some(&'百')
        && !chars.get(num_start + 1).is_some_and(|&c| is_cn_num_char(c))
    {
        return Some(MatchOut::new(
            format!("{sign}100%"),
            num_start,
            num_start + 1,
            num_start + 1,
            MatchMode::Structured,
        ));
    }
    if let Some((num_str, end)) = parse_decimal_core(chars, num_start, false) {
        return Some(MatchOut::new(
            format!("{sign}{num_str}%"),
            num_start,
            end,
            end,
            MatchMode::Structured,
        ));
    }
    let (val, end) = parse_small_or_cardinal(chars, num_start)?;
    // 禁止截断「百分之零点几」「百分之三点几」「百分之一点多」
    if chars.get(end) == Some(&'点') {
        return None;
    }
    Some(MatchOut::new(
        format!("{sign}{val}%"),
        num_start,
        end,
        end,
        MatchMode::Structured,
    ))
}

fn try_year(chars: &[char], i: usize) -> Option<MatchOut> {
    if i + 4 >= chars.len() || chars[i + 4] != '年' || !matches!(chars[i], '一' | '二') {
        return None;
    }
    let mut digits = String::with_capacity(5);
    for &ch in &chars[i..i + 4] {
        let d = pure_read_digit(ch)?;
        digits.push(char::from(b'0' + d as u8));
    }
    digits.push('年');
    Some(MatchOut::new(
        digits,
        i,
        i + 4,
        i + 5,
        MatchMode::Structured,
    ))
}

fn try_date(chars: &[char], i: usize) -> Option<MatchOut> {
    let (month, m_end) = parse_month_or_day(chars, i, 12)?;
    if chars.get(m_end) != Some(&'月') {
        return None;
    }
    let after_m = m_end + 1;
    if let Some((day, d_end)) = parse_month_or_day(chars, after_m, 31)
        && let Some(&suffix @ ('日' | '号')) = chars.get(d_end)
    {
        return Some(MatchOut::new(
            format!("{month}月{day}{suffix}"),
            i,
            d_end,
            d_end + 1,
            MatchMode::Structured,
        ));
    }
    if month == 1 && !has_january_context(chars, i, after_m) {
        return None;
    }
    Some(MatchOut::new(
        format!("{month}月"),
        i,
        m_end,
        after_m,
        MatchMode::Structured,
    ))
}

fn has_january_context(chars: &[char], start: usize, after_m: usize) -> bool {
    let prev_ok = (start > 0
        && matches!(chars[start - 1], '年' | '每' | '从' | '到' | '至' | '和'))
        || ends_with_any(chars, start, &["今年", "明年", "去年", "前年", "后年"]);
    let next_ok = chars
        .get(after_m)
        .is_some_and(|&c| matches!(c, '份' | '初' | '中' | '底' | '到' | '至' | '和'));
    prev_ok || next_ok
}

fn try_time(chars: &[char], i: usize) -> Option<MatchOut> {
    let (hour, h_end) = parse_hour(chars, i)?;
    if chars.get(h_end) != Some(&'点') || is_non_decimal_yidian(chars, i, h_end, hour) {
        return None;
    }
    let p = h_end + 1;
    if let Some(&suf @ ('半' | '钟' | '整')) = chars.get(p) {
        return Some(MatchOut::new(
            format!("{hour}点{suf}"),
            i,
            h_end,
            p + 1,
            MatchMode::Structured,
        ));
    }
    if starts_with_str(chars, p, "一刻") || starts_with_str(chars, p, "三刻") {
        let suf: String = chars[p..p + 2].iter().collect();
        return Some(MatchOut::new(
            format!("{hour}点{suf}"),
            i,
            h_end,
            p + 2,
            MatchMode::Structured,
        ));
    }
    let has_leader = ends_with_any(chars, i, TIME_LEADERS);
    if let Some((min, m_end, has_ten, leading_zero)) = parse_minute(chars, p) {
        // 避免把「一点五分钟」误判为时刻「1点5分钟」，应交给小数分支转「1.5分钟」
        if chars.get(m_end) == Some(&'分') && chars.get(m_end + 1) != Some(&'钟') {
            let fmt = if leading_zero && min < 10 {
                format!("{hour}点0{min}分")
            } else {
                format!("{hour}点{min}分")
            };
            return Some(MatchOut::new(
                fmt,
                i,
                m_end,
                m_end + 1,
                MatchMode::Structured,
            ));
        }
        let non_time_measure_tail = chars
            .get(m_end)
            .is_some_and(|&c| matches!(c, '百' | '千' | '万' | '亿'))
            || is_non_time_measure_unit(chars, m_end);
        let non_time_tail = chars.get(m_end) == Some(&'点') || non_time_measure_tail;
        if has_ten && !non_time_tail {
            return Some(MatchOut::new(
                format!("{hour}点{min}"),
                i,
                m_end,
                m_end,
                MatchMode::Structured,
            ));
        }
        // 明确时间引导词后紧跟非时间计量短语（如「下午三点十五楼见」「中午十二点三十度」）：
        // 回退只转「{hour}点」，把后续数字交给正常整数/带单位规则独立处理
        if has_leader && non_time_measure_tail {
            return Some(MatchOut::new(
                format!("{hour}点"),
                i,
                h_end,
                p,
                MatchMode::Structured,
            ));
        }
        // 「十二点零五」「下午三点零五」「早上八点零五」保持时刻格式，不掉进小数变 `12.05`
        if leading_zero
            && min < 10
            && (has_leader || hour >= 10)
            && !non_time_tail
            && chars
                .get(m_end)
                .is_none_or(|&c| pure_read_digit(c).is_none())
        {
            return Some(MatchOut::new(
                format!("{hour}点0{min}"),
                i,
                m_end,
                m_end,
                MatchMode::Structured,
            ));
        }
    }
    if has_leader && chars.get(p).is_none_or(|&c| !is_cn_num_char(c)) {
        return Some(MatchOut::new(
            format!("{hour}点"),
            i,
            h_end,
            p,
            MatchMode::Structured,
        ));
    }
    None
}

fn try_decimal(chars: &[char], i: usize) -> Option<MatchOut> {
    let neg = chars.get(i) == Some(&'负');
    let start = i + usize::from(neg);
    if !neg && chars.get(start) == Some(&'一') && is_non_decimal_yidian(chars, start, start + 1, 1)
    {
        return None;
    }
    let allow_tens = neg || !ends_with_any(chars, start, TIME_LEADERS);
    let (num_str, mut end) = parse_decimal_core(chars, start, allow_tens)?;
    if !neg && is_non_decimal_dot_phrase(chars, start, end) {
        return None;
    }
    let mut text = format!("{}{num_str}", if neg { "-" } else { "" });
    if let Some(&scale @ ('万' | '亿')) = chars.get(end) {
        text.push(scale);
        end += 1;
    }
    Some(MatchOut::new(text, start, end, end, MatchMode::Structured))
}

fn try_negative(chars: &[char], i: usize) -> Option<MatchOut> {
    if chars.get(i) != Some(&'负') {
        return None;
    }
    let start = i + 1;
    if let Some((text, end, _)) = parse_cardinal_number(chars, start) {
        return Some(MatchOut::new(
            format!("-{text}"),
            start,
            end,
            end,
            MatchMode::Structured,
        ));
    }
    let ch = *chars.get(start)?;
    let val: u32 = if ch == '十' {
        10
    } else {
        let d = lower_digit(ch)?;
        if d == 0 {
            return None;
        }
        d
    };
    let next = start + 1;
    if chars
        .get(next)
        .is_some_and(|&c| is_cn_num_char(c) && !is_compound_unit_qian(chars, next))
    {
        return None;
    }
    let ulen = match_unit_len(chars, next, true).or_else(|| match_unit_len(chars, next, false))?;
    Some(
        MatchOut::new(format!("-{val}"), start, next, next, MatchMode::Structured)
            .with_guard(next + ulen),
    )
}

fn try_cardinal(chars: &[char], i: usize) -> Option<MatchOut> {
    let (text, end, val) = parse_cardinal_number(chars, i)?;
    Some(MatchOut::new(
        text,
        i,
        end,
        end,
        MatchMode::Cardinal { value: val },
    ))
}

fn try_digit_run(chars: &[char], i: usize) -> Option<MatchOut> {
    let mut end = i;
    let mut buf = String::new();
    while end < chars.len() {
        let Some(d) = pure_read_digit(chars[end]) else {
            break;
        };
        buf.push(char::from(b'0' + d as u8));
        end += 1;
    }
    if end - i < 3
        || chars
            .get(end)
            .is_some_and(|&c| is_cn_unit(c) && !is_compound_unit_qian(chars, end))
    {
        return None;
    }
    Some(MatchOut::new(buf, i, end, end, MatchMode::DigitRun))
}

fn try_single_with_unit(chars: &[char], i: usize) -> Option<MatchOut> {
    let ch = *chars.get(i)?;
    let next = i + 1;
    if chars
        .get(next)
        .is_some_and(|&c| is_cn_num_char(c) && !is_compound_unit_qian(chars, next))
    {
        return None;
    }
    if let Some(d) = upper_digit(ch) {
        let currency = [
            "万元", "亿元", "元整", "角整", "分整", "角钱", "分钱", "元", "圆",
        ];
        let ulen = currency
            .iter()
            .find(|&&u| starts_with_str(chars, next, u))
            .map(|u| u.chars().count())?;
        return Some(
            MatchOut::new(d.to_string(), i, next, next, MatchMode::UnitSingle)
                .with_guard(next + ulen),
        );
    }
    let val: u32 = if ch == '十' { 10 } else { lower_digit(ch)? };
    let ulen = match_unit_len(chars, next, true).or_else(|| {
        (val >= 2)
            .then(|| match_unit_len(chars, next, false))
            .flatten()
    })?;
    Some(
        MatchOut::new(val.to_string(), i, next, next, MatchMode::UnitSingle)
            .with_guard(next + ulen),
    )
}
