//! 存储的错误。

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("config file is not valid TOML: {0}")]
    BadConfig(String),

    #[error("clipboard database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("cannot create clipboard data directory: {0}")]
    Directory(#[from] std::io::Error),
}

impl ClipboardError {
    /// 别的连接正在写：值得稍等重试，不是数据坏了。
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Database(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }
}
