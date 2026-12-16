//! 128 轮固定种子多端剪贴板收敛、真实中途字节流断链恢复与快时钟防重传风暴确定性状态机仿真。

use super::pipe::{DuplexPipe, ResponderWorker};
use super::prng::Prng;
use crate::channel::{
    Opening, accept, connect, generate_pair_code, pair_host, pair_join, read_opening,
};
use crate::error::SyncError;
use crate::identity::Identity;
use crate::peers::PeerBook;
use crate::record::{Record, RecordKind, Stamp};
use crate::sync::{Progress, Replica, run_initiator, run_responder, wanted_at};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

pub(super) const CLIPBOARD_SIM_BASE_SEED: u64 = 0x5B01_2026_C11B_5EED;
pub(super) const CLIPBOARD_SIM_ROUNDS: u64 = 128;

#[derive(Clone, Default)]
struct SimReplica(BTreeMap<String, Record>);

impl Replica for SimReplica {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        Ok(self.0.values().map(|r| r.stamp.clone()).collect())
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        Ok(self.0.get(id).cloned())
    }

    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        self.0.insert(record.stamp.id.clone(), record);
        Ok(())
    }
}

struct SimNode {
    identity: Identity,

    book: PeerBook,

    replica: SimReplica,

    online: bool,

    fast_clock: bool,
}

impl SimNode {
    fn new(identity: Identity, peers_path: &std::path::Path, fast_clock: bool) -> Self {
        Self {
            identity,
            book: PeerBook::open(peers_path).unwrap(),
            replica: SimReplica::default(),
            online: true,
            fast_clock,
        }
    }
}

#[derive(Default)]
struct ClipboardSimCounters {
    images: usize,
    large_records: usize,
    tombstones: usize,
    mid_stream_recoveries: usize,
    data_stage_recoveries: usize,
}

fn pair_two_nodes(
    worker: &ResponderWorker,
    nodes: &mut [SimNode],
    a: usize,
    b: usize,
    rng: &mut Prng,
    seed: u64,
) {
    if a == b {
        return;
    }
    let code = generate_pair_code().unwrap();
    let (pipe_join, mut pipe_host) = DuplexPipe::pair(rng.between(64, 4096), rng.between(64, 4096));
    let id_a = nodes[a].identity.clone();
    let id_b = nodes[b].identity.clone();
    let code_host = code.clone();

    let host_rx = worker.run(move || {
        let opening = read_opening(&mut pipe_host).unwrap();
        assert_eq!(opening, Opening::Pair, "seed=0x{seed:016x}");
        let ch = pair_host(pipe_host, &id_b, &code_host).unwrap();
        *ch.remote()
    });
    let ch_join = pair_join(pipe_join, &id_a, &code).unwrap();
    let pub_b = *ch_join.remote();
    let pub_a = host_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    nodes[a]
        .book
        .add(&pub_b, format!("node-{b}"), None)
        .unwrap();
    nodes[b]
        .book
        .add(&pub_a, format!("node-{a}"), None)
        .unwrap();
}

fn sync_pair_with_fault(
    worker: &ResponderWorker,
    nodes: &mut [SimNode],
    initiator: usize,
    responder: usize,
    rng: &mut Prng,
    fail_init: Option<usize>,
    fail_resp: Option<usize>,
) -> Result<(usize, usize, usize), SyncError> {
    let (pipe_init, mut pipe_resp) = DuplexPipe::pair_with_fault(
        rng.between(48, 4096),
        rng.between(48, 4096),
        fail_init,
        fail_resp,
    );
    let id_init = nodes[initiator].identity.clone();
    let id_resp = nodes[responder].identity.clone();
    let init_allowed: BTreeSet<String> = nodes[initiator]
        .book
        .peers()
        .iter()
        .map(|p| p.device_id.clone())
        .collect();
    let resp_allowed: BTreeSet<String> = nodes[responder]
        .book
        .peers()
        .iter()
        .map(|p| p.device_id.clone())
        .collect();

    let mut rep_init = nodes[initiator].replica.clone();
    let mut rep_resp = nodes[responder].replica.clone();

    let resp_rx = worker.run(move || {
        let mut recv_events = 0usize;
        let res = (|| {
            let opening = read_opening(&mut pipe_resp)?;
            if opening != Opening::Sync {
                return Err(SyncError::Protocol("unexpected opening".into()));
            }
            let mut ch = accept(pipe_resp, &id_resp, |k| {
                resp_allowed.contains(&crate::service::device_id_of(k))
            })?;
            run_responder(&mut ch, &mut rep_resp, &mut |prog| {
                if matches!(prog, Progress::Receiving) {
                    recv_events += 1;
                }
            })
        })();
        (res, rep_resp, recv_events)
    });

    let mut recv_ev_init = 0usize;
    let res_init = (|| {
        let mut ch = connect(pipe_init, &id_init, |k| {
            init_allowed.contains(&crate::service::device_id_of(k))
        })?;
        run_initiator(&mut ch, &mut rep_init, &mut |prog| {
            if matches!(prog, Progress::Receiving) {
                recv_ev_init += 1;
            }
        })
    })();
    let (res_resp, rep_resp, recv_ev_resp) = resp_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // 保留断链前已完整落库的记录，真实检验半途部分应用后重连收敛的幂等性。
    nodes[initiator].replica = rep_init;
    nodes[responder].replica = rep_resp;
    let applied_init = res_init?;
    let applied_resp = res_resp?;
    Ok((applied_init, applied_resp, recv_ev_init + recv_ev_resp))
}

