//! Windows 上用户目录的约定，Server / TSF DLL / 设置程序三处共用。
//!
//! 只查环境变量、不碰系统 API，其他平台也能编（拿不到为 `None`）。

use std::path::PathBuf;

/// 用户数据目录 `%APPDATA%\Qingjian`。
pub fn user_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|base| PathBuf::from(base).join("Qingjian"))
}

/// 配置文件 `%APPDATA%\Qingjian\config.toml`。
pub fn config_path() -> Option<PathBuf> {
    user_dir().map(|dir| dir.join("config.toml"))
}

/// 用户主题目录 `%APPDATA%\Qingjian\themes`，一个主题一个子目录（`<id>\theme.json`），不负责创建。
pub fn themes_dir() -> Option<PathBuf> {
    user_dir().map(|dir| dir.join("themes"))
}

/// 运行日志目录 `%LOCALAPPDATA%\Qingjian\logs`，不负责创建。
pub fn log_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Qingjian").join("logs"))
}
