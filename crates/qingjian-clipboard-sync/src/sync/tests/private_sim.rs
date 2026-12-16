//! 128 轮固定种子私密保险箱虚拟时钟仿真，以及真实 `SyncService` 私密通道与超时短连回退零复活、零落盘实证。

use super::delayed_peer::{
    DelayedLongReceiver, assert_no_private_files_or_plaintext, start_local_service, wait_event,
};
use super::prng::Prng;
use crate::private::{LIFETIME, PrivateVault, Secret, input::InputGate};
use crate::{PeerBook, SyncEvent};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub(super) const PRIVATE_SIM_BASE_SEED: u64 = 0x5B01_2026_7A01_5EED;
pub(super) const PRIVATE_SIM_ROUNDS: u64 = 128;

struct SecretAudit {
    peer_id: String,

    secret_id: String,

    plaintext: String,

    sent_at: Instant,

    accepted: bool,

    consumed_count: usize,

    retired: bool,
}

#[derive(Default)]
struct PrivateSimCounters {
    consumed: usize,

    fallback_blocked: usize,

    peek_retained: usize,

    stale_slot_blocked: usize,

    expired_reclaimed: usize,
}

fn reconcile_virtual_expiry(
    vault: &PrivateVault,
    now: Instant,
    ledger: &mut [SecretAudit],
    active_ledger_idx: &mut Option<usize>,
    counters: &mut PrivateSimCounters,
    round_idx: u64,
    seed: u64,
) {
    if let Some(cur_idx) = *active_ledger_idx
        && now >= ledger[cur_idx].sent_at + LIFETIME
    {
        assert!(
            vault.expire_at(now),
            "expected slot to expire at 120s boundary (round={round_idx}, seed=0x{seed:016x})"
        );
        assert!(!vault.pending_at(now));
        assert!(vault.peek_at(now).is_none());
        assert!(vault.take_at(now).is_none());
        ledger[cur_idx].retired = true;
        *active_ledger_idx = None;
        counters.expired_reclaimed += 1;
    }
}

