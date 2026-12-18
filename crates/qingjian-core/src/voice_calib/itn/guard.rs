//! 中文数字 ITN 防误杀护栏：固定成语/惯用语/星期/序数/约数保护 + LM 非数字整词守门 + 计量单位表。

use crate::sentence::{LanguageModel, is_han, segment_clause_spans};

use super::parse::{
    ends_with_any, is_cn_num_char, is_cn_unit, parse_hour, starts_with_any, starts_with_str,
};
use super::tables::{
    CARDINAL_EXTRA_UNITS, FIXED_PROTECTED_WORDS, GENERAL_HAN_UNITS, NON_TIME_MEASURE_HAN_UNITS,
    PRECISION_ASCII_UNITS, PRECISION_HAN_UNITS, SHIFEN_DEGREE_FOLLOWERS, TENS_FRACTION_HAN_UNITS,
    TIME_LEADERS,
};
use super::{MatchMode, MatchOut};

/// 判断 `chars[start..]` 处的 `X点一Y` 是否为「这两点 + 一天 / 有三点 + 一页 / 关键一点 + 一分钟」非小数结构。
pub(super) fn is_non_decimal_dot_phrase(chars: &[char], start: usize, end: usize) -> bool {
    // 形如 `<这/那/有/关键...><一|二|两|三|四|五>点一<天|页|分钟|次|个|步|线...>`
    if end != start + 3
        || chars.get(start + 1) != Some(&'点')
        || chars.get(start + 2) != Some(&'一')
    {
        return false;
    }
    if !matches!(chars[start], '一' | '二' | '两' | '三' | '四' | '五') {
        return false;
    }
    let has_demo_prefix = (start > 0
        && matches!(chars[start - 1], '这' | '那' | '有' | '每' | '哪'))
        || ends_with_any(
            chars,
            start,
            &[
                "关键", "核心", "重要", "最后", "以下", "以上", "上述", "下面", "前面", "后面",
            ],
        );
    let has_non_decimal_follow = chars.get(end).is_some_and(|&c| {
        matches!(
            c,
            '天' | '页'
                | '分'
                | '秒'
                | '小'
                | '次'
                | '个'
                | '步'
                | '线'
                | '滴'
                | '句'
                | '遍'
                | '轮'
                | '条'
                | '项'
                | '段'
                | '篇'
                | '年'
                | '月'
                | '周'
                | '人'
                | '下'
                | '起'
                | '直'
                | '般'
                | '样'
                | '些'
                | '定'
                | '会'
                | '边'
                | '面'
                | '块'
                | '旦'
                | '共'
                | '致'
                | '切'
        )
    });
    has_demo_prefix && has_non_decimal_follow
}

pub(super) fn is_tens_fraction_unit(chars: &[char], pos: usize) -> bool {
    has_ascii_precision_unit(chars, pos) || starts_with_any(chars, pos, TENS_FRACTION_HAN_UNITS)
}

pub(super) fn is_non_time_measure_unit(chars: &[char], pos: usize) -> bool {
    has_ascii_precision_unit(chars, pos) || starts_with_any(chars, pos, NON_TIME_MEASURE_HAN_UNITS)
}

