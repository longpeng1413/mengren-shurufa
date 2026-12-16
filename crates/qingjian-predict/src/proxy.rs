//! 解析代理地址中的本机凭据，供日志和设置导出共用。

use qingjian_core::log_secrets::register_exact;
use reqwest::Url;

fn proxy_url(source: &str) -> Option<Url> {
    let source = source.trim();
    let url = if source.contains("://") {
        Url::parse(source).ok()?
    } else {
        Url::parse(&format!("http://{source}")).ok()?
    };
    url.has_host().then_some(url)
}

/// 注册 URL 中的密码及其解码值；完整 userinfo 也要覆盖短密码。
pub fn register_password(source: &str) {
    if let Some(url) = proxy_url(source)
        && let Some(password) = url.password()
    {
        register_exact(password);
        if let Ok(decoded) = percent_encoding::percent_decode_str(password).decode_utf8() {
            register_exact(&decoded);
        }
        register_exact(&format!("{}:{password}@", url.username()));
    }
}

/// 去掉用户名和密码。格式无效且可能含凭据时省略该代理。
pub fn without_userinfo(source: &str) -> Option<String> {
    if !source.contains('@') {
        return Some(source.to_owned());
    }
    let mut url = proxy_url(source)?;
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    Some(url.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn password_masks_encoded_and_decoded_forms() {
        super::register_password("http://fixture:proxy%40test%2Bencoded@example.invalid");
        assert_eq!(
            qingjian_core::log_secrets::mask("proxy%40test%2Bencoded"),
            "***"
        );
        assert_eq!(
            qingjian_core::log_secrets::mask("proxy@test+encoded"),
            "***"
        );
    }

    #[test]
    fn short_proxy_password_is_masked() {
        super::register_password("http://user:Zq4%21@example.invalid");
        assert_eq!(qingjian_core::log_secrets::mask("Zq4!"), "***");
    }

    #[test]
    fn removes_proxy_userinfo_and_preserves_endpoint() {
        assert_eq!(
            super::without_userinfo("user:example@example.invalid:8000").as_deref(),
            Some("http://example.invalid:8000/")
        );
        assert_eq!(
            super::without_userinfo("socks5://user:example@example.invalid:1080").as_deref(),
            Some("socks5://example.invalid:1080")
        );
        assert!(super::without_userinfo("http://user:example@").is_none());
    }
}
