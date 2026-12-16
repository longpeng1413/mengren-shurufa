//! 学习语言设置列表（依赖内核多语言文案表）。

use crate::i18n::tr;

use qingjian_ipc::candidate::LEARNING_LANGUAGE_OFF;

/// 设置里列的学习语言：配置写法与界面名（随界面语言），按这个顺序列出；最后一项是不显示译文。
pub fn learning_languages() -> [(&'static str, &'static str); 6] {
    [
        ("en", tr("languages.en")),
        ("ja", tr("languages.ja")),
        ("es", tr("languages.es")),
        ("vi", tr("languages.vi")),
        ("de", tr("languages.de")),
        (LEARNING_LANGUAGE_OFF, tr("languages.off")),
    ]
}

#[cfg(test)]
mod tests {
    use qingjian_ipc::candidate::Language;

    use super::*;

    #[test]
    fn learning_languages_parse_except_off() {
        let languages = learning_languages();
        let (off, rest) = languages.split_last().unwrap();
        assert_eq!(off.0, LEARNING_LANGUAGE_OFF);
        for (code, _) in rest {
            assert_eq!(code.parse::<Language>().unwrap().code(), *code);
        }
    }
}
