//! 中文数字（含大小写金融数字、万/亿读写友好格式、进位简称、小数、月日时刻）数值解析器。

use super::guard::is_tens_fraction_unit;

/// 判断 `chars[pos]` 是否是复合计量单位「千克 / 千米 / 千瓦」的首字 `'千'`，而非中文位权。
pub(super) fn is_compound_unit_qian(chars: &[char], pos: usize) -> bool {
    chars.get(pos) == Some(&'千')
        && chars
            .get(pos + 1)
            .is_some_and(|&c| matches!(c, '克' | '米' | '瓦'))
}

pub(super) fn parse_decimal_core(
    chars: &[char],
    start: usize,
    allow_tens_fraction: bool,
) -> Option<(String, usize)> {
    let (int_val, int_end) = parse_small_or_cardinal(chars, start)?;
    if chars.get(int_end) != Some(&'点') {
        return None;
    }
    let after_dot = int_end + 1;
    // 仅在允许分支且后接连续度量/货币/倍率白名单单位时，解析口语两位含「十」小数（如「一点五十元」->`1.50元`）
    if allow_tens_fraction
        && let Some((tens_val, m_end)) = parse_tens_fraction(chars, after_dot)
        && is_tens_fraction_unit(chars, m_end)
    {
        return Some((format!("{int_val}.{tens_val}"), m_end));
    }
    let mut pos = after_dot;
    let mut frac = String::new();
    while pos < chars.len() {
        let Some(d) = pure_read_digit(chars[pos]) else {
            break;
        };
        frac.push(char::from(b'0' + d as u8));
        pos += 1;
    }
    // 拒绝后接孤立「点」（如「一点二点三点」），但放行金融单位「点位」（如「三点五点位」->`3.5点位`）
    let bad_trailing_dot = chars.get(pos) == Some(&'点') && chars.get(pos + 1) != Some(&'位');
    if frac.is_empty()
        || bad_trailing_dot
        || chars.get(pos).is_some_and(|&c| {
            is_cn_unit(c) && !matches!(c, '万' | '亿') && !is_compound_unit_qian(chars, pos)
        })
    {
        return None;
    }
    Some((format!("{int_val}.{frac}"), pos))
}

fn parse_tens_fraction(chars: &[char], start: usize) -> Option<(u32, usize)> {
    let ch = *chars.get(start)?;
    if ch == '十' {
        if let Some(&nch) = chars.get(start + 1)
            && let Some(d) = pure_read_digit(nch)
            && d > 0
        {
            return Some((10 + d, start + 2));
        }
        return None;
    }
    let d1 = pure_read_digit(ch)?;
    if d1 == 0 || chars.get(start + 1) != Some(&'十') {
        return None;
    }
    if let Some(&nch) = chars.get(start + 2)
        && let Some(d2) = pure_read_digit(nch)
        && d2 > 0
    {
        return Some((d1 * 10 + d2, start + 3));
    }
    Some((d1 * 10, start + 2))
}

pub(super) fn parse_small_or_cardinal(chars: &[char], start: usize) -> Option<(u128, usize)> {
    if let Some((_, end, val)) = parse_cardinal_number(chars, start) {
        return Some((val, end));
    }
    let ch = *chars.get(start)?;
    if matches!(ch, '十' | '拾') {
        return Some((10, start + 1));
    }
    let d = any_digit(ch)?;
    Some((u128::from(d), start + 1))
}

/// 解析含位权（十/百/千/万/亿及大写）的 >= 2 字复合基数词，支持进位简称与万/亿友好格式。
/// 严禁前导零、尾随零、连续零以及金融大写与普通小写混拼。
pub(super) fn parse_cardinal_number(chars: &[char], start: usize) -> Option<(String, usize, u128)> {
    let first = *chars.get(start)?;
    if matches!(first, '零' | '〇') || (!is_cn_digit(first) && !matches!(first, '十' | '拾')) {
        return None;
    }
    let upper_mode = is_upper_only_num(first);
    let mut end = start;
    let mut has_unit = false;
    while end < chars.len() {
        let c = chars[end];
        let allowed = if upper_mode {
            is_upper_only_num(c) || matches!(c, '零' | '〇')
        } else {
            (is_lower_only_num(c) || matches!(c, '零' | '〇')) && !is_compound_unit_qian(chars, end)
        };
        if !allowed {
            break;
        }
        has_unit |= is_cn_unit(c);
        end += 1;
    }
    if !has_unit || end - start < 2 {
        return None;
    }
    if (start > 0 && matches!(chars[start - 1], '几' | '上' | '数'))
        || chars.get(end) == Some(&'几')
    {
        return None;
    }
    let (text, val) = eval_cn_cardinal(&chars[start..end])?;
    Some((text, end, val))
}

