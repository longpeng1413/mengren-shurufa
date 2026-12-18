//! 阶段 B：非锁定纯汉字片段的同音热词校准，结合词边界护栏与整子句语言模型校验防误杀。

use std::collections::HashSet;

use crate::sentence::{
    LanguageModel, is_han, score_han_clause, segment_clause_spans, splits_segmented_word,
};

use super::super::CharPinyinMap;
use super::super::lexicon::{
    MAX_HOTWORD_CHARS, MIN_HOTWORD_CHARS, VoiceLexicon, is_noisy_prompt_hotword, is_noisy_user_word,
};

/// 未进静态语言模型的新专有词先验分：计入真实插值语言模型对已知词的双向回退折扣（`2 * ln(0.2) ≈ -3.22`），
/// 严格低于真实常见整词（`-7 ~ -15`），同时显著高于碎裂单字流（`-18 ~ -55`），消除 OOV 回退占优偏差。
const NEW_WORD_BASE_LOG_PROB: f64 = -15.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    UserWord = 0,
    Explicit = 1,
}

#[derive(Debug, Clone)]
pub(super) struct HotwordEntry {
    chars: Vec<char>,
    text: String,
    tier: Tier,
}

enum MatchDecision<'a> {
    KeepExact,
    Replace(&'a HotwordEntry),
}

pub(super) fn collect_hotwords(
    lexicon: &VoiceLexicon,
    extra_hotwords: &[String],
    blocked_wrongs: &HashSet<&str>,
    use_user_words: bool,
) -> Vec<HotwordEntry> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for word in &lexicon.hotwords {
        if !blocked_wrongs.contains(word.as_str()) && seen.insert(word.clone()) {
            out.push(HotwordEntry {
                chars: word.chars().collect(),
                text: word.clone(),
                tier: Tier::Explicit,
            });
        }
    }
    // 显式 `wrong => right` 中的合法纯汉字正词也作为显式热词参与同音校准（如 `周的级别`/`轴的级别` -> `走底级别`）。
    for (_, right) in &lexicon.replacements {
        let len = right.chars().count();
        if (MIN_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&len)
            && right.chars().all(is_han)
            && !is_noisy_prompt_hotword(right)
            && seen.insert(right.clone())
        {
            out.push(HotwordEntry {
                chars: right.chars().collect(),
                text: right.clone(),
                tier: Tier::Explicit,
            });
        }
    }
    if use_user_words {
        for word in extra_hotwords {
            let len = word.chars().count();
            if (MIN_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&len)
                && word.chars().all(is_han)
                && !blocked_wrongs.contains(word.as_str())
                && !is_noisy_user_word(word)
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

pub(super) fn apply_homophone_hotwords(
    text: &str,
    locked_ranges: &[(usize, usize)],
    hotwords: &[HotwordEntry],
    pinyin: &CharPinyinMap,
    lm: &dyn LanguageModel,
) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(text.len());
    let mut out_locked = Vec::with_capacity(locked_ranges.len());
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
            let out_start = out.len();
            out.push_str(&text[byte_pos..end]);
            out_locked.push((out_start, out.len()));
            byte_pos = end;
            continue;
        }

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
        calibrate_han_clause(clause, hotwords, pinyin, lm, &mut out, &mut out_locked);
        byte_pos = clause_end;
    }

    (out, out_locked)
}

