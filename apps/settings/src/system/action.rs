//! 按钮触发的一次性动作：打开文件或目录、打包日志、清空输入日志、打开网页。

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::i18n::{tr, tr_args};
use crate::system::{paths, system_info};

pub const WEBSITE_URL: &str = "https://qingjian.app";

pub const REPOSITORY_URL: &str = "https://github.com/qingjian-team/qingjian";

pub const MENGREN_REPOSITORY_URL: &str = "https://github.com/longpeng1413/mengren-shurufa";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    #[cfg(windows)]
    MemberLogin,
    #[cfg(windows)]
    MemberLogout,
    /// 用文本编辑器打开配置文件。
    OpenConfig,
    OpenDataDir,
    OpenLogDir,
    /// 打开语音自动学习纠错表。
    OpenVoiceLearned,
    /// 清空语音自动学习记录（需二次确认）。
    ClearVoiceLearned,
    /// 日志目录加配置文件打成桌面上的 zip。
    ExportLogs,
    /// 第一次点只是让按钮变成「再点一次清空」，见 [`crate::settings::Settings::armed`]。
    ClearInputLog,
    /// 清空剪贴板历史，同样点两下。
    ClearClipboard,
    OpenWebsite,
    OpenRepository,
    OpenMengrenRepository,
    /// 官网的下载页。
    OpenDownload,
}

impl Action {
    /// 做完的那句话显示在哪一行下面，见 [`crate::settings::Settings::notice`]。
    pub fn slot(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::MemberLogin => "cloud",
            #[cfg(windows)]
            Self::MemberLogout => "cloud",
            Self::OpenLogDir | Self::ExportLogs => "logs",
            Self::ClearInputLog => "input-log",
            Self::ClearClipboard => "clipboard-clear",
            Self::OpenConfig | Self::OpenDataDir => "config",
            Self::OpenVoiceLearned | Self::ClearVoiceLearned => "voice-lexicon",
            Self::OpenWebsite | Self::OpenRepository | Self::OpenMengrenRepository => "links",
            Self::OpenDownload => "update",
        }
    }

    /// 做完给用户看的一句话；`None` 是没什么可说的（打开窗口这类，看得见结果）。
    pub fn run(self, config: &Path) -> Option<String> {
        let result = match self {
            #[cfg(windows)]
            Self::MemberLogout => {
                if let Some(path) = qingjian_platform::member::path() {
                    match std::fs::remove_file(path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Some(error.to_string()),
                    }
                }
                Ok(String::new())
            }
            #[cfg(windows)]
            Self::MemberLogin => std::env::current_exe()
                .map_err(|error| error.to_string())
                .and_then(|exe| {
                    Command::new(exe)
                        .arg("--config")
                        .arg(config)
                        .arg("--member-login")
                        .spawn()
                        .map(|_| String::new())
                        .map_err(|error| error.to_string())
                }),
            Self::OpenConfig => open_in_editor(config),
            Self::OpenDataDir => open_dir(paths::user_dir()),
            Self::OpenLogDir => open_dir(paths::log_dir()),
            Self::OpenVoiceLearned => open_voice_learned(),
            Self::ClearVoiceLearned => clear_voice_learned(),
            Self::ExportLogs => export_logs(config).map(|zip| {
                reveal(&zip);
                tr("action.logs_exported").to_owned()
            }),
            Self::ClearInputLog => {
                clear_input_log().map(|()| tr("action.input_log_cleared").to_owned())
            }
            Self::ClearClipboard => {
                clear_clipboard().map(|()| tr("action.clipboard_cleared").to_owned())
            }
            Self::OpenWebsite => open(WEBSITE_URL).map(|()| String::new()),
            Self::OpenRepository => open(REPOSITORY_URL).map(|()| String::new()),
            Self::OpenMengrenRepository => open(MENGREN_REPOSITORY_URL).map(|()| String::new()),
            Self::OpenDownload => open(qingjian_update::DOWNLOAD_URL).map(|()| String::new()),
        };
        match result {
            Ok(message) => (!message.is_empty()).then_some(message),
            Err(error) => {
                tracing::warn!(?self, %error, "动作失败");
                Some(error)
            }
        }
    }
}

fn open_in_editor(path: &Path) -> Result<String, String> {
    if !path.exists() {
        qingjian_platform::Config::write_template_if_missing(path)
            .map_err(|error| tr_args("action.cant_create_config", &[("error", &error)]))?;
    }
    launch_editor(path)
}

fn launch_editor(path: &Path) -> Result<String, String> {
    let path = path.to_string_lossy();
    if cfg!(windows) {
        spawn("notepad.exe", &[&path])?;
    } else if cfg!(target_os = "macos") {
        spawn("/usr/bin/open", &["-t", &path])?;
    } else {
        spawn("xdg-open", &[&path])?;
    }
    Ok(String::new())
}

