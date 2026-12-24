//! 语音专属词库解析：同时支持「纯热词（同音校准）」和「显式替换（错词 => 正词）」，
//! 并统一提供 ASR Prompt 热词门禁、用户词防毒过滤与自学习规则质量过滤。

use std::collections::HashSet;

use crate::sentence::is_han;

/// 同音校准热词最小/最大字数。
pub const MIN_HOTWORD_CHARS: usize = 2;
pub const MAX_HOTWORD_CHARS: usize = 12;

/// 注入 ASR Prompt 的单个热词长度范围（对齐工业规范：2..=10 字符）。
pub const MIN_PROMPT_HOTWORD_CHARS: usize = 2;
pub const MAX_PROMPT_HOTWORD_CHARS: usize = 10;

/// ASR Prompt 热词首尾禁止出现的虚词/功能词（防止碎片占坑或诱发回声）。
const PROMPT_EDGE_PARTICLES: [char; 28] = [
    '的', '地', '得', '了', '着', '过', '和', '与', '及', '或', '是', '在', '把', '被', '给', '对',
    '从', '向', '将', '让', '叫', '就', '也', '都', '还', '又', '再', '才',
];

/// `user-words.tsv` 同音联动候选首尾禁止出现的虚词/助词/介词/高频修饰词。
const USER_WORD_EDGE_PARTICLES: [char; 34] = [
    '的', '地', '得', '了', '着', '过', '和', '与', '及', '或', '是', '在', '把', '被', '给', '对',
    '从', '向', '将', '让', '叫', '就', '也', '都', '还', '又', '再', '才', '很', '太', '真', '好',
    '这', '那',
];

/// 自学习规则共同首字禁用的纯孤立结构助词/量词（仅 `'的'` 做单侧拦截；`'得'/'了'/'着'/'个'` 仅共同首字拦截，
/// 不禁用 `'地'`/`'过'`，从而保住 `第方 => 地方`、`地指 => 地址`、`国旅 => 过滤`、`哥人 => 个人`、`老姐 => 了解` 等合法实词）。
const LEARNED_COMMON_PREFIX_STOP: [char; 5] = ['的', '得', '了', '着', '个'];

/// 自学习规则共同尾字禁用的纯虚词尾巴（放行 `直得 => 值得`、`决得 => 觉得`、`机地 => 基地`、`保和 => 饱和`、`残与 => 参与`、`社及 => 涉及`）。
const LEARNED_COMMON_SUFFIX_STOP: [char; 3] = ['的', '了', '着'];

/// 常见高频 2 字母真实英文缩写，绝不作为自学习规则左侧错词入库。
pub(crate) const PROTECTED_TWO_LETTER_ASCII: [&str; 26] = [
    "ai", "ok", "ui", "ux", "os", "ip", "id", "tv", "pc", "vr", "ar", "it", "pr", "hr", "pm", "qa",
    "ci", "cd", "db", "js", "ts", "go", "vs", "qq", "wx", "io",
];

pub(crate) fn is_protected_two_letter_ascii(word: &str) -> bool {
    word.len() == 2
        && word.is_ascii()
        && PROTECTED_TWO_LETTER_ASCII
            .iter()
            .any(|&p| p.eq_ignore_ascii_case(word))
}

/// 解析后的语音专属词库。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VoiceLexicon {
    /// 纯汉字热词（按同音/近音校准），保留写入顺序并去重。
    pub hotwords: Vec<String>,
    /// 英文专有词热词（含大写字母的专业词，用于大小写规范化）。
    pub ascii_hotwords: Vec<String>,
    /// 中英/中数混排专名热词（如 `UU远程`、`K线`、`B站`，用于注入 ASR Prompt）。
    pub mixed_hotwords: Vec<String>,
    /// 显式替换规则 `(wrong, right)`，按 `wrong` 字符长度降序排列。
    pub replacements: Vec<(String, String)>,
}