fn has_ascii_precision_unit(chars: &[char], pos: usize) -> bool {
    if pos >= chars.len() {
        return false;
    }
    for &u in PRECISION_ASCII_UNITS {
        let ul = u.len();
        if pos + ul <= chars.len()
            && chars[pos..pos + ul]
                .iter()
                .zip(u.chars())
                .all(|(&a, b)| a.eq_ignore_ascii_case(&b))
            && !chars
                .get(pos + ul)
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

pub(super) fn is_non_decimal_yidian(
    chars: &[char],
    start: usize,
    dot_idx: usize,
    val: u32,
) -> bool {
    if val != 1 || dot_idx != start + 1 {
        return false;
    }
    let prev_bad = start > 0
        && matches!(
            chars[start - 1],
            '好' | '差'
                | '快'
                | '慢'
                | '早'
                | '晚'
                | '多'
                | '少'
                | '高'
                | '低'
                | '大'
                | '小'
                | '近'
                | '远'
                | '有'
                | '这'
                | '那'
                | '每'
                | '某'
                | '哪'
                | '第'
        );
    let next_bad = chars
        .get(dot_idx + 1)
        .is_some_and(|&c| matches!(c, '都' | '儿' | '点'));
    prev_bad || next_bad
}

pub(super) fn build_fixed_protection(chars: &[char]) -> Vec<bool> {
    let n = chars.len();
    let mut prot = vec![false; n];

    for &word in FIXED_PROTECTED_WORDS {
        let wl = word.chars().count();
        if wl == 0 || wl > n {
            continue;
        }
        for i in 0..=n - wl {
            if starts_with_str(chars, i, word) {
                if word == "十分" && should_allow_shifen_time(chars, i) {
                    continue;
                }
                for flag in &mut prot[i..i + wl] {
                    *flag = true;
                }
            }
        }
    }

    for i in 0..n {
        let weekday_pos = if starts_with_str(chars, i, "星期") || starts_with_str(chars, i, "礼拜")
        {
            Some((i, i + 2))
        } else if chars[i] == '周' {
            Some((i, i + 1))
        } else {
            None
        };
        if let Some((s, dp)) = weekday_pos
            && chars.get(dp).is_some_and(|&c| {
                matches!(c, '一' | '二' | '三' | '四' | '五' | '六' | '日' | '天')
            })
        {
            for flag in &mut prot[s..=dp] {
                *flag = true;
            }
        }
    }

    for i in 0..n {
        if chars[i] == '第'
            && let Some(&next) = chars.get(i + 1)
            && matches!(
                next,
                '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十'
            )
            && !chars.get(i + 2).is_some_and(|&c| is_cn_num_char(c))
        {
            prot[i] = true;
            prot[i + 1] = true;
        }
    }

    for i in 0..n {
        // 连续时刻/要点列举（如「一点二点三点」「上午九点十点十一点」「下午三点四点五点」）整体保护，
        // 避免版本号或复合基数把末尾「十一点」拆成半中半阿割裂
        if !prot[i]
            && let Some(end) = match_chained_dian_enum(chars, i)
        {
            for flag in &mut prot[i..end] {
                *flag = true;
            }
        }
        // 孤立前导零后接含位权数字串（如「零十」「零万」「零亿」「零五百」）整段保护，
        // 防止跳过前导零后拆出「零500」；不影响「零零零三零零」纯读码与「清零二十天」
        if !prot[i]
            && matches!(chars[i], '零' | '〇')
            && (i == 0 || !is_cn_num_char(chars[i - 1]))
            && chars.get(i + 1) != Some(&'点')
        {
            let mut end = i + 1;
            let mut has_unit = false;
            while end < n && is_cn_num_char(chars[end]) {
                has_unit |= is_cn_unit(chars[end]);
                end += 1;
            }
            if has_unit {
                for flag in &mut prot[i..end] {
                    *flag = true;
                }
            }
        }
        // 概数「数十万」「数十年」「数十亿」「数百」「数千」
        if chars[i] == '数'
            && chars
                .get(i + 1)
                .is_some_and(|&c| matches!(c, '十' | '百' | '千' | '万' | '亿'))
        {
            let mut end = i + 2;
            while end < n && matches!(chars[end], '十' | '百' | '千' | '万' | '亿') {
                end += 1;
            }
            for flag in &mut prot[i..end] {
                *flag = true;
            }
        }
        if chars[i] == '几' && chars.get(i + 1).is_some_and(|&c| is_cn_unit(c)) {
            prot[i] = true;
            prot[i + 1] = true;
        }
        if is_cn_unit(chars[i]) && chars.get(i + 1) == Some(&'几') {
            // 向左吸收前缀数字（如「二十几」「三十几」），防止拆开前缀
            let mut s = i;
            while s > 0 && is_cn_num_char(chars[s - 1]) {
                s -= 1;
            }
            for flag in &mut prot[s..=i + 1] {
                *flag = true;
            }
        }
        if chars[i] == '上'
            && chars
                .get(i + 1)
                .is_some_and(|&c| matches!(c, '百' | '千' | '万' | '亿'))
        {
            prot[i] = true;
            prot[i + 1] = true;
        }
        // 三连递增约数带位权：如「三四五百块」「一二三百」
        if i + 3 < n
            && is_approx_pair(chars[i], chars[i + 1])
            && is_approx_pair(chars[i + 1], chars[i + 2])
            && (i == 0 || (!is_cn_num_char(chars[i - 1]) && chars[i - 1] != '点'))
            && chars[i + 3] != '十'
            && is_cn_unit(chars[i + 3])
        {
            let mut end = i + 4;
            while end < n && is_cn_unit(chars[end]) {
                end += 1;
            }
            if !chars.get(end).is_some_and(|&c| is_cn_num_char(c)) {
                for flag in &mut prot[i..end] {
                    *flag = true;
                }
            }
        }
        // 两连约数与全部带位权复合约数：
        // 「两三个」「两三千」「十五六岁」「十五六万」「二十七八万」「十二三亿」「一百五六十」「两百七八十」「一千两三百」「一万两三千」
        if i + 1 < n && is_approx_pair(chars[i], chars[i + 1]) {
            let bare_left = i == 0 || (!is_cn_num_char(chars[i - 1]) && chars[i - 1] != '点');
            let unit_left = i > 0 && is_cn_unit(chars[i - 1]);
            if bare_left || unit_left {
                let mut end = i + 2;
                while end < n && is_cn_unit(chars[end]) {
                    end += 1;
                }
                if !chars.get(end).is_some_and(|&c| is_cn_num_char(c)) {
                    let mut start = i;
                    if unit_left {
                        while start > 0 && is_cn_num_char(chars[start - 1]) {
                            start -= 1;
                        }
                    }
                    for flag in &mut prot[start..end] {
                        *flag = true;
                    }
                }
            }
        }
    }

    prot
}

fn match_chained_dian_enum(chars: &[char], start: usize) -> Option<usize> {
    let mut pos = start;
    let mut count = 0usize;
    while let Some((_, h_end)) = parse_hour(chars, pos)
        && chars.get(h_end) == Some(&'点')
    {
        pos = h_end + 1;
        count += 1;
    }
    (count >= 2 && !(count == 2 && chars.get(pos) == Some(&'位'))).then_some(pos)
}

/// 仅当「十分」紧跟「钟」（如「十分钟」），或处于明确时间引导词后的时刻且后不接程度形容词
/// （如「下午两点十分」「上午十点十分」）时才解除保护；「这两点十分重要」等严禁解除。
fn should_allow_shifen_time(chars: &[char], i: usize) -> bool {
    if chars.get(i + 2) == Some(&'钟') {
        return true;
    }
    if i < 2 || chars[i - 1] != '点' || starts_with_any(chars, i + 2, SHIFEN_DEGREE_FOLLOWERS) {
        return false;
    }
    let mut hour_start = i - 1;
    while hour_start > 0 && is_cn_num_char(chars[hour_start - 1]) {
        hour_start -= 1;
    }
    hour_start < i - 1 && ends_with_any(chars, hour_start, TIME_LEADERS)
}

fn is_approx_pair(a: char, b: char) -> bool {
    matches!(
        (a, b),
        ('一', '两')
            | ('一', '二')
            | ('二', '三')
            | ('两', '三')
            | ('三', '四')
            | ('三', '五')
            | ('四', '五')
            | ('五', '六')
            | ('六', '七')
            | ('七', '八')
            | ('八', '九')
    )
}

pub(super) fn collect_lm_non_numeric_spans(
    chars: &[char],
    lm: &dyn LanguageModel,
) -> Vec<(usize, usize)> {
    if lm.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if !is_han(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_han(chars[i]) {
            i += 1;
        }
        if let Some((spans, _)) = segment_clause_spans(&chars[start..i], lm) {
            for (ws, we) in spans {
                if we - ws >= 2
                    && chars[start + ws..start + we]
                        .iter()
                        .any(|&c| !is_cn_num_char(c))
                {
                    out.push((start + ws, start + we));
                }
            }
        }
    }
    out
}

pub(super) fn is_blocked(
    chars: &[char],
    fixed_prot: &[bool],
    lm_spans: &[(usize, usize)],
    cand_start: usize,
    m: &MatchOut,
) -> bool {
    let check_end = m.guard_end.max(m.end).min(fixed_prot.len());
    if fixed_prot[cand_start..check_end].iter().any(|&b| b) {
        return true;
    }
    for &(ws, we) in lm_spans {
        if !(ws < m.end && cand_start < we) {
            continue;
        }
        match m.mode {
            MatchMode::Structured => {
                if ws < cand_start {
                    let allowed_prefix =
                        we <= m.end && ends_with_any(chars, cand_start, TIME_LEADERS);
                    if !allowed_prefix {
                        return true;
                    }
                }
                if we > m.end && !is_valid_unit_suffix(&chars[m.end..we], false) {
                    return true;
                }
            }
            MatchMode::Cardinal { value } => {
                if ws < m.num_start {
                    let allowed_ordinal = ws + 1 == m.num_start
                        && chars[ws] == '第'
                        && value >= 11
                        && we <= m.num_end
                        && chars[ws + 1..we].iter().all(|&c| is_cn_num_char(c));
                    if !allowed_ordinal {
                        return true;
                    }
                }
                if we > m.num_end && !is_valid_unit_suffix(&chars[m.num_end..we], true) {
                    return true;
                }
            }
            MatchMode::DigitRun => return true,
            MatchMode::UnitSingle => {
                if ws < m.num_start {
                    return true;
                }
                if we > m.num_end && !is_valid_unit_suffix(&chars[m.num_end..we], false) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_valid_unit_suffix(suffix: &[char], allow_cardinal_extra: bool) -> bool {
    if suffix.is_empty() {
        return false;
    }
    let eq_word = |u: &str| {
        let mut iter = u.chars();
        suffix.iter().all(|&c| iter.next() == Some(c)) && iter.next().is_none()
    };
    PRECISION_HAN_UNITS.iter().any(|&u| eq_word(u))
        || GENERAL_HAN_UNITS.iter().any(|&u| eq_word(u))
        || (allow_cardinal_extra && CARDINAL_EXTRA_UNITS.iter().any(|&u| eq_word(u)))
}

pub(super) fn match_unit_len(chars: &[char], pos: usize, precision_only: bool) -> Option<usize> {
    if pos >= chars.len() {
        return None;
    }
    if precision_only {
        for &u in PRECISION_ASCII_UNITS {
            let ul = u.len();
            if pos + ul <= chars.len()
                && chars[pos..pos + ul]
                    .iter()
                    .zip(u.chars())
                    .all(|(&a, b)| a.eq_ignore_ascii_case(&b))
                && !chars
                    .get(pos + ul)
                    .is_some_and(|c| c.is_ascii_alphanumeric())
            {
                return Some(ul);
            }
        }
        for &u in PRECISION_HAN_UNITS {
            if starts_with_str(chars, pos, u) {
                return Some(u.chars().count());
            }
        }
        return None;
    }
    for &u in GENERAL_HAN_UNITS {
        if starts_with_str(chars, pos, u) {
            return Some(u.chars().count());
        }
    }
    None
}
