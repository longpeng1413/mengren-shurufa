//! 设置的导出与导入（换电脑、备份用）：只搬设置，不带自定义短语（短语另有自己的导入导出）、云服务密钥
//! 与悬浮状态条在这台屏幕上的位置。导入前先当配置读一遍，读不通就不动现有文件。

use toml_edit::{DocumentMut, Item};

use super::Config;

use crate::i18n::tr_args;

/// 只属于这台电脑、导出时去掉、导入时保留本机原值的项（分节，键）；`custom_phrases` 是整张表。
const LOCAL: &[(&str, &str)] = &[
    ("predict", "api_key"),
    ("predict.question", "api_key"),
    ("voice", "api_key"),
    ("voice", "gemini_api_key"),
    ("predict.youdao", "secret"),
    ("status_bar", "x"),
    ("status_bar", "y"),
];

const PHRASES: &str = "custom_phrases";

/// 把配置文件的内容变成导出文件：注释与写法照旧，去掉短语、密钥与状态条位置。
pub fn export_settings(source: &str) -> Result<String, String> {
    let mut document = parse(source)?;
    document.remove(PHRASES);
    scrub_proxy_credentials(document.as_table_mut());
    for (section, key) in LOCAL {
        if let Some(table) = section_mut(&mut document, section, false) {
            table.remove(key);
        }
    }
    Ok(format!(
        "# 青简设置，在设置程序「高级」页导入；不含自定义短语、云服务密钥与状态条位置\n\n{document}"
    ))
}

/// 用导入的设置换掉现有配置：`current` 里的短语、密钥与状态条位置留着，其余照 `imported`。
/// 导入的内容读不成配置时报错，返回的新内容保证能读。
pub fn import_settings(current: &str, imported: &str) -> Result<String, String> {
    let mut document = parse(imported)?;
    toml::from_str::<Config>(imported)
        .map_err(|e| tr_args("settings_file.invalid", &[("error", &e.message())]))?;
    let current = parse(current)?;
    document.remove(PHRASES);
    scrub_proxy_credentials(document.as_table_mut());
    restore_local_proxy_credentials(document.as_table_mut(), current.as_table());
    if let Some(phrases) = current.get(PHRASES) {
        document.insert(PHRASES, phrases.clone());
    }
    for (section, key) in LOCAL {
        if let Some(table) = section_mut(&mut document, section, false) {
            table.remove(key);
        }
        let kept = section
            .split('.')
            .try_fold(
                current.as_table() as &dyn toml_edit::TableLike,
                |table, part| table.get(part)?.as_table_like(),
            )
            .and_then(|table| table.get(key))
            .cloned();
        if let Some(value) = kept
            && let Some(table) = section_mut(&mut document, section, true)
        {
            table.insert(key, value);
        }
    }
    let merged = document.to_string();
    toml::from_str::<Config>(&merged)
        .map_err(|e| tr_args("settings_file.merge_failed", &[("error", &e.message())]))?;
    Ok(merged)
}

fn section_mut<'a>(
    document: &'a mut DocumentMut,
    section: &str,
    create: bool,
) -> Option<&'a mut dyn toml_edit::TableLike> {
    section.split('.').try_fold(
        document.as_table_mut() as &mut dyn toml_edit::TableLike,
        |table, part| {
            if create && !table.contains_key(part) {
                table.insert(part, Item::Table(toml_edit::Table::new()));
            }
            table.get_mut(part)?.as_table_like_mut()
        },
    )
}

fn scrub_proxy_credentials(table: &mut dyn toml_edit::TableLike) {
    for (key, item) in table.iter_mut() {
        if key.get() == "proxy"
            && let Some(proxy) = item.as_str()
            && proxy.contains('@')
        {
            *item = strip_proxy_userinfo(proxy).map_or(Item::None, toml_edit::value);
        }
        if let Some(nested) = item.as_table_like_mut() {
            scrub_proxy_credentials(nested);
        }
    }
}

