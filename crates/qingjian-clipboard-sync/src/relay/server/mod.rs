//! 在线字节流中转；不落盘、不解密，基于 `polling` 事件驱动 3-Reactor 与有界短握手池。

mod bridge;
mod broker;
mod handshake;
mod io_wait;
mod register;
mod running;
#[cfg(test)]
mod tests;

pub use running::RelayServer;

#[cfg(test)]
use handshake::token_matches;