fn run_single_private_round(
    round_idx: u64,
    seed: u64,
    rng: &mut Prng,
    counters: &mut PrivateSimCounters,
) {
    let vault = PrivateVault::default();
    let gate = InputGate::new();

    let mut now = Instant::now();
    let mut ledger: Vec<SecretAudit> = Vec::new();
    let mut active_ledger_idx: Option<usize> = None;
    let mut stale_peek_slot: Option<(u64, usize)> = None;
    let mut seq = 0usize;

    let steps = rng.between(48, 64);
    for _ in 0..steps {
        now += Duration::from_millis(rng.between(50, 2_500) as u64);
        reconcile_virtual_expiry(
            &vault,
            now,
            &mut ledger,
            &mut active_ledger_idx,
            counters,
            round_idx,
            seed,
        );

        let action = rng.range(100);
        if action < 32 {
            seq += 1;
            let peer_id = format!("peer-{}", rng.range(3));
            let secret_id = format!("sec-r{round_idx}-{seq}");
            let plaintext = format!("pw-r{round_idx}-s{seq}-口令");
            let secret = Secret::new(plaintext.clone()).unwrap();
            assert!(
                !format!("{secret:?}").contains(&plaintext),
                "Secret Debug leaked plaintext at round={round_idx}, seed=0x{seed:016x}"
            );
            let displaced_slot = vault.peek_at(now).map(|(slot_id, _)| slot_id);
            let accepted = vault.store_once_at(&peer_id, &secret_id, secret, LIFETIME, now);
            if vault.accepting() {
                assert!(
                    accepted,
                    "fresh secret rejected at round={round_idx}, seed=0x{seed:016x}"
                );
                if let Some(prev_idx) = active_ledger_idx.take() {
                    if let Some(old_slot_id) = displaced_slot {
                        stale_peek_slot = Some((old_slot_id, prev_idx));
                    }
                    ledger[prev_idx].retired = true;
                }
                let idx = ledger.len();
                ledger.push(SecretAudit {
                    peer_id,
                    secret_id,
                    plaintext,
                    sent_at: now,
                    accepted: true,
                    consumed_count: 0,
                    retired: false,
                });
                active_ledger_idx = Some(idx);
            } else {
                assert!(
                    !accepted,
                    "suspended vault accepted secret at round={round_idx}, seed=0x{seed:016x}"
                );
                assert!(!vault.pending_at(now));
            }
        } else if action < 52 {
            let candidates: Vec<usize> = ledger
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    item.accepted && now.saturating_duration_since(item.sent_at) < LIFETIME
                })
                .map(|(i, _)| i)
                .collect();
            if !candidates.is_empty() {
                let pick = candidates[rng.range(candidates.len())];
                let dup = Secret::new(ledger[pick].plaintext.clone()).unwrap();
                let before = vault
                    .peek_at(now)
                    .map(|(id, s)| (id, s.as_str().to_owned()));
                let accepted_again = vault.store_once_at(
                    &ledger[pick].peer_id,
                    &ledger[pick].secret_id,
                    dup,
                    LIFETIME,
                    now,
                );
                assert!(
                    !accepted_again,
                    "duplicate fallback delivery resurrected at round={round_idx}, seed=0x{seed:016x}"
                );
                let after = vault
                    .peek_at(now)
                    .map(|(id, s)| (id, s.as_str().to_owned()));
                assert_eq!(before, after, "round={round_idx}, seed=0x{seed:016x}");
                counters.fallback_blocked += 1;
            }
        } else if action < 68 {
            if let Some(permit) = gate.acquire() {
                assert!(gate.acquire().is_none());
                if let Some((slot_id, peeked)) = vault.peek_at(now) {
                    let cur_idx = active_ledger_idx.unwrap_or_else(|| {
                        panic!("unindexed secret at round={round_idx}, seed=0x{seed:016x}")
                    });
                    assert_eq!(peeked.as_str(), ledger[cur_idx].plaintext);
                    assert!(!ledger[cur_idx].retired);
                    let (slot_again, peek_again) = vault.peek_at(now).unwrap();
                    assert_eq!(slot_id, slot_again);
                    assert_eq!(peek_again.as_str(), ledger[cur_idx].plaintext);
                    stale_peek_slot = Some((slot_id, cur_idx));
                    counters.peek_retained += 1;
                }
                drop(permit);
            }
        } else if action < 84 {
            if let Some((old_slot_id, old_idx)) = stale_peek_slot.take()
                && active_ledger_idx.is_some_and(|cur| cur != old_idx)
            {
                assert!(
                    !vault.consume_at(old_slot_id, now),
                    "stale slot_id consumed newer secret at round={round_idx}, seed=0x{seed:016x}"
                );
                assert!(vault.peek_at(now).is_some());
                counters.stale_slot_blocked += 1;
            }
            if rng.chance(2, 3) {
                if let Some((slot_id, secret)) = vault.peek_at(now) {
                    let cur_idx = active_ledger_idx.take().unwrap();
                    assert_eq!(secret.as_str(), ledger[cur_idx].plaintext);
                    assert!(vault.consume_at(slot_id, now));
                    assert!(!vault.consume_at(slot_id, now));
                    assert!(vault.peek_at(now).is_none());
                    assert!(vault.take_at(now).is_none());
                    ledger[cur_idx].consumed_count += 1;
                    ledger[cur_idx].retired = true;
                    counters.consumed += 1;
                }
            } else if let Some(secret) = vault.take_at(now) {
                let cur_idx = active_ledger_idx.take().unwrap();
                assert_eq!(secret.as_str(), ledger[cur_idx].plaintext);
                assert!(vault.take_at(now).is_none());
                assert!(vault.peek_at(now).is_none());
                ledger[cur_idx].consumed_count += 1;
                ledger[cur_idx].retired = true;
                counters.consumed += 1;
            }
        } else if action < 93 {
            if let Some(cur_idx) = active_ledger_idx {
                let jump = (ledger[cur_idx].sent_at + LIFETIME).saturating_duration_since(now)
                    + Duration::from_millis(rng.between(1, 3_000) as u64);
                now += jump;
                reconcile_virtual_expiry(
                    &vault,
                    now,
                    &mut ledger,
                    &mut active_ledger_idx,
                    counters,
                    round_idx,
                    seed,
                );
                // 超过 120s LIFETIME 窗口后，去重表旧项应已可被滑动淘汰并接受新一轮投递。
                let fresh_after_window = Secret::new(format!("renew-r{round_idx}")).unwrap();
                if vault.accepting() {
                    assert!(vault.store_once_at(
                        &ledger[cur_idx].peer_id,
                        &ledger[cur_idx].secret_id,
                        fresh_after_window,
                        LIFETIME,
                        now,
                    ));
                    assert!(vault.take_at(now).is_some());
                }
            }
        } else if vault.accepting() {
            vault.suspend();
            if let Some(prev) = active_ledger_idx.take() {
                ledger[prev].retired = true;
            }
            assert!(!vault.pending_at(now));
            assert!(vault.peek_at(now).is_none());
        } else {
            vault.resume();
            assert!(vault.accepting());
        }

        assert!(!format!("{vault:?}").contains("pw-r"));
    }

    vault.resume();
    if let Some((slot_id, _)) = vault.peek_at(now) {
        let cur_idx = active_ledger_idx.take().unwrap();
        assert!(vault.consume_at(slot_id, now));
        ledger[cur_idx].consumed_count += 1;
        ledger[cur_idx].retired = true;
        counters.consumed += 1;
    }
    assert!(!vault.pending_at(now));

    for item in &ledger {
        assert!(
            item.consumed_count <= 1,
            "secret {} consumed {} times at round={round_idx}, seed=0x{seed:016x}",
            item.secret_id,
            item.consumed_count
        );
        if item.accepted && now.saturating_duration_since(item.sent_at) < LIFETIME {
            let replay = Secret::new(item.plaintext.clone()).unwrap();
            assert!(!vault.store_once_at(&item.peer_id, &item.secret_id, replay, LIFETIME, now));
            assert!(!vault.pending_at(now));
        }
    }
}

