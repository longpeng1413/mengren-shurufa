//! 豆包 Seed-ASR 2.0 原生热词清洗、序列化与参数拒绝降级判定。

use std::collections::HashSet;

use serde::Serialize;
use serde_json::{Value, json};

use crate::VoiceError;

pub const MAX_HOTWORD_CHARS: usize = 20;
pub const MAX_HOTWORD_COUNT: usize = 50;
pub const MAX_CONTEXT_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotwordCorpus {
    context_json: String,
}

#[derive(Serialize)]
struct ContextPayload<'a> {
    hotwords: &'a [HotwordEntry<'a>],
}

#[derive(Serialize)]
struct HotwordEntry<'a> {
    word: &'a str,
}

impl HotwordCorpus {
    pub fn from_raw(raw_words: &[String]) -> Option<Self> {
        let mut seen = HashSet::new();
        let mut words = Vec::new();
        for raw in raw_words {
            let cleaned = clean_hotword(raw);
            if cleaned.is_empty()
                || !qingjian_core::is_meaningful_voice_text(&cleaned)
                || cleaned.chars().count() > MAX_HOTWORD_CHARS
            {
                continue;
            }
            if !seen.insert(cleaned.to_ascii_lowercase()) {
                continue;
            }
            words.push(cleaned);
            if words.len() >= MAX_HOTWORD_COUNT {
                break;
            }
        }
        while !words.is_empty() {
            let entries: Vec<HotwordEntry<'_>> =
                words.iter().map(|word| HotwordEntry { word }).collect();
            let Ok(context_json) = serde_json::to_string(&ContextPayload { hotwords: &entries })
            else {
                return None;
            };
            if context_json.len() <= MAX_CONTEXT_BYTES {
                return Some(Self { context_json });
            }
            words.pop();
        }
        None
    }

    pub fn as_context_json(&self) -> &str {
        &self.context_json
    }

    pub fn to_corpus_value(&self) -> Value {
        json!({ "context": self.as_context_json() })
    }
}

pub fn is_corpus_param_rejection(error: &VoiceError) -> bool {
    matches!(
        error,
        VoiceError::Server {
            code: 45_000_001,
            ..
        } | VoiceError::Rejected(400)
    )
}

fn clean_hotword(raw: &str) -> String {
    let stripped: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{FEFF}'))
        .collect();
    let mut collapsed = String::with_capacity(stripped.len());
    for part in stripped.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(part);
    }
    collapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_words(corpus: &HotwordCorpus) -> Vec<String> {
        let parsed: Value = serde_json::from_str(corpus.as_context_json()).unwrap();
        parsed["hotwords"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["word"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn serializes_chinese_english_and_technical_hotwords() {
        let raw = vec![
            "猛人输入法".to_owned(),
            "Qwen3-ASR".to_owned(),
            "C++".to_owned(),
            "v0.6.11".to_owned(),
        ];
        let corpus = HotwordCorpus::from_raw(&raw).unwrap();
        assert_eq!(
            decode_words(&corpus),
            vec!["猛人输入法", "Qwen3-ASR", "C++", "v0.6.11"]
        );
        let value = corpus.to_corpus_value();
        assert_eq!(value["context"].as_str(), Some(corpus.as_context_json()));
    }

    #[test]
    fn escapes_quotes_and_backslashes_safely() {
        let raw = vec![r#"say "hi"\path"#.to_owned()];
        let corpus = HotwordCorpus::from_raw(&raw).unwrap();
        assert_eq!(decode_words(&corpus), vec![r#"say "hi"\path"#]);
    }

    #[test]
    fn filters_empty_whitespace_punctuation_and_control_chars() {
        let raw = vec![
            String::new(),
            "   \t\r\n ".to_owned(),
            "。。。".to_owned(),
            "---!?".to_owned(),
            "\u{0000}\u{0007}\u{001F}".to_owned(),
            "A\u{0007}B\u{0000}C".to_owned(),
        ];
        let corpus = HotwordCorpus::from_raw(&raw).unwrap();
        assert_eq!(decode_words(&corpus), vec!["ABC"]);

        assert!(HotwordCorpus::from_raw(&["   ".to_owned(), "。。。".to_owned()]).is_none());
    }

    #[test]
    fn strips_zero_width_chars_and_collapses_whitespace() {
        let raw = vec!["\u{200B}  Qwen3\u{3000}\u{200D}  ASR \u{FEFF}\u{200F}".to_owned()];
        let corpus = HotwordCorpus::from_raw(&raw).unwrap();
        assert_eq!(decode_words(&corpus), vec!["Qwen3 ASR"]);
    }

    #[test]
    fn deduplicates_ascii_case_insensitively_preserving_first_casing() {
        let raw = vec![
            "SeedASR".to_owned(),
            "seedasr".to_owned(),
            "SEEDASR".to_owned(),
            "Qwen3".to_owned(),
            "qwen3".to_owned(),
        ];
        let corpus = HotwordCorpus::from_raw(&raw).unwrap();
        assert_eq!(decode_words(&corpus), vec!["SeedASR", "Qwen3"]);
    }

    #[test]
    fn enforces_20_char_limit_without_truncating() {
        let exactly_20 = "甲".repeat(MAX_HOTWORD_CHARS);
        let over_21 = "乙".repeat(MAX_HOTWORD_CHARS + 1);
        let raw = vec![exactly_20.clone(), over_21];
        let corpus = HotwordCorpus::from_raw(&raw).unwrap();
        assert_eq!(decode_words(&corpus), vec![exactly_20]);
    }

    #[test]
    fn enforces_50_count_limit_and_1024_byte_tail_trimming() {
        let many_short: Vec<String> = (0..65).map(|i| format!("w{i}")).collect();
        let corpus_short = HotwordCorpus::from_raw(&many_short).unwrap();
        let words_short = decode_words(&corpus_short);
        assert_eq!(words_short.len(), MAX_HOTWORD_COUNT);
        assert_eq!(words_short.first().map(String::as_str), Some("w0"));
        assert_eq!(words_short.last().map(String::as_str), Some("w49"));

        let many_long: Vec<String> = (0..MAX_HOTWORD_COUNT)
            .map(|i| format!("猛人热词第{i:02}号专业术语测试词"))
            .collect();
        let corpus_long = HotwordCorpus::from_raw(&many_long).unwrap();
        assert!(corpus_long.as_context_json().len() <= MAX_CONTEXT_BYTES);
        let kept = decode_words(&corpus_long);
        assert!(!kept.is_empty());
        assert!(kept.len() < MAX_HOTWORD_COUNT);
        assert_eq!(kept[0], many_long[0]);
        assert_eq!(kept[kept.len() - 1], many_long[kept.len() - 1]);
    }

    #[test]
    fn parameter_rejection_matches_only_45000001_and_http_400() {
        assert!(is_corpus_param_rejection(&VoiceError::Server {
            code: 45_000_001,
            message: "invalid request".to_owned(),
        }));
        assert!(is_corpus_param_rejection(&VoiceError::Rejected(400)));

        for other in [
            VoiceError::Rejected(401),
            VoiceError::Rejected(403),
            VoiceError::Rejected(429),
            VoiceError::Rejected(500),
            VoiceError::Server {
                code: 45_000_002,
                message: "silent".to_owned(),
            },
            VoiceError::Server {
                code: 55_000_031,
                message: "busy".to_owned(),
            },
            VoiceError::Timeout(8000),
            VoiceError::Connect("reset".to_owned()),
            VoiceError::Closed,
            VoiceError::Protocol("bad"),
        ] {
            assert!(!is_corpus_param_rejection(&other), "{other}");
        }
    }
}