fn restore_local_proxy_credentials(
    imported: &mut dyn toml_edit::TableLike,
    local: &dyn toml_edit::TableLike,
) {
    for (key, item) in imported.iter_mut() {
        let Some(original) = local.get(key.get()) else {
            continue;
        };
        if key.get() == "proxy"
            && let (Some(endpoint), Some(credential)) = (item.as_str(), original.as_str())
            && credential.contains('@')
            && strip_proxy_userinfo(credential).as_deref() == Some(endpoint)
        {
            *item = original.clone();
        } else if let (Some(nested), Some(current)) =
            (item.as_table_like_mut(), original.as_table_like())
        {
            restore_local_proxy_credentials(nested, current);
        }
    }
}

fn parse(source: &str) -> Result<DocumentMut, String> {
    source
        .parse::<DocumentMut>()
        .map_err(|e| tr_args("settings_file.unreadable", &[("error", &e.message())]))
}

#[cfg(feature = "predict")]
fn strip_proxy_userinfo(proxy: &str) -> Option<String> {
    qingjian_predict::proxy::without_userinfo(proxy)
}

#[cfg(not(feature = "predict"))]
fn strip_proxy_userinfo(proxy: &str) -> Option<String> {
    let proxy = proxy.trim();
    if !proxy.contains('@') {
        return Some(proxy.to_owned());
    }
    let (scheme, rest) = proxy
        .split_once("://")
        .map_or(("http", proxy), |(s, r)| (s, r));
    let (_, host) = rest.rsplit_once('@')?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

#[cfg(test)]
mod tests {
    use super::{export_settings, import_settings};

    const HERE: &str = "# 我的注释\n[general]\npage_size = 5\n\n[predict]\napi_key = \"sk-here\"\n\n[status_bar]\nx = 10\ny = 20\n\n[[custom_phrases]]\ncode = \"dz\"\ntext = \"地址\"\n";

    #[test]
    fn provider_secrets_remain_local_when_transferring_settings() {
        let current = r#"
[predict.question]
api_key = "fixture-question"
[predict.youdao]
secret = "fixture-youdao"
[voice]
api_key = "fixture-voice"
"#;
        let exported = export_settings(current).expect("export settings");
        assert!(!exported.contains("fixture-"));
        let imported = import_settings(current, &exported).expect("import settings");
        for value in ["fixture-question", "fixture-youdao", "fixture-voice"] {
            assert!(imported.contains(value));
        }
    }

    #[test]
    fn proxy_credentials_are_removed_from_settings_transfer() {
        let config = r#"
[predict]
proxy = "https://fixture:test@example.invalid:8443"
[predict.question]
proxy = "socks5://fixture:test@example.invalid:1080"
"#;
        let exported = export_settings(config).expect("export settings");
        let imported = import_settings("", config).expect("import settings");
        let restored = import_settings(config, &exported).expect("restore local settings");
        assert_eq!(restored.matches("fixture:test").count(), 2);
        for text in [exported, imported] {
            assert!(!text.contains("fixture:test"));
            assert!(text.contains("example.invalid:8443"));
            assert!(text.contains("example.invalid:1080"));
        }
    }

    #[test]
    fn export_drops_phrases_secrets_and_screen_positions() {
        let exported = export_settings(HERE).unwrap();
        assert!(exported.contains("# 我的注释"));
        assert!(exported.contains("page_size = 5"));
        for gone in ["sk-here", "x = 10", "custom_phrases", "地址"] {
            assert!(!exported.contains(gone), "{gone}");
        }
    }

    #[test]
    fn import_keeps_local_phrases_secrets_and_positions() {
        let other = "[general]\npage_size = 7\n\n[predict]\napi_key = \"sk-other\"\n\n[[custom_phrases]]\ncode = \"ee\"\ntext = \"：\"\n";
        let merged = import_settings(HERE, other).unwrap();
        assert!(merged.contains("sk-here"));
        assert!(!merged.contains("sk-other"));
        let config: crate::Config = toml::from_str(&merged).unwrap();
        assert_eq!(config.general.page_size(), 7);
        #[cfg(feature = "predict")]
        assert_eq!(config.predict.api_key.as_deref(), Some("sk-here"));
        assert_eq!(
            (config.status_bar.x, config.status_bar.y),
            (Some(10), Some(20))
        );
        assert_eq!(config.custom_phrases.len(), 1);
        assert_eq!(config.custom_phrases[0].code, "dz");
        assert!(import_settings(HERE, "[general]\npage_size = \"多\"\n").is_err());
        assert!(import_settings(HERE, "不是 toml").is_err());
    }
}