#[test]
fn deterministic_128_rounds_private_vault_single_use_burn_and_zero_resurrection() {
    let mut counters = PrivateSimCounters::default();
    for round_idx in 0..PRIVATE_SIM_ROUNDS {
        let (seed, mut rng) = Prng::derive(PRIVATE_SIM_BASE_SEED, round_idx);
        run_single_private_round(round_idx, seed, &mut rng, &mut counters);
    }
    assert!(counters.consumed >= 256, "consumed={}", counters.consumed);
    assert!(
        counters.fallback_blocked >= 180,
        "fallback_blocked={}",
        counters.fallback_blocked
    );
    assert!(
        counters.peek_retained >= 120,
        "peek_retained={}",
        counters.peek_retained
    );
    assert!(
        counters.stale_slot_blocked > 32,
        "stale_slot_blocked={}",
        counters.stale_slot_blocked
    );
    assert!(
        counters.expired_reclaimed > 32,
        "expired_reclaimed={}",
        counters.expired_reclaimed
    );
}

#[test]
fn real_sync_service_private_delivery_and_timeout_fallback_leave_zero_replica_and_zero_disk() {
    let sender_dir = tempfile::tempdir().unwrap();
    let receiver_dir = tempfile::tempdir().unwrap();
    let fallback_dir = tempfile::tempdir().unwrap();

    let (sender_svc, sender_hist, sender_rx) = start_local_service(sender_dir.path(), "发送端");
    let (receiver_svc, receiver_hist, receiver_rx) =
        start_local_service(receiver_dir.path(), "接收端");
    receiver_svc.set_private_receiver(true);

    let code = receiver_svc.begin_pairing().unwrap();
    let receiver_addr: SocketAddr = ([127, 0, 0, 1], receiver_svc.port()).into();
    sender_svc.join_pairing(receiver_addr, code);
    wait_event(&sender_rx, |ev| matches!(ev, SyncEvent::Paired { .. }));
    wait_event(&receiver_rx, |ev| matches!(ev, SyncEvent::Paired { .. }));

    let s1 = "pw-svc-live-甲-101";
    let s2 = "pw-svc-live-乙-202";
    assert!(sender_svc.send_private(Secret::new(s1.into()).unwrap()));
    assert_eq!(
        wait_event(&sender_rx, |ev| {
            matches!(ev, SyncEvent::PrivateSent { .. } | SyncEvent::PrivateFailed)
        }),
        SyncEvent::PrivateSent { count: 1 }
    );
    let (stale_id, peek1) = receiver_svc.private_vault().peek().unwrap();
    assert_eq!(peek1.as_str(), s1);

    // 新私密投递覆盖旧槽，旧 slot_id 绝不可误删新秘密，消费后触发同步亦绝不复活。
    assert!(sender_svc.send_private(Secret::new(s2.into()).unwrap()));
    assert_eq!(
        wait_event(&sender_rx, |ev| {
            matches!(ev, SyncEvent::PrivateSent { .. } | SyncEvent::PrivateFailed)
        }),
        SyncEvent::PrivateSent { count: 1 }
    );
    assert!(!receiver_svc.private_vault().consume(stale_id));
    let (cur_id, peek2) = receiver_svc.private_vault().peek().unwrap();
    assert_eq!(peek2.as_str(), s2);
    assert!(receiver_svc.private_vault().consume(cur_id));
    assert!(!receiver_svc.private_vault().pending());

    sender_svc.notify_changed();
    receiver_svc.notify_changed();

    // 验证长连接 2s 半开超时后回退短连接送达：消费即焚后，迟到的长连接重复帧绝不复活。
    let delayed = DelayedLongReceiver::spawn();
    PeerBook::open(&fallback_dir.path().join("peers.json"))
        .unwrap()
        .add(
            &delayed.identity.public,
            "慢响应端".into(),
            Some(delayed.address.to_string()),
        )
        .unwrap();
    let (fb_sender, fb_hist, fb_rx) = start_local_service(fallback_dir.path(), "回退发送端");

    let s3 = "pw-timeout-fallback-丙-303";
    assert!(fb_sender.send_private(Secret::new(s3.into()).unwrap()));
    assert_eq!(
        wait_event(&fb_rx, |ev| {
            matches!(ev, SyncEvent::PrivateSent { .. } | SyncEvent::PrivateFailed)
        }),
        SyncEvent::PrivateSent { count: 1 }
    );
    assert_eq!(delayed.short_hits.load(Ordering::Acquire), 1);
    let (fb_slot, fb_sec) = delayed.vault.peek().unwrap();
    assert_eq!(fb_sec.as_str(), s3);
    assert!(delayed.vault.consume(fb_slot));
    assert!(!delayed.vault.pending());

    delayed.release_long();
    let wait_late = Instant::now();
    while delayed.long_done.load(Ordering::Acquire) == 0
        && wait_late.elapsed() < Duration::from_secs(5)
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(delayed.long_done.load(Ordering::Acquire), 1);
    assert!(!delayed.vault.pending());
    assert!(delayed.vault.peek().is_none());

    assert_eq!(sender_hist.len(), 0);
    assert_eq!(receiver_hist.len(), 0);
    assert_eq!(fb_hist.len(), 0);

    let secrets = [s1, s2, s3];
    drop((sender_svc, receiver_svc, fb_sender, delayed));
    assert_no_private_files_or_plaintext(sender_dir.path(), &secrets);
    assert_no_private_files_or_plaintext(receiver_dir.path(), &secrets);
    assert_no_private_files_or_plaintext(fallback_dir.path(), &secrets);
}