fn eval_cn_cardinal(slice: &[char]) -> Option<(String, u128)> {
    if matches!(slice.first(), Some('零' | '〇')) || matches!(slice.last(), Some('零' | '〇')) {
        return None;
    }
    if let Some(yp) = slice.iter().position(|&c| matches!(c, '亿' | '億')) {
        if yp == 0 || slice[yp + 1..].iter().any(|&c| matches!(c, '亿' | '億')) {
            return None;
        }
        let head = eval_under_yi(&slice[..yp], false)?;
        let tail_slice = &slice[yp + 1..];
        if tail_slice.is_empty() {
            return Some((format!("{head}亿"), head * 100_000_000));
        }
        if tail_slice.len() == 1
            && let Some(d) = any_digit(tail_slice[0])
            && d > 0
        {
            let total = head * 100_000_000 + u128::from(d) * 10_000_000;
            return Some((format!("{head}.{d}亿"), total));
        }
        let tail = eval_under_yi(tail_slice, true)?;
        let total = head * 100_000_000 + tail;
        if tail > 0 && tail % 10_000_000 == 0 && tail < 100_000_000 {
            return Some((format!("{head}.{}亿", tail / 10_000_000), total));
        }
        return Some((total.to_string(), total));
    }
    if let Some(wp) = slice.iter().position(|&c| matches!(c, '万' | '萬')) {
        if wp == 0 || slice[wp + 1..].iter().any(|&c| matches!(c, '万' | '萬')) {
            return None;
        }
        let head = eval_under_wan(&slice[..wp], false)?;
        let tail_slice = &slice[wp + 1..];
        if tail_slice.is_empty() {
            return Some((format!("{head}万"), head * 10_000));
        }
        if tail_slice.len() == 1
            && let Some(d) = any_digit(tail_slice[0])
            && d > 0
        {
            return Some((
                format!("{head}.{d}万"),
                head * 10_000 + u128::from(d) * 1_000,
            ));
        }
        let tail = eval_under_wan(tail_slice, true)?;
        let total = head * 10_000 + tail;
        return Some((total.to_string(), total));
    }
    let val = eval_under_wan(slice, false)?;
    Some((val.to_string(), val))
}

fn eval_under_yi(slice: &[char], allow_leading_zero: bool) -> Option<u128> {
    if slice.is_empty()
        || (!allow_leading_zero && matches!(slice[0], '零' | '〇'))
        || matches!(slice.last(), Some('零' | '〇'))
    {
        return None;
    }
    if let Some(wp) = slice.iter().position(|&c| matches!(c, '万' | '萬')) {
        if wp == 0 {
            return None;
        }
        let head = eval_under_wan(&slice[..wp], allow_leading_zero)?;
        let rest = &slice[wp + 1..];
        if rest.is_empty() {
            return Some(head * 10_000);
        }
        if rest.len() == 1
            && let Some(d) = any_digit(rest[0])
            && d > 0
        {
            return Some(head * 10_000 + u128::from(d) * 1_000);
        }
        return Some(head * 10_000 + eval_under_wan(rest, true)?);
    }
    eval_under_wan(slice, allow_leading_zero)
}

fn eval_under_wan(slice: &[char], allow_leading_zero: bool) -> Option<u128> {
    if slice.is_empty()
        || (!allow_leading_zero && matches!(slice[0], '零' | '〇'))
        || matches!(slice.last(), Some('零' | '〇'))
    {
        return None;
    }
    let mut total: u128 = 0;
    let mut pending: Option<u128> = None;
    let mut last_unit: u128 = 10_000;
    let mut saw_zero = false;
    let mut prev_was_zero = false;

    for (idx, &ch) in slice.iter().enumerate() {
        if let Some(d) = any_digit(ch) {
            if pending.is_some() {
                return None;
            }
            if d == 0 {
                if prev_was_zero {
                    return None;
                }
                saw_zero = true;
                prev_was_zero = true;
            } else {
                pending = Some(u128::from(d));
                prev_was_zero = false;
            }
            continue;
        }
        let unit: u128 = match ch {
            '十' | '拾' => 10,
            '百' | '佰' => 100,
            '千' | '仟' => 1000,
            _ => return None,
        };
        if unit >= last_unit {
            return None;
        }
        let coef = match pending.take() {
            Some(c) => c,
            None if unit == 10 && (idx == 0 || saw_zero) => 1,
            None => return None,
        };
        total += coef * unit;
        last_unit = unit;
        saw_zero = false;
        prev_was_zero = false;
    }
    if let Some(rem) = pending {
        if !saw_zero && (100..=1000).contains(&last_unit) {
            total += rem * (last_unit / 10);
        } else {
            total += rem;
        }
    }
    Some(total)
}

