use std::time::Duration;

use super::{Index, signature};
use crate::UpdateError;

/// 官网上的版本索引与它的分离签名；`QINGJIAN_UPDATE_INDEX` 可以换成别的地址（测试用，签名照验）。
const INDEX_URL: &str =
    "https://github.com/longpeng1413/mengren-shurufa/releases/latest/download/releases.json";

const MAX_INDEX_BYTES: usize = 2 * 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(20);

/// 下载索引与签名，验过签名再解析。请求只带 `青简/<版本>` 的 User-Agent，没有任何标识。
#[cfg(feature = "desktop")]
pub(crate) fn fetch_index(current_version: &str) -> Result<Index, UpdateError> {
    fetch_index_with_proxy(current_version, "")
}

pub(crate) fn fetch_index_with_proxy(
    current_version: &str,
    proxy: &str,
) -> Result<Index, UpdateError> {
    #[cfg(any(debug_assertions, test))]
    let override_url = std::env::var("QINGJIAN_UPDATE_INDEX").ok();
    #[cfg(any(debug_assertions, test))]
    let url = override_url.as_deref().unwrap_or(INDEX_URL);
    #[cfg(not(any(debug_assertions, test)))]
    let url = INDEX_URL;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = crate::http::builder(proxy)?
            .timeout(TIMEOUT)
            .user_agent(format!("mengren/{current_version}"))
            .build()?;
        let index = download(&client, url).await?;
        let signature_bytes = download(&client, &format!("{url}.sig")).await?;
        let signature_text =
            String::from_utf8(signature_bytes).map_err(|_| UpdateError::MalformedSignature)?;
        signature::verify(&index, &signature_text)?;
        Index::parse(&index)
    })
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, UpdateError> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_INDEX_BYTES {
            return Err(UpdateError::TooLarge(MAX_INDEX_BYTES));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
