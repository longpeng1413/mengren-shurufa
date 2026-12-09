//! 单次消费、过期和拒绝控制字符的隐私边界。

use super::{PrivateVault, Secret};
use std::time::Duration;

#[test]
fn one_time_expiry_replacement_and_redacted_debug() {
    let vault = PrivateVault::default();
    let secret = Secret::new("synthetic-password-甲".into()).unwrap();
    assert!(!format!("{secret:?}").contains("synthetic"));
    vault.store(secret, Duration::from_secs(120));
    assert!(vault.pending());
    assert_eq!(vault.take().unwrap().as_str(), "synthetic-password-甲");
    assert!(vault.take().is_none());
    vault.store(Secret::new("expired".into()).unwrap(), Duration::ZERO);
    assert!(!vault.pending());
    assert!(vault.take().is_none());
    vault.store(
        Secret::new("lock-clear".into()).unwrap(),
        Duration::from_secs(120),
    );
    vault.clear();
    assert!(vault.take().is_none());
}

#[test]
fn input_cannot_inject_enter_tab_or_oversized_data() {
    for text in ["", "a\nb", "a\tb", "a\0b"] {
        assert!(Secret::new(text.into()).is_none());
    }
    assert!(Secret::new("x".repeat(super::MAX_SECRET_BYTES + 1)).is_none());
}

#[test]
fn repeated_input_and_automatic_fill_share_one_permit() {
    use super::input::InputGate;
    use std::sync::{Arc, Barrier};

    let gate = InputGate::new();
    let vault = PrivateVault::default();
    vault.store(
        Secret::new("single-input".into()).unwrap(),
        Duration::from_secs(120),
    );
    let held = gate.acquire().unwrap();
    let barrier = Arc::new(Barrier::new(9));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let barrier = barrier.clone();
            let gate = &gate;
            let vault = &vault;
            scope.spawn(move || {
                barrier.wait();
                assert!(gate.acquire().is_none());
                assert!(vault.pending());
            });
        }
        barrier.wait();
    });
    assert_eq!(vault.take().unwrap().as_str(), "single-input");
    drop(held);
    assert!(gate.acquire().is_some());
    assert!(!gate.active());
}

#[test]
fn failed_input_permit_does_not_erase_a_later_delivery() {
    let gate = super::input::InputGate::new();
    let vault = PrivateVault::default();
    vault.store(
        Secret::new("first".into()).unwrap(),
        Duration::from_secs(120),
    );
    let permit = gate.acquire().unwrap();
    let first = vault.take().unwrap();
    vault.store(
        Secret::new("later".into()).unwrap(),
        Duration::from_secs(120),
    );
    drop(first);
    drop(permit);
    assert_eq!(vault.take().unwrap().as_str(), "later");
}

#[test]
fn private_vault_peek_retains_until_consume_and_respects_id() {
    let vault = PrivateVault::default();
    vault.store(
        Secret::new("pw-first".into()).unwrap(),
        Duration::from_secs(120),
    );
    let (id1, s1) = vault.peek().unwrap();
    assert_eq!(s1.as_str(), "pw-first");
    // 模拟一次注入失败（未调 consume），再次 peek 必须仍在
    let (id1_again, s1_again) = vault.peek().unwrap();
    assert_eq!(id1, id1_again);
    assert_eq!(s1_again.as_str(), "pw-first");

    // 期间收到新密码覆盖槽位，旧 id 不能误删新密码
    vault.store(
        Secret::new("pw-second".into()).unwrap(),
        Duration::from_secs(120),
    );
    assert!(!vault.consume(id1));
    let (id2, s2) = vault.peek().unwrap();
    assert_ne!(id1, id2);
    assert_eq!(s2.as_str(), "pw-second");
    assert!(vault.consume(id2));
    assert!(vault.peek().is_none());
}