pub(super) fn parse_month_or_day(
    chars: &[char],
    start: usize,
    max_val: u32,
) -> Option<(u32, usize)> {
    let ch = *chars.get(start)?;
    if ch == '十' {
        if let Some(&nch) = chars.get(start + 1)
            && let Some(d) = pure_read_digit(nch)
            && d > 0
            && 10 + d <= max_val
        {
            return Some((10 + d, start + 2));
        }
        return Some((10, start + 1));
    }
    let d1 = pure_read_digit(ch)?;
    if d1 == 0 {
        return None;
    }
    if chars.get(start + 1) == Some(&'十') {
        if let Some(&nch) = chars.get(start + 2)
            && let Some(d2) = pure_read_digit(nch)
            && d2 > 0
            && d1 * 10 + d2 <= max_val
        {
            return Some((d1 * 10 + d2, start + 3));
        }
        return (d1 * 10 <= max_val).then_some((d1 * 10, start + 2));
    }
    (d1 <= max_val).then_some((d1, start + 1))
}

pub(super) fn parse_hour(chars: &[char], start: usize) -> Option<(u32, usize)> {
    let ch = *chars.get(start)?;
    if matches!(ch, '零' | '〇') {
        return Some((0, start + 1));
    }
    if ch == '两' {
        return Some((2, start + 1));
    }
    parse_month_or_day(chars, start, 24)
}

pub(super) fn parse_minute(chars: &[char], start: usize) -> Option<(u32, usize, bool, bool)> {
    let ch = *chars.get(start)?;
    if matches!(ch, '零' | '〇') {
        let d = pure_read_digit(*chars.get(start + 1)?)?;
        return (d > 0).then_some((d, start + 2, false, true));
    }
    if ch == '十' {
        if let Some(&nch) = chars.get(start + 1)
            && let Some(d) = pure_read_digit(nch)
            && d > 0
        {
            return Some((10 + d, start + 2, true, false));
        }
        return Some((10, start + 1, true, false));
    }
    let d1 = pure_read_digit(ch)?;
    if chars.get(start + 1) == Some(&'十') {
        if let Some(&nch) = chars.get(start + 2)
            && let Some(d2) = pure_read_digit(nch)
            && d2 > 0
            && d1 * 10 + d2 <= 59
        {
            return Some((d1 * 10 + d2, start + 3, true, false));
        }
        return (d1 * 10 <= 59).then_some((d1 * 10, start + 2, true, false));
    }
    Some((d1, start + 1, false, false))
}

pub(super) fn is_cn_num_char(c: char) -> bool {
    is_cn_digit(c) || is_cn_unit(c)
}

pub(super) fn is_cn_digit(c: char) -> bool {
    lower_digit(c).is_some() || upper_digit(c).is_some()
}

pub(super) fn is_cn_unit(c: char) -> bool {
    matches!(
        c,
        '十' | '百' | '千' | '万' | '亿' | '拾' | '佰' | '仟' | '萬' | '億'
    )
}

fn is_upper_only_num(c: char) -> bool {
    upper_digit(c).is_some() || matches!(c, '拾' | '佰' | '仟' | '萬' | '億')
}

fn is_lower_only_num(c: char) -> bool {
    (lower_digit(c).is_some() && !matches!(c, '零' | '〇'))
        || matches!(c, '十' | '百' | '千' | '万' | '亿')
}

pub(super) fn lower_digit(c: char) -> Option<u32> {
    match c {
        '〇' | '零' => Some(0),
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    }
}

pub(super) fn pure_read_digit(c: char) -> Option<u32> {
    (c != '两').then(|| lower_digit(c)).flatten()
}

pub(super) fn upper_digit(c: char) -> Option<u32> {
    match c {
        '壹' => Some(1),
        '贰' => Some(2),
        '叁' => Some(3),
        '肆' => Some(4),
        '伍' => Some(5),
        '陆' => Some(6),
        '柒' => Some(7),
        '捌' => Some(8),
        '玖' => Some(9),
        _ => None,
    }
}

pub(super) fn any_digit(c: char) -> Option<u32> {
    lower_digit(c).or_else(|| upper_digit(c))
}

pub(super) fn starts_with_str(chars: &[char], pos: usize, s: &str) -> bool {
    for (idx, ch) in (pos..).zip(s.chars()) {
        if chars.get(idx) != Some(&ch) {
            return false;
        }
    }
    true
}

pub(super) fn starts_with_any(chars: &[char], pos: usize, list: &[&str]) -> bool {
    list.iter().any(|s| starts_with_str(chars, pos, s))
}

pub(super) fn ends_with_any(chars: &[char], end: usize, list: &[&str]) -> bool {
    list.iter().any(|s| {
        let len = s.chars().count();
        end >= len && starts_with_str(chars, end - len, s)
    })
}
