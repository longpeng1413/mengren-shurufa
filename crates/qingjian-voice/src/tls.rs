//! 加密连接：rustls（ring + 内置 Mozilla 根证书），桌面与安卓同一套，不碰平台证书库。

use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::VoiceError;

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;

/// 录音文件识别也使用内置根证书，Android 不依赖未初始化的 Java 证书组件。
pub fn http_client() -> Result<reqwest::Client, VoiceError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .tls_backend_preconfigured(config()?.as_ref().clone())
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| VoiceError::Connect("cannot create HTTP client".to_owned()))
}

pub fn is_loopback_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare = host.trim_matches(['[', ']']).trim_end_matches('.');
    bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn http_client_for_url(
    url: &str,
    proxy: Option<&str>,
    timeout: Duration,
) -> Result<reqwest::Client, VoiceError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = reqwest::Client::builder()
        .tls_backend_preconfigured(config()?.as_ref().clone())
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(raw) = proxy.map(str::trim).filter(|p| !p.is_empty()) {
        let parsed = reqwest::Proxy::all(raw)
            .map_err(|_| VoiceError::Connect("invalid proxy url".to_owned()))?;
        builder = builder.no_proxy().proxy(parsed);
    } else if is_loopback_url(url) {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| VoiceError::Connect("cannot create HTTP client".to_owned()))
}

/// 连 `host:port` 并握手前的 TCP 部分；TLS 握手随第一次读写进行（tungstenite 握手时）。
pub fn connect(host: &str, port: u16, timeout: Duration) -> Result<TlsStream, VoiceError> {
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|error| VoiceError::Connect(error.to_string()))?
        .next()
        .ok_or_else(|| VoiceError::Connect(format!("{host} 解析不出地址")))?;
    let tcp = TcpStream::connect_timeout(&address, timeout)
        .map_err(|error| VoiceError::Connect(error.to_string()))?;
    tcp.set_nodelay(true)
        .and_then(|()| tcp.set_read_timeout(Some(timeout)))
        .and_then(|()| tcp.set_write_timeout(Some(timeout)))
        .map_err(|error| VoiceError::Connect(error.to_string()))?;
    let name = ServerName::try_from(host.to_owned())
        .map_err(|error| VoiceError::Connect(error.to_string()))?;
    let connection = ClientConnection::new(config()?, name)
        .map_err(|error| VoiceError::Connect(error.to_string()))?;
    Ok(StreamOwned::new(connection, tcp))
}

/// 进程里共用一份客户端配置（根证书表建一次）。
fn config() -> Result<Arc<ClientConfig>, VoiceError> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map(|builder| {
                    Arc::new(builder.with_root_certificates(roots).with_no_client_auth())
                })
                .map_err(|error| error.to_string())
        })
        .clone()
        .map_err(VoiceError::Connect)
}

#[cfg(test)]
mod tests {
    use super::is_loopback_url;

    #[test]
    fn detects_loopback_urls() {
        assert!(is_loopback_url("http://127.0.0.1:8080/v1"));
        assert!(is_loopback_url("http://localhost:9000"));
        assert!(is_loopback_url("http://[::1]:8000"));
        assert!(!is_loopback_url(
            "https://generativelanguage.googleapis.com"
        ));
    }
}