fn calibrate_han_clause(
    clause: &str,
    hotwords: &[HotwordEntry],
    pinyin: &CharPinyinMap,
    lm: &dyn LanguageModel,
    out: &mut String,
    out_locked: &mut Vec<(usize, usize)>,
) {
    let chars: Vec<char> = clause.chars().collect();
    let n = chars.len();
    if n < MIN_HOTWORD_CHARS {
        out.push_str(clause);
        return;
    }

    let max_len = hotwords
        .iter()
        .map(|h| h.chars.len())
        .max()
        .unwrap_or(0)
        .min(n);
    if max_len < MIN_HOTWORD_CHARS {
        out.push_str(clause);
        return;
    }

    let lm_available = !lm.is_empty();
    let (orig_spans, orig_score) = if lm_available {
        match segment_clause_spans(&chars, lm) {
            Some(seg) => seg,
            None => (Vec::new(), score_han_clause(&chars, None, lm)),
        }
    } else {
        (Vec::new(), 0.0)
    };

    let mut i = 0;
    while i < n {
        let mut decision: Option<(MatchDecision<'_>, usize)> = None;
        for len in (MIN_HOTWORD_CHARS..=max_len.min(n - i)).rev() {
            if let Some(found) = pick_best_candidate(
                &chars,
                i,
                len,
                &orig_spans,
                orig_score,
                hotwords,
                pinyin,
                lm,
            ) {
                decision = Some((found, len));
                break;
            }
        }
        match decision {
            Some((MatchDecision::KeepExact, len)) => {
                let start = out.len();
                for &ch in &chars[i..i + len] {
                    out.push(ch);
                }
                out_locked.push((start, out.len()));
                i += len;
            }
            Some((MatchDecision::Replace(entry), len)) => {
                let start = out.len();
                out.push_str(&entry.text);
                out_locked.push((start, out.len()));
                i += len;
            }
            None => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn pick_best_candidate<'a>(
    clause: &[char],
    pos: usize,
    len: usize,
    orig_spans: &[(usize, usize)],
    orig_score: f64,
    hotwords: &'a [HotwordEntry],
    pinyin: &CharPinyinMap,
    lm: &dyn LanguageModel,
) -> Option<MatchDecision<'a>> {
    let orig = &clause[pos..pos + len];
    // 原片段本身精确命中显式热词：整词原样保留，外层必须直接 `i += len` 跳过。
    if hotwords
        .iter()
        .any(|entry| entry.tier == Tier::Explicit && entry.chars.as_slice() == orig)
    {
        return Some(MatchDecision::KeepExact);
    }

    // 词边界护栏：禁止同音替换拦腰切开原句 LM 最优分词的多字整词。
    if splits_segmented_word(orig_spans, pos, pos + len) {
        return None;
    }

    let orig_str: String = orig.iter().collect();
    let lm_available = !lm.is_empty();
    let orig_is_lm_word = lm_available
        && (lm.log_prob(Some(""), &orig_str).is_some() || lm.log_prob(None, &orig_str).is_some());

    let mut best: Option<(&'a HotwordEntry, f64)> = None;
    let mut cand_clause = Vec::with_capacity(clause.len());

    for entry in hotwords {
        if entry.chars.len() != len || entry.chars.as_slice() == orig {
            continue;
        }

        let (exact_match, fuzzy_match, near_match) = match entry.tier {
            Tier::UserWord => {
                // 自动用户词：仅允许主读音精确同音，且严禁替换原句已是 LM 认识整词的片段。
                if orig_is_lm_word || !pinyin.is_primary_homophone(orig, &entry.chars) {
                    continue;
                }
                (true, false, false)
            }
            Tier::Explicit => {
                let exact = pinyin.is_homophone(orig, &entry.chars, false);
                let fuzzy = !exact && pinyin.is_homophone(orig, &entry.chars, true);
                let near = !exact
                    && !fuzzy
                    && len >= 3
                    && !orig_is_lm_word
                    && pinyin.is_near_homophone(orig, &entry.chars);
                if !exact && !fuzzy && !near {
                    continue;
                }
                if fuzzy && len == 2 && orig_is_lm_word {
                    continue;
                }
                (exact, fuzzy, near)
            }
        };

        if !lm_available {
            if entry.tier == Tier::UserWord && len < 3 {
                continue;
            }
            let priority = match (entry.tier, exact_match, fuzzy_match, near_match) {
                (Tier::Explicit, true, _, _) => 4.0,
                (Tier::Explicit, false, true, _) => 3.0,
                (Tier::Explicit, false, false, true) => 2.5,
                (Tier::UserWord, true, _, _) => 2.0,
                _ => continue,
            };
            if best.as_ref().is_none_or(|(_, s)| priority > *s) {
                best = Some((entry, priority));
            }
            continue;
        }

        let min_delta = match (entry.tier, exact_match, len >= 3, orig_is_lm_word) {
            (Tier::Explicit, true, true, false) => -1.5,
            (Tier::Explicit, true, true, true) => 0.0,
            (Tier::Explicit, false, true, false) => -0.5,
            (Tier::Explicit, false, true, true) => 1.5,
            (Tier::Explicit, true, false, false) => 0.0,
            (Tier::Explicit, true, false, true) => 1.5,
            (Tier::Explicit, false, false, false) => 1.0,
            (Tier::UserWord, true, true, false) => 1.5,
            (Tier::UserWord, true, false, false) => 2.5,
            _ => continue,
        };

        cand_clause.clear();
        cand_clause.extend_from_slice(&clause[..pos]);
        cand_clause.extend_from_slice(&entry.chars);
        cand_clause.extend_from_slice(&clause[pos + len..]);

        let cand_score = score_han_clause(
            &cand_clause,
            Some((pos, pos + len, NEW_WORD_BASE_LOG_PROB)),
            lm,
        );
        let delta = cand_score - orig_score;
        if delta > min_delta && best.as_ref().is_none_or(|(_, s)| delta > *s) {
            best = Some((entry, delta));
        }
    }

    best.map(|(entry, _)| MatchDecision::Replace(entry))
}
