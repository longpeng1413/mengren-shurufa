//! 协议枚举标签的多语言查询：开启 `i18n` 时复用 `qingjian-platform/locales` 文案表，独立 DLL 编译时走零依赖静态回退。

#[cfg(feature = "i18n")]
bamboo_slip_i18n::catalog! {
    static CATALOG = {
        "zh-Hans" => "../../qingjian-platform/locales/zh-Hans.toml",
        "zh-Hant" => "../../qingjian-platform/locales/zh-Hant.toml",
        "en" => "../../qingjian-platform/locales/en.toml",
        "ja" => "../../qingjian-platform/locales/ja.toml",
        "es" => "../../qingjian-platform/locales/es.toml",
        "vi" => "../../qingjian-platform/locales/vi.toml",
        "de" => "../../qingjian-platform/locales/de.toml",
    };
}

#[cfg(feature = "i18n")]
pub(crate) fn tr(key: &'static str) -> &'static str {
    CATALOG.get(key)
}

#[cfg(not(feature = "i18n"))]
pub(crate) fn tr(key: &'static str) -> &'static str {
    match key {
        "appearance.system" => "跟随系统",
        "appearance.light" => "浅色",
        "appearance.dark" => "深色",
        "layout.vertical" => "竖排",
        "layout.horizontal" => "横排",
        "preedit.both" => "行内 + 候选窗口",
        "preedit.inline" => "只在行内",
        "preedit.window" => "只在候选窗口",
        "switch_key.shift" => "单击 Shift",
        "switch_key.control" => "单击 Ctrl",
        "switch_key.none" => "无",
        "switch_key.separator" => "、",
        _ => key,
    }
}
