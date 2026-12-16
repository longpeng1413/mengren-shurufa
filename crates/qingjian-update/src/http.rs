//! 桌面使用系统证书；安卓使用 ring 与内置根证书，不依赖 Java TLS 初始化。

#[cfg(feature = "native-tls")]
fn base() -> Result<reqwest::ClientBuilder, crate::UpdateError> {
    Ok(reqwest::Client::builder())
}

#[cfg(all(feature = "rustls", not(feature = "native-tls")))]
fn base() -> Result<reqwest::ClientBuilder, crate::UpdateError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| crate::UpdateError::Runtime(std::io::Error::other(error)))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(reqwest::Client::builder().tls_backend_preconfigured(tls))
}

pub(crate) fn builder(proxy: &str) -> Result<reqwest::ClientBuilder, crate::UpdateError> {
    let mut client = base()?
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 || !allowed_redirect(attempt.url()) {
                attempt.error("Update redirect is outside the allowed HTTPS hosts or limit")
            } else {
                attempt.follow()
            }
        }));
    if !proxy.trim().is_empty() {
        client = client.proxy(reqwest::Proxy::all(proxy.trim())?);
    }
    Ok(client)
}

fn allowed_redirect(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            host == "github.com"
                || host
                    .strip_suffix(".githubusercontent.com")
                    .is_some_and(|sub| {
                        !sub.is_empty() && sub.split('.').all(|label| !label.is_empty())
                    })
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn redirect_requires_https_and_a_github_host() {
        for (url, allowed) in [
            ("https://github.com/test", true),
            ("https://release-assets.githubusercontent.com/test", true),
            ("http://github.com/test", false),
            ("https://github.com.example.test/", false),
            ("https://evilgithubusercontent.com/", false),
            ("https://githubusercontent.com/", false),
            ("https://.githubusercontent.com/", false),
            ("https://a..githubusercontent.com/", false),
            ("https://a.b.githubusercontent.com/", true),
            ("https://user@github.com/", false),
            ("https://github.com:8443/", false),
        ] {
            assert_eq!(
                super::allowed_redirect(&reqwest::Url::parse(url).expect("test URL")),
                allowed,
                "{url}"
            );
        }
    }
}
