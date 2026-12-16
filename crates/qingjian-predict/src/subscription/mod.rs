//! ChatGPT 会员请求的 Responses API 消息与事件解析。
//!
//! 此模块只负责请求格式和事件解析；登录、令牌存储及客户端接入由平台层提供。

use serde_json::{Value, json};
use thiserror::Error;

mod account;
pub mod auth;
pub use account::Account;

/// 平台负责加密存取账户，网络层只临时取得明文。
pub trait CredentialStore: Send + Sync {
    fn lock(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(()))
    }
    fn load(&self) -> Result<Account, String>;
    fn save(&self, account: &Account) -> Result<(), String>;
}

enum RefreshState {
    Idle,
    InFlight(std::sync::Arc<tokio::sync::Notify>),
}

static STORE: std::sync::OnceLock<std::sync::Arc<dyn CredentialStore>> = std::sync::OnceLock::new();
static REFRESH: std::sync::LazyLock<std::sync::Mutex<RefreshState>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(RefreshState::Idle));

pub fn install_store(store: std::sync::Arc<dyn CredentialStore>) {
    let _ = STORE.set(store);
}

struct RefreshGuard<'a>(&'a std::sync::Mutex<RefreshState>);

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if let RefreshState::InFlight(notify) = std::mem::replace(&mut *state, RefreshState::Idle) {
            notify.notify_waiters();
        }
    }
}

fn unix_now() -> Result<u64, SubscriptionError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| SubscriptionError::NoAccount)
}

fn load_account(store: &dyn CredentialStore) -> Result<Account, SubscriptionError> {
    let _platform_guard = store.lock().map_err(|_| SubscriptionError::NoAccount)?;
    store.load().map_err(|_| SubscriptionError::NoAccount)
}

/// 串行刷新令牌并保存轮换结果，避免同一进程同时使用旧 refresh token；刷新网络 I/O 绝不持锁。
pub async fn access_token(client: &reqwest::Client) -> Result<String, SubscriptionError> {
    let store = STORE.get().ok_or(SubscriptionError::NoAccount)?;
    access_token_from(
        store.as_ref(),
        client,
        "https://auth.openai.com/api/accounts/oauth/token",
    )
    .await
}

async fn access_token_from(
    store: &dyn CredentialStore,
    client: &reqwest::Client,
    endpoint: &str,
) -> Result<String, SubscriptionError> {
    access_token_with_state(store, client, endpoint, &REFRESH, false).await
}

async fn access_token_with_state(
    store: &dyn CredentialStore,
    client: &reqwest::Client,
    endpoint: &str,
    refresh_state: &std::sync::Mutex<RefreshState>,
    yield_before_wait_enable: bool,
) -> Result<String, SubscriptionError> {
    let mut should_yield = yield_before_wait_enable;
    loop {
        let mut account = load_account(store)?;
        let now = unix_now()?;
        if account.expires_at > now.saturating_add(180) {
            return Ok(account.access_token);
        }
        enum Role {
            Leader,
            Wait(std::sync::Arc<tokio::sync::Notify>),
        }
        let role = {
            let mut state = refresh_state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match &*state {
                RefreshState::InFlight(notify) => Role::Wait(std::sync::Arc::clone(notify)),
                RefreshState::Idle => {
                    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
                    *state = RefreshState::InFlight(notify);
                    Role::Leader
                }
            }
        };
        match role {
            Role::Wait(notify) => {
                if should_yield {
                    should_yield = false;
                    tokio::task::yield_now().await;
                }
                // 在等待前注册通知，并用 Arc::ptr_eq 校验同一轮飞行实例，避免 ABA 切换导致唤醒丢失。
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let state = refresh_state
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    let same_flight = matches!(
                        &*state,
                        RefreshState::InFlight(current) if std::sync::Arc::ptr_eq(current, &notify)
                    );
                    if !same_flight {
                        continue;
                    }
                }
                notified.await;
                let refreshed = load_account(store)?;
                let now = unix_now()?;
                if refreshed.expires_at > now.saturating_add(180) {
                    return Ok(refreshed.access_token);
                }
                return Err(SubscriptionError::NoAccount);
            }
            Role::Leader => {
                let _guard = RefreshGuard(refresh_state);
                let previous_refresh = account.refresh_token.clone();
                account
                    .refresh_at(client, endpoint)
                    .await
                    .map_err(|_| SubscriptionError::NoAccount)?;
                {
                    let _platform_guard = store.lock().map_err(|_| SubscriptionError::NoAccount)?;
                    if let Ok(latest) = store.load()
                        && latest.refresh_token == previous_refresh
                    {
                        store
                            .save(&account)
                            .map_err(|_| SubscriptionError::NoAccount)?;
                    }
                }
                return Ok(account.access_token);
            }
        }
    }
}