fn open_voice_learned() -> Result<String, String> {
    let dir = paths::user_dir().ok_or(tr("action.no_dir"))?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| tr_args("action.cant_create_dir", &[("error", &error)]))?;
    let path =
        qingjian_learning::ensure_voice_learned_file(&dir).map_err(|error| error.to_string())?;
    launch_editor(&path)
}

fn clear_voice_learned() -> Result<String, String> {
    let dir = paths::user_dir().ok_or(tr("action.no_dir"))?;
    let mut store = qingjian_learning::VoiceCorrectionStore::open(&dir);
    store.clear().map_err(|error| error.to_string())?;
    Ok(tr("voice.learned_cleared").to_owned())
}

fn open_dir(dir: Option<PathBuf>) -> Result<String, String> {
    let dir = dir.ok_or(tr("action.no_dir"))?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| tr_args("action.cant_create_dir", &[("error", &error)]))?;
    open(&dir.to_string_lossy())?;
    Ok(String::new())
}

/// 交给系统打开（目录、网址都行）。
pub fn open(target: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{HSTRING, w};

        // Explorer 会把含长查询串的授权网址误当路径；让 Shell 按 URL 协议交给默认浏览器。
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(target),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            return Err(tr_args(
                "action.cant_launch",
                &[("program", &target), ("error", &(result.0 as isize))],
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    if cfg!(target_os = "macos") {
        spawn("/usr/bin/open", &[target])
    } else {
        spawn("xdg-open", &[target])
    }
}

/// 在文件管理器里选中这个文件；做不到也无妨，zip 已经在桌面上了。
fn reveal(path: &Path) {
    let path = path.to_string_lossy();
    let _ = if cfg!(windows) {
        spawn("explorer.exe", &[&format!("/select,{path}")])
    } else if cfg!(target_os = "macos") {
        spawn("/usr/bin/open", &["-R", &path])
    } else {
        Ok(())
    };
}

fn spawn(program: &str, args: &[&str]) -> Result<(), String> {
    Command::new(program)
        .args(args)
        .spawn()
        .map(drop)
        .map_err(|error| {
            tr_args(
                "action.cant_launch",
                &[("program", &program), ("error", &error)],
            )
        })
}

/// 日志目录里的文件加配置文件与系统信息（[`system_info::report`]）打成桌面上的 `mengren-shurufa-logs-<日期>.zip`（不带目录层级）。
/// 配置文件里可能写着云服务密钥，打包的是抹掉密钥的副本。
fn export_logs(config: &Path) -> Result<PathBuf, String> {
    let dir = paths::log_dir().ok_or(tr("action.no_log_dir"))?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|error| tr_args("action.cant_read_logs", &[("error", &error)]))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file())
        .collect();
    if files.is_empty() {
        return Err(tr("action.no_logs").to_owned());
    }
    let staging = std::env::temp_dir().join("qingjian-export");
    std::fs::create_dir_all(&staging)
        .map_err(|error| tr_args("action.cant_copy_config", &[("error", &error)]))?;
    if let Ok(text) = std::fs::read_to_string(config)
        && let Some(redacted) = redact_secrets(&text)
    {
        let copy = staging.join("config.toml");
        std::fs::write(&copy, redacted)
            .map_err(|error| tr_args("action.cant_copy_config", &[("error", &error)]))?;
        files.push(copy);
    }
    // 系统版本这些取不到就少一份，不挡打包
    let system = staging.join("system.txt");
    if std::fs::write(&system, system_info::report()).is_ok() {
        files.push(system);
    }
    let desktop = desktop().ok_or(tr("action.no_desktop"))?;
    let zip = desktop.join(format!("mengren-shurufa-logs-{}.zip", today()));
    let _ = std::fs::remove_file(&zip);
    // Windows 10 起自带 bsdtar，`-a` 按扩展名出 zip；macOS 与 Linux 用 zip
    let status = if cfg!(windows) {
        let mut command = Command::new("tar.exe");
        command.arg("-a").arg("-cf").arg(&zip);
        for file in &files {
            if let (Some(parent), Some(name)) = (file.parent(), file.file_name()) {
                command.arg("-C").arg(parent).arg(name);
            }
        }
        command.status()
    } else {
        Command::new("zip")
            .arg("-jq")
            .arg(&zip)
            .args(&files)
            .status()
    }
    .map_err(|error| tr_args("action.cant_zip", &[("error", &error)]))?;
    if !status.success() {
        return Err(tr_args("action.zip_failed", &[("status", &status)]));
    }
    tracing::warn!(zip = %zip.display(), "用户导出日志");
    Ok(zip)
}

/// 重建文档以丢弃注释与原始格式中的内容；无法解析时不附配置。
fn redact_secrets(text: &str) -> Option<String> {
    let source = text.parse::<toml_edit::DocumentMut>().ok()?;
    let mut document = toml_edit::DocumentMut::new();
    for (key, item) in clean_table(source.as_table()).into_iter() {
        document.insert(&key, item);
    }
    Some(document.to_string())
}