fn is_mid_stream_disconnect(err: &SyncError) -> bool {
    matches!(
        err,
        SyncError::Io(io_err)
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
            )
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn run_single_clipboard_round(
    worker: &ResponderWorker,
    identities: &[Identity; 4],
    round_idx: u64,
    seed: u64,
    rng: &mut Prng,
    counters: &mut ClipboardSimCounters,
) {
    let temp = tempfile::tempdir().unwrap();
    let device_count = rng.between(3, 4);
    let fast_idx = rng.range(device_count);
    let mut nodes: Vec<SimNode> = (0..device_count)
        .map(|idx| {
            let peers_file = temp.path().join(format!("peers-{idx}.json"));
            SimNode::new(identities[idx].clone(), &peers_file, idx == fast_idx)
        })
        .collect();

    let mut order: Vec<usize> = (0..device_count).collect();
    rng.shuffle(&mut order);
    let mut paired_edges = Vec::new();
    for pos in 1..device_count {
        let u = order[pos];
        let v = order[rng.range(pos)];
        pair_two_nodes(worker, &mut nodes, u, v, rng, seed);
        paired_edges.push((u, v));
    }
    if device_count == 4 && rng.chance(1, 2) {
        let extra = (order[2], order[3]);
        if !paired_edges.contains(&extra) && !paired_edges.contains(&(extra.1, extra.0)) {
            pair_two_nodes(worker, &mut nodes, extra.0, extra.1, rng, seed);
            paired_edges.push(extra);
        }
    }

    let base_now = now_ms();
    let mut normal_clock = base_now - 90_000;
    let mut fast_clock = base_now + 10 * 60 * 1000;
    let mut op_seq = 0usize;

    let steps = rng.between(16, 24);
    for _ in 0..steps {
        let action = rng.range(100);
        if action < 42 {
            let dev = rng.range(device_count);
            op_seq += 1;
            let ts = if nodes[dev].fast_clock {
                fast_clock += rng.between(10, 500) as i64;
                fast_clock
            } else {
                normal_clock += rng.between(10, 500) as i64;
                normal_clock
            };
            let kind_pick = rng.range(10);
            let record = if kind_pick < 5 {
                Record::text(format!("sim-r{round_idx}-op{op_seq}-节点{dev}-文本"), ts)
            } else if kind_pick < 8 {
                let len = rng.between(128, 4096);
                let bytes: Vec<u8> = (0..len)
                    .map(|i| ((i.wrapping_mul(37).wrapping_add(op_seq)) & 0xff) as u8)
                    .collect();
                counters.images += 1;
                Record::image(bytes, "png".into(), ts)
            } else {
                let len = rng.between(72 * 1024, 140 * 1024);
                counters.large_records += 1;
                if rng.chance(1, 2) {
                    Record::text("大".repeat(len / 3), ts)
                } else {
                    counters.images += 1;
                    let bytes: Vec<u8> = (0..len).map(|i| ((i + op_seq) & 0xff) as u8).collect();
                    Record::image(bytes, "png".into(), ts)
                }
            };
            nodes[dev].replica.0.insert(record.stamp.id.clone(), record);
        } else if action < 60 {
            let dev = rng.range(device_count);
            let candidates: Vec<(Stamp, RecordKind)> = nodes[dev]
                .replica
                .0
                .values()
                .filter(|r| {
                    !r.stamp.deleted && (nodes[dev].fast_clock || r.stamp.at <= base_now + 60_000)
                })
                .map(|r| (r.stamp.clone(), r.kind))
                .collect();
            if !candidates.is_empty() {
                let (mut stamp, kind) = candidates[rng.range(candidates.len())].clone();
                stamp.at = if nodes[dev].fast_clock {
                    fast_clock = fast_clock.max(stamp.at) + rng.between(10, 400) as i64;
                    fast_clock
                } else {
                    normal_clock = normal_clock.max(stamp.at) + rng.between(10, 400) as i64;
                    normal_clock
                };
                let tomb = Record::tombstone(stamp, kind);
                nodes[dev].replica.0.insert(tomb.stamp.id.clone(), tomb);
                counters.tombstones += 1;
            }
        } else if action < 70 {
            let dev = rng.range(device_count);
            nodes[dev].online = !nodes[dev].online;
        } else if action < 84 {
            // 真实注入发送/接收中途字节流断链（覆盖 <=199B 握手期与 >199B 数据帧期）。
            let (u, v) = paired_edges[rng.range(paired_edges.len())];
            if nodes[u].online && nodes[v].online {
                let (init, resp) = if rng.chance(1, 2) { (u, v) } else { (v, u) };
                let cut_at = if rng.chance(1, 2) {
                    rng.between(1, 199)
                } else {
                    rng.between(260, 16 * 1024)
                };
                let (f_init, f_resp) = if rng.chance(1, 2) {
                    (Some(cut_at), None)
                } else {
                    (None, Some(cut_at))
                };
                if let Err(err) =
                    sync_pair_with_fault(worker, &mut nodes, init, resp, rng, f_init, f_resp)
                {
                    assert!(
                        is_mid_stream_disconnect(&err),
                        "unexpected error on mid-stream cut at round={round_idx}, seed=0x{seed:016x}: {err:?}"
                    );
                    counters.mid_stream_recoveries += 1;
                    if cut_at > 199 {
                        counters.data_stage_recoveries += 1;
                    }
                }
            }
        } else {
            let (u, v) = paired_edges[rng.range(paired_edges.len())];
            if nodes[u].online && nodes[v].online {
                let (init, resp) = if rng.chance(1, 2) { (u, v) } else { (v, u) };
                sync_pair_with_fault(worker, &mut nodes, init, resp, rng, None, None)
                    .unwrap_or_else(|e| {
                        panic!("sync failed at round={round_idx}, seed=0x{seed:016x}: {e}")
                    });
            }
        }
    }

    // 保证每轮覆盖快时钟记录，且至少触发过 1 次跨帧传输中途字节流断链并在重连后收敛。
    op_seq += 1;
    fast_clock += 100;
    let mandatory_fast = Record::image(
        (0..(72 * 1024))
            .map(|i| ((i + op_seq) & 0xff) as u8)
            .collect(),
        "png".into(),
        fast_clock,
    );
    counters.images += 1;
    counters.large_records += 1;
    nodes[fast_idx]
        .replica
        .0
        .insert(mandatory_fast.stamp.id.clone(), mandatory_fast);

    for node in &mut nodes {
        node.online = true;
    }
    let (u, v) = paired_edges
        .iter()
        .copied()
        .find(|&(u, v)| u == fast_idx || v == fast_idx)
        .expect("connected spanning tree must include fast_idx");
    let cut_at = rng.between(260, 48 * 1024);
    let (init, resp) = if u == fast_idx { (u, v) } else { (v, u) };
    let err = sync_pair_with_fault(worker, &mut nodes, init, resp, rng, Some(cut_at), None)
        .expect_err(&format!(
            "expected >199B data-stage disconnect on 72KB fast_idx edge at round={round_idx}, seed=0x{seed:016x}"
        ));
    assert!(
        is_mid_stream_disconnect(&err),
        "unexpected mid-stream error at round={round_idx}, seed=0x{seed:016x}: {err:?}"
    );
    counters.mid_stream_recoveries += 1;
    counters.data_stage_recoveries += 1;

    for _ in 0..3 {
        let mut schedule = paired_edges.clone();
        rng.shuffle(&mut schedule);
        for &(u, v) in &schedule {
            let (first, second) = if rng.chance(1, 2) { (u, v) } else { (v, u) };
            sync_pair_with_fault(worker, &mut nodes, first, second, rng, None, None)
                .unwrap_or_else(|e| {
                    panic!("converge failed at round={round_idx}, seed=0x{seed:016x}: {e}")
                });
        }
    }

    let ref_map = &nodes[0].replica.0;
    assert!(
        !ref_map.is_empty(),
        "non-vacuous check failed at round={round_idx}, seed=0x{seed:016x}"
    );
    for (idx, node) in nodes.iter().enumerate().skip(1) {
        assert_eq!(
            ref_map.keys().collect::<Vec<_>>(),
            node.replica.0.keys().collect::<Vec<_>>(),
            "id set mismatch on node {idx} at round={round_idx}, seed=0x{seed:016x}"
        );
        for (id, rec0) in ref_map {
            let rec_i = &node.replica.0[id];
            assert_eq!(
                (
                    rec0.stamp.deleted,
                    rec0.kind,
                    &rec0.text,
                    &rec0.image,
                    &rec0.extension
                ),
                (
                    rec_i.stamp.deleted,
                    rec_i.kind,
                    &rec_i.text,
                    &rec_i.image,
                    &rec_i.extension
                ),
                "payload/tombstone mismatch for {id} on node {idx} at round={round_idx}, seed=0x{seed:016x}"
            );
            if rec0.stamp.at <= base_now && rec_i.stamp.at <= base_now {
                assert_eq!(
                    rec0.stamp.at, rec_i.stamp.at,
                    "normal timestamp mismatch for {id} at round={round_idx}, seed=0x{seed:016x}"
                );
            }
        }
    }

    let check_now = now_ms() + 1_500;
    for &(u, v) in &paired_edges {
        let stamps_u = nodes[u].replica.stamps().unwrap();
        let stamps_v = nodes[v].replica.stamps().unwrap();
        assert!(
            wanted_at(&stamps_u, &stamps_v, check_now).is_empty()
                && wanted_at(&stamps_v, &stamps_u, check_now).is_empty(),
            "retransmit storm detected at round={round_idx}, seed=0x{seed:016x}"
        );
        for (a, b) in [(u, v), (v, u)] {
            let stats = sync_pair_with_fault(worker, &mut nodes, a, b, rng, None, None).unwrap();
            assert_eq!(
                stats,
                (0, 0, 0),
                "post-convergence round transferred records between ({a},{b}) at round={round_idx}, seed=0x{seed:016x}"
            );
        }
    }
}

#[test]
fn deterministic_128_rounds_multi_device_clipboard_convergence_and_zero_retransmit() {
    let worker = ResponderWorker::new();
    let identities = [
        Identity::generate().unwrap(),
        Identity::generate().unwrap(),
        Identity::generate().unwrap(),
        Identity::generate().unwrap(),
    ];
    let mut counters = ClipboardSimCounters::default();
    for round_idx in 0..CLIPBOARD_SIM_ROUNDS {
        let (seed, mut rng) = Prng::derive(CLIPBOARD_SIM_BASE_SEED, round_idx);
        run_single_clipboard_round(
            &worker,
            &identities,
            round_idx,
            seed,
            &mut rng,
            &mut counters,
        );
    }
    assert!(
        counters.images > 0,
        "non-vacuous image records required, got {} (base_seed=0x{CLIPBOARD_SIM_BASE_SEED:016x})",
        counters.images
    );
    assert!(
        counters.large_records > 0,
        "non-vacuous multi-frame large records required, got {} (base_seed=0x{CLIPBOARD_SIM_BASE_SEED:016x})",
        counters.large_records
    );
    assert!(
        counters.tombstones > 0,
        "non-vacuous delete tombstones required, got {} (base_seed=0x{CLIPBOARD_SIM_BASE_SEED:016x})",
        counters.tombstones
    );
    assert!(
        counters.mid_stream_recoveries > 0,
        "non-vacuous mid-stream disconnect recoveries required, got {} (base_seed=0x{CLIPBOARD_SIM_BASE_SEED:016x})",
        counters.mid_stream_recoveries
    );
    assert!(
        counters.data_stage_recoveries >= CLIPBOARD_SIM_ROUNDS as usize,
        "non-vacuous >199B data-stage disconnect recoveries required, got {} (base_seed=0x{CLIPBOARD_SIM_BASE_SEED:016x})",
        counters.data_stage_recoveries
    );
}
