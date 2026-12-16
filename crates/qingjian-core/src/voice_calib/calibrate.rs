//! 语音识别结果两阶段校准：
//! 1. 显式替换（用户规则 + 自动学到的纠错规则），长词优先且锁定已替换区间防止套娃；
//! 2. 同音热词滑动窗口 + 局部语言模型上下文打分防误杀。

use std::collections::HashSet;

use qingjian_dictionary::Dictionary;

use crate::sentence::{LanguageModel, MAX_TEXT_WORD_CHARS, is_han};

use super::lexicon::{MAX_HOTWORD_CHARS, MIN_HOTWORD_CHARS, VoiceLexicon};
use super::{CharPinyinMap, VoiceCalibrationConfig};

/// 未进静态语言模型的新词基准分（相当于中低频完整词，避免被拆成两个生僻单字）。
const NEW_WORD_BASE_LOG_PROB: f64 = -6.5;

/// 未知单字惩罚分（与 `text_segment` 保持一致）。
const UNKNOWN_CHAR_LOG_PROB: f64 = -18.5;

/// 局部上下文左右各自最多看几个汉字。
const CONTEXT_RADIUS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    UserWord = 0,
    Explicit = 1,
}

#[derive(Debug, Clone)]
struct HotwordEntry {
    chars: Vec<char>,
    text: String,
    tier: Tier,
}

/// 对语音识别文本执行校准。
#[allow(clippy::too_many_arguments)]
pub fn calibrate_text(
    text: &str,
    config: VoiceCalibrationConfig,
    lexicon: &VoiceLexicon,
    learned_rules: &[(String, String)],
    extra_hotwords: &[String],
    pinyin: &CharPinyinMap,
    _dictionary: &Dictionary,
    lm: &dyn LanguageModel,
) -> String {
    if !config.enabled || text.is_empty() {
        return text.to_owned();
    }

    let prepared = if config.smooth_colloquial {
        strip_colloquial_fillers(text)
    } else {
        text.to_owned()
    };
    let prepared = normalize_dotted_versions(&prepared);

    // 阶段 A：显式替换（lexicon.replacements 优先于 learned_rules）。
    let rules = collect_replacements(&lexicon.replacements, learned_rules);
    let (after_explicit, mut locked_ranges) = apply_explicit_replacements(&prepared, &rules);
    let after_ascii = if lexicon.ascii_hotwords.is_empty() {
        after_explicit
    } else {
        apply_ascii_hotwords(&after_explicit, &lexicon.ascii_hotwords, &mut locked_ranges)
    };

    // 收集同音热词（显式热词 + 联动用户词/短语）。
    let hotwords = collect_hotwords(lexicon, extra_hotwords, config.use_user_words);
    if hotwords.is_empty() {
        return after_ascii;
    }

    // 阶段 B：对未被锁定的连续纯汉字片段执行同音热词校准。
    apply_homophone_hotwords(&after_ascii, &locked_ranges, &hotwords, pinyin, lm)
}

