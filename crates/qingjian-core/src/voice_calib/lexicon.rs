//! 语音专属词库解析：同时支持「纯热词（同音校准）」和「显式替换（错词 => 正词）」。

use std::collections::HashSet;

use crate::sentence::is_han;

/// 热词最小/最大字数。
pub const MIN_HOTWORD_CHARS: usize = 2;
pub const MAX_HOTWORD_CHARS: usize = 12;

/// 解析后的语音专属词库。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VoiceLexicon {
    /// 纯汉字热词（按同音/近音校准），保留写入顺序并去重。
    pub hotwords: Vec<String>,
    /// 英文专有词热词（含大写字母的专业词，用于大小写规范化）。
    pub ascii_hotwords: Vec<String>,
    /// 显式替换规则 `(wrong, right)`，按 `wrong` 字符长度降序排列。
    pub replacements: Vec<(String, String)>,
}

impl VoiceLexicon {
    /// 从词库文本解析：
    /// - 忽略空行与 `#` 注释行；
    /// - 含 `=>`、`->`、`→`、`\t` 或中文全角箭头（如 `＝＞`）的行按显式替换 `(错词, 正词)` 解析；
    /// - 2..=12 字纯汉字行作同音热词；2..=24 字符且含大写字母的英文词作大小写规范热词。
    pub fn parse(source: &str) -> Self {
        let mut hotwords = Vec::new();
        let mut seen_hotwords = HashSet::new();
        let mut ascii_hotwords = Vec::new();
        let mut seen_ascii = HashSet::new();
        let mut replacements: Vec<(String, String)> = Vec::new();
        let mut seen_wrong = HashSet::new();

        for raw_line in source.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((wrong, right)) = split_replacement(line) {
                if !wrong.is_empty()
                    && !right.is_empty()
                    && wrong != right
                    && seen_wrong.insert(wrong.to_owned())
                {
                    replacements.push((wrong.to_owned(), right.to_owned()));
                }
                continue;
            }
            let count = line.chars().count();
            if (MIN_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&count)
                && line.chars().all(is_han)
                && seen_hotwords.insert(line.to_owned())
            {
                hotwords.push(line.to_owned());
            } else if is_ascii_proper_noun(line) && seen_ascii.insert(line.to_ascii_lowercase()) {
                ascii_hotwords.push(line.to_owned());
            }
        }

        // 长错词优先匹配，避免短规则先截断长规则。
        replacements.sort_by(|a, b| {
            b.0.chars()
                .count()
                .cmp(&a.0.chars().count())
                .then_with(|| a.0.cmp(&b.0))
        });

        Self {
            hotwords,
            ascii_hotwords,
            replacements,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hotwords.is_empty() && self.ascii_hotwords.is_empty() && self.replacements.is_empty()
    }

    /// 把单条自定义短语文本（可包含多行或单行，支持热词与 `错词 => 正词`）并入当前词库。
    pub fn extend_from_phrase_text(&mut self, source: &str) {
        let parsed = Self::parse(source);
        if parsed.is_empty() {
            return;
        }
        for word in parsed.hotwords {
            if !self.hotwords.contains(&word) {
                self.hotwords.push(word);
            }
        }
        for word in parsed.ascii_hotwords {
            if !self
                .ascii_hotwords
                .iter()
                .any(|w| w.eq_ignore_ascii_case(&word))
            {
                self.ascii_hotwords.push(word);
            }
        }
        let mut changed = false;
        for (wrong, right) in parsed.replacements {
            if !self.replacements.iter().any(|(w, _)| w == &wrong) {
                self.replacements.push((wrong, right));
                changed = true;
            }
        }
        if changed {
            self.replacements.sort_by(|a, b| {
                b.0.chars()
                    .count()
                    .cmp(&a.0.chars().count())
                    .then_with(|| a.0.cmp(&b.0))
            });
        }
    }

    /// 导出供支持原生热词的离线模型（如 Qwen3-ASR）注入的热词列表，自动过滤虚词片段并限制条数。
    pub fn prompt_hotwords(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        for (_, right) in &self.replacements {
            push_prompt_hotword(&mut out, right, limit);
        }
        for word in &self.hotwords {
            push_prompt_hotword(&mut out, word, limit);
        }
        for word in &self.ascii_hotwords {
            push_prompt_hotword(&mut out, word, limit);
        }
        out
    }
}

pub(crate) fn push_prompt_hotword(out: &mut Vec<String>, word: &str, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let cleaned = word.replace([',', '\0', '\r', '\n'], "");
    let trimmed = cleaned.trim();
    let count = trimmed.chars().count();
    if !(MIN_HOTWORD_CHARS..=16).contains(&count) || is_noisy_hotword_fragment(trimmed) {
        return;
    }
    if !out
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        out.push(trimmed.to_owned());
    }
}

fn is_noisy_hotword_fragment(word: &str) -> bool {
    const EDGE_PARTICLES: [char; 8] = ['的', '了', '和', '与', '在', '是', '着', '过'];
    let chars: Vec<char> = word.chars().collect();
    if chars.len() <= 4
        && (EDGE_PARTICLES.contains(&chars[0]) || EDGE_PARTICLES.contains(&chars[chars.len() - 1]))
    {
        return true;
    }
    false
}

fn is_ascii_proper_noun(word: &str) -> bool {
    (2..=24).contains(&word.len())
        && word.is_ascii()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && word.bytes().any(|b| b.is_ascii_uppercase())
}

fn trim_rule_edge_punct(text: &str) -> &str {
    text.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '。' | '，' | '！' | '？' | '；' | '：' | '、' | '.' | ',' | '!' | '?' | ';' | ':'
            )
    })
}

fn split_replacement(line: &str) -> Option<(&str, &str)> {
    for sep in ["=>", "->", "→", "\t", "＝＞", "－＞", "＝>", "=＞"] {
        if let Some((left, right)) = line.split_once(sep) {
            let left = trim_rule_edge_punct(left);
            let right = trim_rule_edge_punct(right);
            if !left.is_empty() && !right.is_empty() {
                return Some((left, right));
            }
            return None;
        }
    }
    None
}
