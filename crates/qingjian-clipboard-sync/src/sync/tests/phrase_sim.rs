//! 128 轮固定种子短语 V2（`qingjian_learning::phrase_sync`）并发收敛、跨端分组保留、复活清 `hidden` 与 0.6.5 V1 互操作仿真。

use super::prng::Prng;
use qingjian_learning::{DEFAULT_GROUP, Phrase, SyncedPhrase, SyncedPhrases};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub(super) const PHRASE_SIM_BASE_SEED: u64 = 0x5B01_2026_982A_5EED;
pub(super) const PHRASE_SIM_ROUNDS: u64 = 128;

const KEY_POOL: &[(&str, &str)] = &[
    ("aa", "早安，今天进度正常"),
    ("work", "会议纪要已同步到共享目录"),
    ("meet", "稍后十分钟回电"),
    ("addr", "深圳市南山区科技园"),
    ("mail", "support@example.com"),
    ("1981", "19813451919"),
    ("2026", "2026年度里程碑"),
    ("", "猛人输入法语音校准词"),
    ("", "跨端加密剪贴板"),
    ("git", "git status --short"),
    ("rust", "cargo clippy --all-targets"),
    ("ok", "收到，马上处理"),
];

const GROUPS: &[&str] = &[DEFAULT_GROUP, "工作", "生活", "语音校准", "开发"];

struct PhraseDevice {
    dir: PathBuf,

    sync: SyncedPhrases,

    local: Vec<Phrase>,
}

impl PhraseDevice {
    fn new(dir: PathBuf) -> Self {
        std::fs::create_dir_all(&dir).unwrap();
        let sync = SyncedPhrases::new(&dir);
        Self {
            dir,
            sync,
            local: Vec::new(),
        }
    }

    fn upsert_local(&mut self, phrase: Phrase) {
        let target_id = SyncedPhrases::id(&phrase);
        if let Some(slot) = self
            .local
            .iter_mut()
            .find(|existing| SyncedPhrases::id(existing) == target_id)
        {
            *slot = phrase;
        } else {
            self.local.push(phrase);
        }
    }

    fn remove_local_by_id(&mut self, id: &str) {
        self.local
            .retain(|existing| SyncedPhrases::id(existing) != id);
    }