const MAX_STREAM_BYTES: usize = 2 * 1024 * 1024;

/// 登录和会员请求共用的 HTTPS 客户端；安卓先安装 rustls 加密实现。
pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    client_with_proxy("")
}

pub fn client_with_proxy(proxy: &str) -> Result<reqwest::Client, reqwest::Error> {
    crate::chat_client::install_crypto_provider();
    let mut builder = crate::chat_client::client_builder()
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none());
    if !proxy.trim().is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(proxy.trim())?);
    }
    builder.build()
}

/// 会员请求失败，错误不包含令牌和请求内容。
#[derive(Debug, Error)]
pub enum SubscriptionError {
    #[error("ChatGPT account is missing or needs sign-in")]
    NoAccount,
    #[error("subscription request failed: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("subscription request returned HTTP {0}")]
    Http(reqwest::StatusCode),
    #[error("invalid subscription event")]
    InvalidEvent,
    #[error("subscription response failed: {0}")]
    ResponseFailed(String),
    #[error("subscription stream ended without completion")]
    Incomplete,
    #[error("subscription stream is too large")]
    TooLarge,
}

/// 使用调用方提供的 HTTP 客户端发送会员请求，只有收到完成事件才返回结果。
pub async fn complete(
    client: &reqwest::Client,
    endpoint: &str,
    token: &str,
    model: &str,
    instructions: &str,
    input: &str,
) -> Result<String, SubscriptionError> {
    let mut response = client
        .post(endpoint)
        .bearer_auth(token)
        .json(&request(model, instructions, input))
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(SubscriptionError::Http(response.status()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_STREAM_BYTES {
            return Err(SubscriptionError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_stream(&bytes)
}

fn parse_stream(bytes: &[u8]) -> Result<String, SubscriptionError> {
    let text = std::str::from_utf8(bytes).map_err(|_| SubscriptionError::InvalidEvent)?;
    let mut output = String::new();
    let mut completed = false;
    let mut data = String::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if data.is_empty() {
                continue;
            }
            let event: Value =
                serde_json::from_str(&data).map_err(|_| SubscriptionError::InvalidEvent)?;
            match event["type"].as_str() {
                Some("response.output_text.delta") => {
                    output.push_str(
                        event["delta"]
                            .as_str()
                            .ok_or(SubscriptionError::InvalidEvent)?,
                    );
                }
                Some("response.completed") => completed = true,
                Some("response.failed" | "response.incomplete" | "error") => {
                    let code = event
                        .pointer("/response/error/code")
                        .or_else(|| event.pointer("/error/code"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown_error");
                    return Err(SubscriptionError::ResponseFailed(code.to_owned()));
                }
                _ => {}
            }
            data.clear();
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if completed {
        Ok(output)
    } else {
        Err(SubscriptionError::Incomplete)
    }
}

/// 构造会员接口要求的无状态流式请求。
pub fn request(model: &str, instructions: &str, input: &str) -> Value {
    json!({
        "model": model,
        "instructions": instructions,
        "input": [{"type": "message", "role": "user", "content": input}],
        "store": false,
        "stream": true
    })
}

/// 从一条 Responses SSE `data` 内容中提取增量文字。
///
/// 返回 `None` 表示事件不含文本；无效 JSON 返回解析错误。
pub fn text_delta(data: &str) -> Result<Option<String>, serde_json::Error> {
    let event: Value = serde_json::from_str(data)?;
    Ok((event["type"] == "response.output_text.delta")
        .then(|| event["delta"].as_str().map(str::to_owned))
        .flatten())
}

#[cfg(test)]
mod tests;