fn clean_table(table: &dyn toml_edit::TableLike) -> toml_edit::Table {
    use toml_edit::{ArrayOfTables, Item, Table, Value};

    let mut clean = Table::new();
    for (key, item) in table.iter() {
        let name = key.to_ascii_lowercase();
        if name == "custom_phrases"
            || ["key", "secret", "token", "password"]
                .iter()
                .any(|part| name.contains(part))
        {
            continue;
        }
        let sanitized = match item {
            Item::None => continue,
            Item::Value(Value::String(proxy)) if name == "proxy" => {
                if proxy.value().is_empty() {
                    Item::Value(Value::from(""))
                } else {
                    let Some(url) = clean_proxy(proxy.value()) else {
                        continue;
                    };
                    Item::Value(Value::from(url))
                }
            }
            Item::Value(_) if name == "proxy" => continue,
            Item::Value(value) => Item::Value(clean_value(value)),
            Item::Table(table) => Item::Table(clean_table(table)),
            Item::ArrayOfTables(tables) => {
                let mut result = ArrayOfTables::new();
                for table in tables.iter() {
                    result.push(clean_table(table));
                }
                Item::ArrayOfTables(result)
            }
        };
        clean.insert(key, sanitized);
    }
    clean
}

fn clean_value(value: &toml_edit::Value) -> toml_edit::Value {
    use toml_edit::{Array, InlineTable, Value};

    match value {
        Value::String(value) => Value::from(value.value().as_str()),
        Value::Integer(value) => Value::from(*value.value()),
        Value::Float(value) => Value::from(*value.value()),
        Value::Boolean(value) => Value::from(*value.value()),
        Value::Datetime(value) => Value::from(*value.value()),
        Value::Array(values) => {
            let mut clean = Array::new();
            for value in values.iter() {
                clean.push(clean_value(value));
            }
            Value::Array(clean)
        }
        Value::InlineTable(table) => {
            let mut clean = InlineTable::new();
            for (key, item) in clean_table(table).into_iter() {
                if let Ok(value) = item.into_value() {
                    clean.insert(&key, value);
                }
            }
            Value::InlineTable(clean)
        }
    }
}

fn clean_proxy(source: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(source).ok()?;
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    Some(url.into())
}

fn desktop() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join("Desktop"))
}

fn today() -> String {
    jiff::Zoned::now().strftime("%Y-%m-%d").to_string()
}

/// 剪贴板程序：Windows 与设置程序同目录；macOS 是输入法包里另一个 .app，与设置程序的 .app 同在 `Contents/Applications/`。
#[cfg(not(target_os = "macos"))]
fn clipboard_program(settings: &std::path::Path) -> std::path::PathBuf {
    settings.with_file_name("qingjian-clipboard.exe")
}

#[cfg(target_os = "macos")]
fn clipboard_program(settings: &std::path::Path) -> std::path::PathBuf {
    // …/Contents/Applications/QingjianSettings.app/Contents/MacOS/qingjian-settings
    let applications = settings.ancestors().nth(4).unwrap_or(settings);
    applications.join("QingjianClipboard.app/Contents/MacOS/qingjian-clipboard")
}

/// 历史归剪贴板程序管，让它来清；它开着也没关系，SQLite 自己协调。
fn clear_clipboard() -> Result<(), String> {
    let settings = std::env::current_exe()
        .map_err(|error| tr_args("action.clear_failed", &[("error", &error)]))?;
    let program = clipboard_program(&settings);
    let status = Command::new(program)
        .arg("--clear")
        .status()
        .map_err(|error| tr_args("action.clear_failed", &[("error", &error)]))?;
    if status.success() {
        Ok(())
    } else {
        Err(tr_args("action.clear_failed", &[("error", &status)]))
    }
}

/// 输入法开着输入日志时一直以追加方式写它，截断后接着从头写，不用通知输入法。
fn clear_input_log() -> Result<(), String> {
    let path = paths::input_log().ok_or(tr("common.no_data_dir"))?;
    if !path.exists() {
        return Ok(());
    }
    std::fs::File::create(&path)
        .map(drop)
        .map_err(|error| tr_args("action.clear_failed", &[("error", &error)]))
}

#[cfg(test)]
mod tests {
    #[test]
    fn diagnostic_config_removes_nested_credentials_and_phrases() {
        let source = r#"
# private comment
proxy = "https://user:pass@example.com:8443"
records = [{ password = "fixture-password", enabled = true }]
[voice]
api_key = "fixture-voice"
[predict.youdao]
secret = "fixture-youdao"
[[custom_phrases]]
text = "fixture-phrase"
[[custom_phrases]]
text = "fixture-other-phrase"
"#;
        let clean = super::redact_secrets(source).expect("valid diagnostic config");
        for excluded in ["fixture-", "custom_phrases", "user:pass", "private comment"] {
            assert!(!clean.contains(excluded), "{clean}");
        }
        assert!(clean.contains("https://example.com:8443"));
        assert!(clean.contains("enabled = true"));
        assert!(super::redact_secrets("broken = [").is_none());
    }
}
