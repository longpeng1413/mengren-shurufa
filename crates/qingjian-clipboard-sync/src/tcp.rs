//! TCP 长连接的平台无关调优：关闭 Nagle，开启 keepalive，让半开连接能被及时发现。

use std::io;
use std::net::TcpStream;
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};

/// 局域网和中转的 TCP 套接字都用同一组 keepalive 参数。
pub(crate) fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let sock = SockRef::from(stream);
    sock.set_keepalive(true)?;
    sock.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(15))
            .with_interval(Duration::from_secs(5)),
    )
}

#[cfg(test)]
mod tests {
    use super::configure;
    use socket2::SockRef;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn configure_enables_so_keepalive_and_nodelay() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = TcpStream::connect(addr).unwrap();
        let (_accepted, _) = listener.accept().unwrap();

        configure(&stream).unwrap();
        assert!(stream.nodelay().unwrap());
        assert!(SockRef::from(&stream).keepalive().unwrap());
    }
}