    fn hidden_set(&self) -> BTreeSet<String> {
        let path = self.dir.join("phrase-sync-hidden.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<String>>(&bytes)
                .unwrap_or_default()
                .into_iter()
                .collect(),
            Err(_) => BTreeSet::new(),
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn exchange_shuffled(devices: &[PhraseDevice], src: usize, dst: usize, rng: &mut Prng, seed: u64) {
    if src == dst {
        return;
    }
    let mut snap = devices[src]
        .sync
        .v2_snapshot(&devices[src].local)
        .unwrap_or_else(|e| panic!("v2_snapshot failed (seed=0x{seed:016x}): {e}"));
    rng.shuffle(&mut snap);
    // 随机注入重复条目验证乱序+重复投递幂等性。
    if !snap.is_empty() && rng.chance(1, 2) {
        let dup = snap[rng.range(snap.len())].clone();
        snap.push(dup);
        rng.shuffle(&mut snap);
    }
    devices[dst]
        .sync
        .receive_v2(&snap)
        .unwrap_or_else(|e| panic!("receive_v2 failed (seed=0x{seed:016x}): {e}"));
}

fn run_single_phrase_round(
    round_idx: u64,
    seed: u64,
    rng: &mut Prng,
    preserved_group_checks: &mut usize,
    revival_checks: &mut usize,
    v1_interop_checks: &mut usize,
    same_ts_tiebreak_checks: &mut usize,
) {
    let temp = tempfile::tempdir().unwrap();
    let mut devs: Vec<PhraseDevice> = (0..3)
        .map(|idx| PhraseDevice::new(temp.path().join(format!("dev-{idx}"))))
        .collect();

    let mut ts = now_ms() - 60_000;
    let mut deleted_history: Vec<Phrase> = Vec::new();
    let mut expected_preserved_groups: BTreeMap<String, String> = BTreeMap::new();

    let steps = rng.between(18, 28);
    for _ in 0..steps {
        let op = rng.range(100);
        let d = rng.range(3);

        if op < 35 {
            // 并发新增或同键更新属性（分组/权重/启用状态）。
            let (code, text) = KEY_POOL[rng.range(KEY_POOL.len())];
            let group = GROUPS[rng.range(GROUPS.len())];
            let phrase = Phrase {
                text: (*text).to_owned(),
                group: (*group).to_owned(),
                code: (*code).to_owned(),
                weight: rng.between(1, 200) as u32,
                enabled: rng.chance(3, 4),
            };
            ts = ts.max(now_ms()) + rng.between(5, 80) as i64;
            let entry = SyncedPhrase::live(&phrase, ts);
            expected_preserved_groups.remove(&entry.id);
            devs[d]
                .sync
                .receive_v2(std::slice::from_ref(&entry))
                .unwrap();
            devs[d].upsert_local(phrase);
        } else if op < 55 {
            // 并发删除：真实写入 `phrase-sync-hidden.json` 与 V2 墓碑。
            let visible = devs[d].sync.merged(&devs[d].local).unwrap();
            if !visible.is_empty() {
                let victim = visible[rng.range(visible.len())].clone();
                let victim_id = SyncedPhrases::id(&victim);
                devs[d].remove_local_by_id(&victim_id);
                devs[d]
                    .sync
                    .hide(std::slice::from_ref(&victim), &devs[d].local)
                    .unwrap();
                ts = ts.max(now_ms()) + rng.between(5, 50) as i64;
                let tomb = SyncedPhrase::tombstone(&victim, ts);
                devs[d]
                    .sync
                    .receive_v2(std::slice::from_ref(&tomb))
                    .unwrap();
                expected_preserved_groups.remove(&victim_id);
                deleted_history.push(victim);
            }
        } else if op < 72 {
            // 删后同键复活：必须清除目标端 `hidden` 并恢复可见。
            if !deleted_history.is_empty() {
                let base = deleted_history[rng.range(deleted_history.len())].clone();
                let revived_phrase = Phrase {
                    text: base.text,
                    group: GROUPS[rng.between(1, GROUPS.len() - 1)].to_owned(),
                    code: base.code,
                    weight: rng.between(10, 150) as u32,
                    enabled: true,
                };
                ts = ts.max(now_ms()) + rng.between(10, 90) as i64;
                let entry = SyncedPhrase::live(&revived_phrase, ts);
                devs[d]
                    .sync
                    .receive_v2(std::slice::from_ref(&entry))
                    .unwrap();
                devs[d].upsert_local(revived_phrase);
                *revival_checks += 1;
            }
        } else if op < 86 {
            // 桌面端无分组保存：真实调用 `with_existing_groups` 验证不抹掉其他设备同步来的非默认分组。
            let snap = devs[d].sync.v2_snapshot(&devs[d].local).unwrap();
            let candidates: Vec<&SyncedPhrase> = snap
                .iter()
                .filter(|e| !e.deleted && !e.group.is_empty() && e.group != DEFAULT_GROUP)
                .collect();
            if !candidates.is_empty() {
                let target = candidates[rng.range(candidates.len())];
                let original_group = target.group.clone();
                let desktop_draft = Phrase {
                    text: target.text.clone(),
                    group: DEFAULT_GROUP.to_owned(),
                    code: target.code.clone(),
                    weight: rng.between(5, 120) as u32,
                    enabled: target.enabled,
                };
                let preserved = devs[d]
                    .sync
                    .with_existing_groups(std::slice::from_ref(&desktop_draft))
                    .unwrap();
                assert_eq!(
                    preserved[0].group, original_group,
                    "with_existing_groups lost custom group at round={round_idx}, seed=0x{seed:016x}"
                );
                ts = ts.max(now_ms()) + rng.between(5, 60) as i64;
                let updated = SyncedPhrase::live(&preserved[0], ts);
                expected_preserved_groups.insert(updated.id.clone(), original_group);
                devs[d]
                    .sync
                    .receive_v2(std::slice::from_ref(&updated))
                    .unwrap();
                devs[d].upsert_local(preserved[0].clone());
                *preserved_group_checks += 1;
            }
        } else if op < 93 {
            // 小概率同 `updated_at` 并发冲突决胜：两台设备在严格同一毫秒时间戳写入不同属性或删除墓碑。
            let (code, text) = KEY_POOL[rng.range(KEY_POOL.len())];
            let peer = (d + 1 + rng.range(2)) % 3;
            ts = ts.max(now_ms()) + rng.between(1, 20) as i64;
            let p_a = Phrase {
                text: (*text).to_owned(),
                group: GROUPS[rng.range(GROUPS.len())].to_owned(),
                code: (*code).to_owned(),
                weight: rng.between(1, 200) as u32,
                enabled: rng.chance(1, 2),
            };
            let p_b = Phrase {
                text: (*text).to_owned(),
                group: GROUPS[rng.range(GROUPS.len())].to_owned(),
                code: (*code).to_owned(),
                weight: rng.between(1, 200) as u32,
                enabled: rng.chance(1, 2),
            };
            let entry_a = SyncedPhrase::live(&p_a, ts);
            expected_preserved_groups.remove(&entry_a.id);
            devs[d]
                .sync
                .receive_v2(std::slice::from_ref(&entry_a))
                .unwrap();
            devs[d].upsert_local(p_a);

            if rng.chance(1, 3) {
                let tomb_b = SyncedPhrase::tombstone(&p_b, ts);
                devs[peer].remove_local_by_id(&tomb_b.id);
                devs[peer]
                    .sync
                    .receive_v2(std::slice::from_ref(&tomb_b))
                    .unwrap();
                deleted_history.push(p_b);
            } else {
                let entry_b = SyncedPhrase::live(&p_b, ts);
                devs[peer]
                    .sync
                    .receive_v2(std::slice::from_ref(&entry_b))
                    .unwrap();
                devs[peer].upsert_local(p_b);
            }
            *same_ts_tiebreak_checks += 1;
        } else {
            // 穿插随机乱序单向对账。
            let peer = (d + 1 + rng.range(2)) % 3;
            exchange_shuffled(&devs, d, peer, rng, seed);
        }
    }

    // 保底注入一条非默认分组短语 + 一次 V2 删除 + 一次 0.6.5 V1 老客户端互操作（含旧已删条目与 V1 新增条目）。
    let v1_blocked = Phrase {
        text: format!("v1-deleted-never-resurrect-r{round_idx}"),
        group: "工作".to_owned(),
        code: "oldv".to_owned(),
        weight: 15,
        enabled: true,
    };
    let v1_blocked_id = SyncedPhrases::id(&v1_blocked);
    devs[0]
        .sync
        .hide(std::slice::from_ref(&v1_blocked), &devs[0].local)
        .unwrap();
    ts = ts.max(now_ms()) + 10;
    devs[0]
        .sync
        .receive_v2(&[SyncedPhrase::tombstone(&v1_blocked, ts)])
        .unwrap();

    let v1_fresh = Phrase {
        text: format!("v1-legacy-new-entry-r{round_idx}"),
        group: "老端分组".to_owned(),
        code: "leg".to_owned(),
        weight: 25,
        enabled: true,
    };
    let v1_fresh_id = SyncedPhrases::id(&v1_fresh);
    // 0.6.5 V1 节点把已删短语和新短语一起推给设备 0 的旧 V1 `receive` 接口。
    devs[0]
        .sync
        .receive(&[v1_blocked.clone(), v1_fresh.clone()])
        .unwrap();
    ts = ts.max(now_ms()) + 10;
    *v1_interop_checks += 1;

    // 再注入一次明确的远端删后复活验证 `hidden` 清除：设备 1 先删，设备 2 以更新时间戳复活。
    let revive_target = Phrase {
        text: format!("revive-clear-hidden-r{round_idx}"),
        group: "开发".to_owned(),
        code: "rev".to_owned(),
        weight: 88,
        enabled: true,
    };
    let revive_id = SyncedPhrases::id(&revive_target);
    devs[1]
        .sync
        .hide(std::slice::from_ref(&revive_target), &devs[1].local)
        .unwrap();
    assert!(
        devs[1].hidden_set().contains(&revive_id),
        "precondition hidden set must contain deleted id (round={round_idx}, seed=0x{seed:016x})"
    );
    ts = ts.max(now_ms()) + 50;
    devs[2]
        .sync
        .receive_v2(&[SyncedPhrase::live(&revive_target, ts)])
        .unwrap();
    devs[2].upsert_local(revive_target.clone());

    // 乱序重复全网对账（确保 3 台设备双向图完整传播）。
    let mut all_directed = vec![(0, 1), (1, 2), (2, 0), (0, 2), (2, 1), (1, 0)];
    for _ in 0..2 {
        rng.shuffle(&mut all_directed);
        for &(src, dst) in &all_directed {
            exchange_shuffled(&devs, src, dst, rng, seed);
        }
    }

    // 断言 1：3 台设备 V2 完整快照（含存活条目与墓碑全部字段）100% 一致。
    let snap0 = devs[0].sync.v2_snapshot(&devs[0].local).unwrap();
    let snap1 = devs[1].sync.v2_snapshot(&devs[1].local).unwrap();
    let snap2 = devs[2].sync.v2_snapshot(&devs[2].local).unwrap();
    assert_eq!(
        snap0, snap1,
        "V2 snapshot mismatch dev0 vs dev1 at round={round_idx}, seed=0x{seed:016x}"
    );
    assert_eq!(
        snap1, snap2,
        "V2 snapshot mismatch dev1 vs dev2 at round={round_idx}, seed=0x{seed:016x}"
    );

    // 断言 2：3 台设备可见短语集合（按 id 归一化排序）100% 一致。
    let normalized_merged = |dev: &PhraseDevice| -> BTreeMap<String, Phrase> {
        dev.sync
            .merged(&dev.local)
            .unwrap()
            .into_iter()
            .map(|p| (SyncedPhrases::id(&p), p))
            .collect()
    };
    let m0 = normalized_merged(&devs[0]);
    let m1 = normalized_merged(&devs[1]);
    let m2 = normalized_merged(&devs[2]);
    assert_eq!(
        m0, m1,
        "merged phrases mismatch dev0 vs dev1 at round={round_idx}, seed=0x{seed:016x}"
    );
    assert_eq!(
        m1, m2,
        "merged phrases mismatch dev1 vs dev2 at round={round_idx}, seed=0x{seed:016x}"
    );

    // 断言 3：删后复活条目在 3 台设备的 hidden 文件中均已清除且全部可见。
    for (idx, dev) in devs.iter().enumerate() {
        assert!(
            !dev.hidden_set().contains(&revive_id),
            "hidden id not cleared on dev{idx} at round={round_idx}, seed=0x{seed:016x}"
        );
    }
    assert_eq!(
        m0.get(&revive_id),
        Some(&revive_target),
        "revived phrase missing at round={round_idx}, seed=0x{seed:016x}"
    );

    // 断言 4：0.6.5 V1 重放的已删短语 0 复活，V1 新增短语在 3 端 100% 可见且保留其分组。
    assert!(
        !m0.contains_key(&v1_blocked_id),
        "V1 resurrected V2-deleted phrase at round={round_idx}, seed=0x{seed:016x}"
    );
    assert_eq!(
        m0.get(&v1_fresh_id).map(|p| p.group.as_str()),
        Some("老端分组"),
        "V1 fresh phrase or group lost at round={round_idx}, seed=0x{seed:016x}"
    );

    // 断言 5：未被后续更新覆盖的 `with_existing_groups` 条目均保留非默认分组。
    for (id, expected_group) in &expected_preserved_groups {
        if let Some(live) = m0.get(id) {
            assert_ne!(
                live.group, DEFAULT_GROUP,
                "custom group degraded to default for {id} (expected at least non-default, was {expected_group}) at round={round_idx}, seed=0x{seed:016x}"
            );
        }
    }
}

#[test]
fn deterministic_128_rounds_phrase_v2_concurrent_convergence_and_v1_interop() {
    let mut preserved_group_checks = 0usize;
    let mut revival_checks = 0usize;
    let mut v1_interop_checks = 0usize;
    let mut same_ts_tiebreak_checks = 0usize;

    for round_idx in 0..PHRASE_SIM_ROUNDS {
        let (seed, mut rng) = Prng::derive(PHRASE_SIM_BASE_SEED, round_idx);
        run_single_phrase_round(
            round_idx,
            seed,
            &mut rng,
            &mut preserved_group_checks,
            &mut revival_checks,
            &mut v1_interop_checks,
            &mut same_ts_tiebreak_checks,
        );
    }

    assert!(
        preserved_group_checks > 32,
        "non-vacuous group preservation checks"
    );
    assert!(revival_checks > 32, "non-vacuous revival checks");
    assert!(
        same_ts_tiebreak_checks > 32,
        "non-vacuous same updated_at tie-break checks: {same_ts_tiebreak_checks}"
    );
    assert_eq!(v1_interop_checks as u64, PHRASE_SIM_ROUNDS);
}
