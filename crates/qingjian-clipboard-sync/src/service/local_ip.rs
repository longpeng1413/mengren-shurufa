//! 防止连接已配对记录中的本机自身地址（如重装或旧设备记录撞到本机 IP+端口）造成死锁或连接风暴。

use std::net::{IpAddr, SocketAddr};

/// 仅当目标端口等于本机监听端口且 IP 指向本机（含环回、未指定和本机活跃网卡 IP）时才判定为自撞。
/// 同机测试中两台绑定 `127.0.0.1` 不同端口的服务不会误判。
pub(super) fn is_self_endpoint(address: SocketAddr, own_port: u16) -> bool {
    if own_port == 0 || address.port() != own_port {
        return false;
    }
    let ip = address.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .any(|iface| match (iface.ip(), ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => a == b,
            (IpAddr::V6(a), IpAddr::V6(b)) => a == b,
            _ => false,
        })
}
