//! TCP 长连接的平台无关调优：关闭 Nagle，开启 keepalive，让半开连接能被及时发现。

use std::io;
use std::net::TcpStream;
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};

/// 局域网和中转的 TCP 套接字都用同一组 keepalive 参数。
pub(crate) fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    SockRef::from(stream).set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(15))
            .with_interval(Duration::from_secs(5)),
    )
}