impl VoiceLexicon {
    /// 从词库文本解析：
    /// - 忽略空行与 `#` 注释行；
    /// - 含 `=>`、`->`、`→`、`\t` 或中文全角箭头（如 `＝＞`）的行按显式替换 `(错词, 正词)` 解析；
    /// - 2..=12 字纯汉字行作同音热词；2..=24 字符且含大写字母的英文词作大小写规范热词；
    /// - 2..=10 字符的中英/中数混排专名作 Prompt 热词。
    pub fn parse(source: &str) -> Self {
        let mut hotwords = Vec::new();
        let mut seen_hotwords = HashSet::new();
        let mut ascii_hotwords = Vec::new();
        let mut seen_ascii = HashSet::new();
        let mut mixed_hotwords = Vec::new();
        let mut seen_mixed = HashSet::new();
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
            } else if is_mixed_proper_noun(line) && seen_mixed.insert(line.to_ascii_lowercase()) {
                mixed_hotwords.push(line.to_owned());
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
            mixed_hotwords,
            replacements,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hotwords.is_empty()
            && self.ascii_hotwords.is_empty()
            && self.mixed_hotwords.is_empty()
            && self.replacements.is_empty()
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
        for word in parsed.mixed_hotwords {
            if !self
                .mixed_hotwords
                .iter()
                .any(|w| w.eq_ignore_ascii_case(&word))
            {
                self.mixed_hotwords.push(word);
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

    /// 仅把短语文本中的显式替换规则（`错词 => 正词`）并入当前词库，不把普通打字短语当成纯热词。
    pub fn extend_replacements_from_phrase_text(&mut self, source: &str) {
        let parsed = Self::parse(source);
        if parsed.replacements.is_empty() {
            return;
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
        for word in &self.mixed_hotwords {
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
    if !(MIN_PROMPT_HOTWORD_CHARS..=MAX_PROMPT_HOTWORD_CHARS).contains(&count)
        || is_noisy_prompt_hotword(trimmed)
    {
        return;
    }
    if !out
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        out.push(trimmed.to_owned());
    }
}

/// 词首或词尾包含虚词的片段不宜注入 ASR Prompt。
pub(crate) fn is_noisy_prompt_hotword(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    let last = chars.next_back().unwrap_or(first);
    PROMPT_EDGE_PARTICLES.contains(&first) || PROMPT_EDGE_PARTICLES.contains(&last)
}

/// `user-words.tsv` 中首尾带虚词/助词/介词/指示副词的碎片不得进入同音校准候选表。
pub(crate) fn is_noisy_user_word(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    let last = chars.next_back().unwrap_or(first);
    USER_WORD_EDGE_PARTICLES.contains(&first) || USER_WORD_EDGE_PARTICLES.contains(&last)
}

/// 校验一条自动学习到的语音纠错规则是否满足质量门禁（Core 与 `qingjian-learning` 共用）。
/// 放行合法的尾字改错（如 `走的 => 走底`、`本级 => 本机`、`交易时 => 交易是`），
/// 拦截单字规则、含标点/纯数字垃圾、纯虚词片段以及共享虚词首尾的跨词碎片。
pub fn is_valid_learned_rule(wrong: &str, right: &str) -> bool {
    let wrong = wrong.trim();
    let right = right.trim();
    if wrong.is_empty() || right.is_empty() || wrong == right {
        return false;
    }
    if is_protected_two_letter_ascii(wrong) {
        return false;
    }
    if wrong.contains("  ") || right.contains("  ") {
        return false;
    }
    let wrong_chars: Vec<char> = wrong.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    if !(MIN_PROMPT_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&wrong_chars.len())
        || !(MIN_PROMPT_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&right_chars.len())
    {
        return false;
    }
    let allowed = |c: char| is_han(c) || c.is_ascii_alphanumeric() || c == ' ';
    if !wrong_chars.iter().all(|&c| allowed(c)) || !right_chars.iter().all(|&c| allowed(c)) {
        return false;
    }
    if !wrong_chars
        .iter()
        .any(|&c| is_han(c) || c.is_ascii_alphabetic())
        || !right_chars
            .iter()
            .any(|&c| is_han(c) || c.is_ascii_alphabetic())
    {
        return false;
    }
    // 纯虚词组合无纠错价值
    if wrong_chars
        .iter()
        .all(|c| PROMPT_EDGE_PARTICLES.contains(c))
        || right_chars
            .iter()
            .all(|c| PROMPT_EDGE_PARTICLES.contains(c))
    {
        return false;
    }
    // 首字：仅 `'的'` 做单侧拦截；`'得'/'了'/'着'/'个'` 仅在共同首字时拦截，防止误杀 `第方 => 地方`、`哥人 => 个人`、`老姐 => 了解`
    if wrong_chars[0] == '的'
        || right_chars[0] == '的'
        || (wrong_chars[0] == right_chars[0]
            && LEARNED_COMMON_PREFIX_STOP.contains(&wrong_chars[0]))
    {
        return false;
    }
    // 尾字：共同虚词尾、右词以 `'的'` 结尾（防 `走底 => 走的`）、以及 3+ 字左词以 `'的'/'了'/'着'` 结尾（拦 `级别了 => 级别乐`）；
    // 同时放行 `走的 => 走底`、`快了 => 快乐`、`可了 => 可乐`、`客老得 => 克劳德`、`道得 => 道德`、`直得 => 值得`、`决得 => 觉得`
    let last_w = wrong_chars[wrong_chars.len() - 1];
    let last_r = right_chars[right_chars.len() - 1];
    if (last_w == last_r && LEARNED_COMMON_SUFFIX_STOP.contains(&last_w))
        || last_r == '的'
        || (wrong_chars.len() >= 3 && matches!(last_w, '的' | '了' | '着'))
    {
        return false;
    }
    true
}

pub(crate) fn is_learned_prefix_stop(ch: char) -> bool {
    LEARNED_COMMON_PREFIX_STOP.contains(&ch)
}

fn is_ascii_proper_noun(word: &str) -> bool {
    (2..=24).contains(&word.len())
        && word.is_ascii()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && word.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_mixed_proper_noun(word: &str) -> bool {
    let count = word.chars().count();
    if !(MIN_PROMPT_HOTWORD_CHARS..=MAX_PROMPT_HOTWORD_CHARS).contains(&count) {
        return false;
    }
    let has_han = word.chars().any(is_han);
    let has_ascii = word.chars().any(|c| c.is_ascii_alphanumeric());
    has_han
        && has_ascii
        && word
            .chars()
            .all(|c| is_han(c) || c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !is_noisy_prompt_hotword(word)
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
