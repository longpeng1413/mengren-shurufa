//! Windows 上用户目录的约定，Server / TSF DLL / 设置程序 / 剪贴板进程共用。
//!
//! 只查环境变量、不碰系统 API，其他平台也能编（拿不到为 `None`）。

use std::path::{Path, PathBuf};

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

/// 本机应用数据目录 `%LOCALAPPDATA%\Qingjian`。
pub fn local_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Qingjian"))
}

/// 运行日志目录 `%LOCALAPPDATA%\Qingjian\logs`，不负责创建。
pub fn log_dir() -> Option<PathBuf> {
    local_data_dir().map(|dir| dir.join("logs"))
}

/// 指定本机应用数据根目录下的剪贴板历史数据库 `<local_data_dir>\clipboard\history.db`。
pub fn clipboard_db_path_in(local_data_dir: &Path) -> PathBuf {
    local_data_dir.join("clipboard").join("history.db")
}

/// 默认剪贴板历史数据库 `%LOCALAPPDATA%\Qingjian\clipboard\history.db`。
pub fn clipboard_db_path() -> Option<PathBuf> {
    local_data_dir().map(|dir| clipboard_db_path_in(&dir))
}

/// 由剪贴板数据库文件路径推导同步目录（数据库同级 `sync` 子目录）。
pub fn clipboard_sync_dir_from_db(database: &Path) -> PathBuf {
    database
        .parent()
        .map_or_else(|| PathBuf::from("sync"), |parent| parent.join("sync"))
}

/// 指定本机应用数据根目录下的剪贴板同步配对名单 `<local_data_dir>\clipboard\sync\peers.json`。
pub fn clipboard_sync_peers_path_in(local_data_dir: &Path) -> PathBuf {
    clipboard_sync_dir_from_db(&clipboard_db_path_in(local_data_dir)).join("peers.json")
}

/// 默认剪贴板同步配对名单 `%LOCALAPPDATA%\Qingjian\clipboard\sync\peers.json`。
pub fn clipboard_sync_peers_path() -> Option<PathBuf> {
    local_data_dir().map(|dir| clipboard_sync_peers_path_in(&dir))
}