/// 清理句首或停顿标点后紧跟的独立口头禅（如「嗯，」「那个，」「就是说，」），不误删正常词语。
fn strip_colloquial_fillers(text: &str) -> String {
    const FILLERS: [&str; 6] = ["就是说", "然后呢", "那个", "嗯", "啊", "呃"];
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut at_boundary = true;
    while i < bytes.len() {
        if at_boundary {
            let rest = &text[i..];
            let mut stripped = None;
            for filler in FILLERS {
                if let Some(after_filler) = rest.strip_prefix(filler) {
                    let pause = ["，", "、", ",", "。", "？", "！", " "]
                        .iter()
                        .find(|p| after_filler.starts_with(*p));
                    if let Some(p) = pause {
                        stripped = Some(filler.len() + p.len());
                        break;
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
            '，' | '、' | '。' | '！' | '？' | '；' | ',' | '.' | '!' | '?' | ';' | '\n'
        );
    }
    out
}

/// 规整至少包含两个「点」的中文版本号（例如「零点六点二」->「0.6.2」），不影响「三点半」「一点都不」等日常用语。
fn normalize_dotted_versions(text: &str) -> String {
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
    if parts.len() >= 3 {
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
            '一' | '壹' => Some(1),
            '二' | '两' | '贰' => Some(2),
            '三' | '叁' => Some(3),
            '四' | '肆' => Some(4),
            '五' | '伍' => Some(5),
            '六' | '陆' => Some(6),
            '七' | '柒' => Some(7),
            '八' | '捌' => Some(8),
            '九' | '玖' => Some(9),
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
        return Some((d1.to_string(), start + 1));
    }
    None
}

fn apply_ascii_hotwords(
    text: &str,
    hotwords: &[String],
    locked_ranges: &mut Vec<(usize, usize)>,
) -> String {
    let mut out = text.to_owned();
    for target in hotwords {
        let tlen = target.len();
        let mut idx = 0;
        while idx + tlen <= out.len() {
            if !out.is_char_boundary(idx) || !out.is_char_boundary(idx + tlen) {
                idx += 1;
                continue;
            }
            let slice = &out[idx..idx + tlen];
            let locked = locked_ranges
                .iter()
                .any(|&(s, e)| idx < e && idx + tlen > s);
            let left_ok = idx == 0
                || !out[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            let right_ok = idx + tlen == out.len()
                || !out[idx + tlen..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            if !locked
                && left_ok
                && right_ok
                && slice.eq_ignore_ascii_case(target)
                && slice != target
            {
                out.replace_range(idx..idx + tlen, target);
                locked_ranges.push((idx, idx + tlen));
                idx += tlen;
            } else {
                idx += 1;
            }
        }
    }
    out
}

fn collect_replacements(
    explicit: &[(String, String)],
    learned: &[(String, String)],
) -> Vec<(String, String)> {
    let mut seen_wrong = HashSet::new();
    let mut merged = Vec::new();
    for (wrong, right) in explicit.iter().chain(learned.iter()) {
        if !wrong.is_empty()
            && !right.is_empty()
            && wrong != right
            && seen_wrong.insert(wrong.clone())
        {
            merged.push((wrong.clone(), right.clone()));
        }
    }
    merged.sort_by(|a, b| {
        b.0.chars()
            .count()
            .cmp(&a.0.chars().count())
            .then_with(|| a.0.cmp(&b.0))
    });
    merged
}

/// 在 `text` 上执行不重叠的显式替换，并返回替换后文本及其锁定字节区间（`byte_range`）。
fn apply_explicit_replacements(
    text: &str,
    rules: &[(String, String)],
) -> (String, Vec<(usize, usize)>) {
    if rules.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // 每个字符位置记录待替换的 (消耗原字符数, 替换文本)
    let mut replacements: Vec<Option<(usize, &str)>> = vec![None; n];
    let mut locked = vec![false; n];

    for (wrong, right) in rules {
        let wrong_chars: Vec<char> = wrong.chars().collect();
        let wlen = wrong_chars.len();
        if wlen == 0 || wlen > n {
            continue;
        }
        let mut i = 0;
        while i < n {
            let Some(consume) = match_rule_at(&chars, i, &wrong_chars) else {
                i += 1;
                continue;
            };
            if locked[i..i + consume].iter().any(|&b| b) {
                i += 1;
                continue;
            }
            replacements[i] = Some((consume, right.as_str()));
            for flag in &mut locked[i..i + consume] {
                *flag = true;
            }
            i += consume;
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut locked_bytes = Vec::new();
    let mut i = 0;
    while i < n {
        if let Some((consume, right)) = replacements[i] {
            let start = out.len();
            out.push_str(right);
            locked_bytes.push((start, out.len()));
            i += consume;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    (out, locked_bytes)
}

/// 在 `chars[start..]` 处匹配 `wrong_chars`：
/// ASCII 字符忽略大小写，且允许中英文交界处多出或缺少一个空格；
/// 返回在 `chars` 中实际消耗的字符长度。
fn match_rule_at(chars: &[char], start: usize, wrong_chars: &[char]) -> Option<usize> {
    if wrong_chars.is_empty() || start >= chars.len() {
        return None;
    }
    if wrong_chars
        .first()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && start > 0
        && chars[start - 1].is_ascii_alphanumeric()
    {
        return None;
    }
    let mut ti = start;
    let mut wi = 0;
    while wi < wrong_chars.len() {
        let wc = wrong_chars[wi];
        if wc == ' ' && wi > 0 && wi + 1 < wrong_chars.len() {
            if ti < chars.len() && chars[ti] == ' ' {
                ti += 1;
            }
            wi += 1;
            continue;
        }
        if ti >= chars.len() {
            return None;
        }
        if chars[ti] == ' '
            && wc != ' '
            && wi > 0
            && (wrong_chars[wi - 1].is_ascii() != wc.is_ascii())
        {
            ti += 1;
            if ti >= chars.len() {
                return None;
            }
        }
        let tc = chars[ti];
        let eq = if wc.is_ascii() && tc.is_ascii() {
            wc.eq_ignore_ascii_case(&tc)
        } else {
            wc == tc
        };
        if !eq {
            return None;
        }
        ti += 1;
        wi += 1;
    }
    if wrong_chars
        .last()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && ti < chars.len()
        && chars[ti].is_ascii_alphanumeric()
    {
        return None;
    }
    Some(ti - start)
}

fn collect_hotwords(
    lexicon: &VoiceLexicon,
    extra_hotwords: &[String],
    use_user_words: bool,
) -> Vec<HotwordEntry> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for word in &lexicon.hotwords {
        if seen.insert(word.clone()) {
            out.push(HotwordEntry {
                chars: word.chars().collect(),
                text: word.clone(),
                tier: Tier::Explicit,
            });
        }
    }
    if use_user_words {
        for word in extra_hotwords {
            let len = word.chars().count();
            if (MIN_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&len)
                && word.chars().all(is_han)
                && seen.insert(word.clone())
            {
                out.push(HotwordEntry {
                    chars: word.chars().collect(),
                    text: word.clone(),
                    tier: Tier::UserWord,
                });
            }
        }
    }
    out
}

fn apply_homophone_hotwords(
    text: &str,
    locked_ranges: &[(usize, usize)],
    hotwords: &[HotwordEntry],
    pinyin: &CharPinyinMap,
    lm: &dyn LanguageModel,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut byte_pos = 0;
    let mut lock_idx = 0;

    while byte_pos < text.len() {
        while lock_idx < locked_ranges.len() && locked_ranges[lock_idx].1 <= byte_pos {
            lock_idx += 1;
        }
        if let Some(&(start, end)) = locked_ranges.get(lock_idx)
            && byte_pos >= start
            && byte_pos < end
        {
            out.push_str(&text[byte_pos..end]);
            byte_pos = end;
            continue;
        }

        // 找到下一个非锁定、连续纯汉字片段的边界。
        let next_lock_start = locked_ranges.get(lock_idx).map_or(text.len(), |&(s, _)| s);
        let Some(ch) = text.get(byte_pos..).and_then(|s| s.chars().next()) else {
            break;
        };
        if !is_han(ch) {
            out.push(ch);
            byte_pos += ch.len_utf8();
            continue;
        }

        let mut clause_end = byte_pos + ch.len_utf8();
        while clause_end < next_lock_start {
            let Some(next_ch) = text.get(clause_end..).and_then(|s| s.chars().next()) else {
                break;
            };
            if !is_han(next_ch) {
                break;
            }
            clause_end += next_ch.len_utf8();
        }
        let clause = &text[byte_pos..clause_end];
        let calibrated_clause = calibrate_han_clause(clause, hotwords, pinyin, lm);
        out.push_str(&calibrated_clause);
        byte_pos = clause_end;
    }

    out
}

fn calibrate_han_clause(
    clause: &str,
    hotwords: &[HotwordEntry],
    pinyin: &CharPinyinMap,
    lm: &dyn LanguageModel,
) -> String {
    let chars: Vec<char> = clause.chars().collect();
    let n = chars.len();
    if n < MIN_HOTWORD_CHARS {
        return clause.to_owned();
    }

    let max_len = hotwords
        .iter()
        .map(|h| h.chars.len())
        .max()
        .unwrap_or(0)
        .min(n);

    let mut out = String::with_capacity(clause.len());
    let mut i = 0;
    while i < n {
        let mut chosen: Option<(&HotwordEntry, usize)> = None;
        for len in (MIN_HOTWORD_CHARS..=max_len.min(n - i)).rev() {
            let orig = &chars[i..i + len];
            if let Some(best) = pick_best_candidate(&chars, i, orig, hotwords, pinyin, lm) {
                chosen = Some((best, len));
                break;
            }
        }
        if let Some((entry, len)) = chosen {
            out.push_str(&entry.text);
            i += len;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn pick_best_candidate<'a>(
    clause: &[char],
    pos: usize,
    orig: &[char],
    hotwords: &'a [HotwordEntry],
    pinyin: &CharPinyinMap,
    lm: &dyn LanguageModel,
) -> Option<&'a HotwordEntry> {
    let len = orig.len();
    let orig_str: String = orig.iter().collect();
    let lm_available = !lm.is_empty();
    let orig_is_lm_word = lm_available && lm.log_prob(None, &orig_str).is_some();

    let left = &clause[pos.saturating_sub(CONTEXT_RADIUS)..pos];
    let right = &clause[pos + len..(pos + len + CONTEXT_RADIUS).min(clause.len())];
    let orig_score = if lm_available {
        score_local_window(left, orig, right, false, lm)
    } else {
        0.0
    };

    let mut best: Option<(&'a HotwordEntry, f64)> = None;
    for entry in hotwords {
        if entry.chars.len() != len {
            continue;
        }
        if entry.chars.as_slice() == orig {
            // 原片段本身就已经是热词：直接保留原词，不再尝试同音替换。
            return None;
        }

        let exact_match = pinyin.is_homophone(orig, &entry.chars, false);
        let fuzzy_match = !exact_match && pinyin.is_homophone(orig, &entry.chars, true);
        let near_match = !exact_match
            && !fuzzy_match
            && entry.tier == Tier::Explicit
            && len >= 3
            && !orig_is_lm_word
            && pinyin.is_near_homophone(orig, &entry.chars);
        if !exact_match && !fuzzy_match && !near_match {
            continue;
        }

        // 模糊音准入：仅用户显式词库允许；且 2 字词要求原片段不是语言模型已知词，防止误杀常见双字词。
        if fuzzy_match {
            if entry.tier != Tier::Explicit {
                continue;
            }
            if len == 2 && orig_is_lm_word {
                continue;
            }
        }

        // 自动联动的用户词/短语（Tier::UserWord）：2 字词要求原片段不是 LM 已知整词，
        // 避免把正常打出的双字词误改；3 字及以上允许靠上下文打分竞争。
        if entry.tier == Tier::UserWord && len == 2 && orig_is_lm_word {
            continue;
        }

        if !lm_available {
            // 无语言模型时的保守策略：显式词库全放行，用户联动词仅放行 3 字及以上。
            if entry.tier == Tier::UserWord && len < 3 {
                continue;
            }
            let priority = match (entry.tier, exact_match) {
                (Tier::Explicit, true) => 4.0,
                (Tier::Explicit, false) => 3.0,
                (Tier::UserWord, true) => 2.0,
                (Tier::UserWord, false) => 1.0,
            };
            if best.as_ref().is_none_or(|(_, s)| priority > *s) {
                best = Some((entry, priority));
            }
            continue;
        }

        let bonus = match (entry.tier, exact_match, len >= 3, orig_is_lm_word) {
            (Tier::Explicit, true, true, _) => 12.0,
            (Tier::Explicit, false, true, _) => 7.5,
            (Tier::Explicit, true, false, false) => 8.0,
            (Tier::Explicit, true, false, true) => 2.0,
            (Tier::Explicit, false, false, _) => 3.0,
            (Tier::UserWord, true, true, false) => 6.0,
            (Tier::UserWord, true, true, true) => 2.5,
            (Tier::UserWord, true, false, false) => 3.5,
            _ => continue,
        };

        let cand_score = score_local_window(left, &entry.chars, right, true, lm) + bonus;
        if cand_score > orig_score && best.as_ref().is_none_or(|(_, s)| cand_score > *s) {
            best = Some((entry, cand_score));
        }
    }

    best.map(|(entry, _)| entry)
}

/// 用局部 Viterbi 计算 `left + mid + right` 窗口的最佳语言模型对数概率。
/// 当 `force_mid_word == true` 时，允许把整段 `mid` 作为一个完整词节点（若 LM 不认识则给基准分）。
fn score_local_window(
    left: &[char],
    mid: &[char],
    right: &[char],
    force_mid_word: bool,
    lm: &dyn LanguageModel,
) -> f64 {
    struct Node {
        word: String,
        score: f64,
    }
    let mut chars = Vec::with_capacity(left.len() + mid.len() + right.len());
    chars.extend_from_slice(left);
    chars.extend_from_slice(mid);
    chars.extend_from_slice(right);
    let n = chars.len();
    let mid_start = left.len();
    let mid_end = left.len() + mid.len();

    let mut nodes: Vec<Node> = Vec::new();
    let mut ending: Vec<Vec<usize>> = vec![Vec::new(); n + 1];

    for start in 0..n {
        let predecessors: Vec<Option<usize>> = if start == 0 {
            vec![None]
        } else {
            ending[start].iter().copied().map(Some).collect()
        };
        if predecessors.is_empty() {
            continue;
        }
        let max_step = if force_mid_word && start == mid_start {
            MAX_TEXT_WORD_CHARS.max(mid.len()).min(n - start)
        } else {
            MAX_TEXT_WORD_CHARS.min(n - start)
        };

        for len in 1..=max_step {
            let is_forced_mid = force_mid_word && start == mid_start && start + len == mid_end;
            let word: String = chars[start..start + len].iter().collect();
            let mut best: Option<Node> = None;

            for &pred in &predecessors {
                let (prev_word, base) = match pred {
                    Some(idx) => (Some(nodes[idx].word.as_str()), nodes[idx].score),
                    None => (None, 0.0),
                };
                let log_prob = match lm.log_prob(prev_word, &word) {
                    Some(p) => p,
                    None if is_forced_mid => NEW_WORD_BASE_LOG_PROB,
                    None if len == 1 => UNKNOWN_CHAR_LOG_PROB,
                    None => continue,
                };
                let score = base + log_prob;
                if best.as_ref().is_none_or(|b| score > b.score) {
                    best = Some(Node {
                        word: word.clone(),
                        score,
                    });
                }
            }

            if let Some(node) = best {
                nodes.push(node);
                ending[start + len].push(nodes.len() - 1);
            }
        }
    }

    ending[n]
        .iter()
        .map(|&idx| nodes[idx].score)
        .fold(f64::NEG_INFINITY, f64::max)
}

#[cfg(test)]
mod version_tests {
    use super::normalize_dotted_versions;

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
    }
}
