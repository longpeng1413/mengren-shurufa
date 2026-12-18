# 离线语音识别管线与防退化设计（v0.6.10 实证定稿）

本文档与 [voice-and-swipe.md](voice-and-swipe.md) 互补：前者记录跨平台接口分工与识别服务接入，本文档固化 v0.6.10 对标工业级输入法（微信输入法 / 讯飞输入法）重构后的**端到端语音管线、实证参数依据、防误杀纠错算法、历史反模式黑名单与演进预留**。

任何修改 `crates/qingjian-voice-offline/`、`crates/qingjian-core/src/voice_calib/`、`crates/qingjian-core/src/engine/voice.rs`、`crates/qingjian-learning/src/voice_lexicon/` 或双端语音胶水代码的改动，必须先对照本文档，严禁回退已验证红线。

## 1. 端到端语音流水线

```text
麦克风 PCM (16 kHz / i16 -> f32)
  │
  ▼ [1] 音频预处理与切段（qingjian-voice-offline::transcriber::segmenter）
        • SenseVoice（非自回归）：450ms 周期局部预览，超 20s 强切
        • Qwen3-ASR（自回归）：取消短句抢跑，>= 7.0s 且停顿 >= 900ms 切 Pause，
          超长窗（桌面 18s / 安卓 12s）切 Forced；送解码前 90 百分位抗脉冲静音裁剪 + 低增益归一化
  │
  ▼ [2] 解码推理与抗回声重试（qingjian-voice-offline::recognizer / session）
        • 注入 <= 16 词高纯 Prompt 热词
        • is_hotword_echo 检出回声幻觉 -> 立即无热词重试挽回原话（严禁直接清空）
  │
  ▼ [3] 跨段语义标点衔接（segmenter::join_with_cut_kind）
        • CutKind::Pause：仅 14 个纯前导介/连词降级伪句号或伪问号，不伤正常结句与 ？/！
        • CutKind::Forced：紧连粘着词去伪句号无缝续接，其余伪句号降逗号，保正常 ？/！
  │
  ▼ [4] 规范化与口语顺滑（qingjian-core::voice_calib::normalize / calibrate）
        • 空词库不短路，固定顺序：标点归一化 -> 口语顺滑（开关 + 前导标点兜底）-> 版本号 ITN
  │
  ▼ [5] 三段式防误杀校准与中文数字 ITN（qingjian-core::voice_calib::calibrate / homophone / itn）
        • 阶段 A：显式正词与纯热词全量金钟罩（排除左侧 wrong）-> 显式替换 ->
          <= 3 字自学习规则 text_segment 词边界守门 -> ASCII 专词规范化 -> locked_ranges 排序合并
        • 阶段 B：非锁定纯汉字子句滑窗最长匹配，命中显式热词整词 i += len 跳过；
          CharPinyinMap 1/16 主读音隔离 + 词边界护栏 + 整子句 LM 净增益校验 + 同步透传锁定区间
        • 阶段 C（voice_calib/itn/）：仅对非锁定区间执行工业级中文数字 ITN（百分数/小数/负数/
          日期时刻/复合基数与万亿友好格式/读码串/带单位单字），四重防误杀且对阿拉伯数字幂等
  │
  ▼ [6] 有效字符门禁、上屏与无感自学习闭环（is_meaningful_voice_text / trace / voice_lexicon）
        • 双端共用有效字符门禁，过滤纯噪声/孤立标点
        • 退格重打捕捉（erased_chars > 0）-> 累计 2 次激活，重启保留 count == 1 观察条
        • Android 远程直输走只读 previewVoice，不污染手机本地统计与自学习痕迹
```

### 1.1 ASR Prompt 热词治理（`engine/voice.rs` + `voice_calib/lexicon.rs`）

Qwen3-ASR 属于自回归大模型，Prompt 热词过多或混入日常高频词既会稀释注意力，又易诱发“背诵热词名单”的回声幻觉。`Engine::voice_hotwords(limit)` 固定上限 `DEFAULT_VOICE_HOTWORDS = 16`，并严格按四档优先级去重收集：

1. `voice_lexicon` 显式语音词库目标正词（先显式 `wrong => right` 的 `right`，再显式纯热词）；
2. `custom_phrases` 中已启用的**显式 `=>` 纠错规则正词**（无论是否带打字 `code`，均纳入阶段 A 替换与 Prompt 槽位）；
3. `custom_phrases` 中已启用且**无编码（`code.is_empty()`）的纯语音热词**，双端统一按**最新添加优先**遍历（Windows 末尾追加走逆序，Android `PhraseBook` 头部 `insert(0, ...)` 通过 `set_voice_phrases_newest_first(true)` 走正序）；
4. 高置信自学习正词（`count >= 2`），且必须通过语言模型高频日常词过滤（`log_prob < COMMON_LM_WORD_MIN_LOG_PROB`），防止“打开 / 地方 / 提升 / 原版 / 问题 / 意思”等日常词霸占稀缺热词槽。

彻底移出 ASR Prompt 的来源：
- 带 `code` 且不含 `=>` 的普通打字短语；
- `user-words.tsv` 普通用户造词（仅作为后处理阶段 B 最低信任档按严苛门槛参与）。

单热词准入门槛：长度 `2..=10` 字符（过滤单字与过长句），且首尾不得为结构助词/介词/虚词（`PROMPT_EDGE_PARTICLES` 28 字表，如 `的/地/得/了/着/过/和/与/及/或/是/在/把/被/给/对/从/向/将/让/叫/就/也/都/还/又/再/才`）。

### 1.2 阶段 A / 阶段 B 防误杀校准（`voice_calib/calibrate/`）

- **正词全量金钟罩**：在显式替换前/后，把所有显式规则的目标 `right` 与显式纯语音热词在文本中**已正确出现**的位置按最长匹配全部加入 `locked_ranges`，同时排除同词库中作为左侧 `wrong` 的条目（防止残留旧热词 `X` 锁死显式规则 `X => Y`）。
- **锁定区间排序合并**：`apply_ascii_hotwords` 与 `lock_explicit_rights` 结束后，统一 `normalize_locked_ranges` 排序并合并重叠区间，确保阶段 B 顺序扫描不会因乱序漏锁。
- **自学习短词边界守门**：`<= 3` 字的自学习规则（`LEARNED_BOUNDARY_GUARD_MAX_CHARS = 3`）触发前，使用 `sentence::text_segment` 对当前汉字子句切分；若 `wrong` 拦腰切断了原句 LM 最优分词中的多字高频整词，直接拦截跳过（显式规则仍按用户明确意图生效）。
- **同音滑窗整词跳过与双信任档**：
  - 精确命中显式热词时返回 `KeepExact`，外层必须 `i += len` 整词跳过，禁止退回 `i += 1` 拆分内部子串；
  - `Tier::Explicit`（显式热词 + 显式规则纯汉字正词）：支持精确同音、常见模糊音（`zh/z, ch/c, sh/s, in/ing, en/eng, an/ang, n/l, f/h`；2 字模糊音不覆写 LM 已知词）以及收紧后的 3+ 字单字近音（不覆写 LM 已知词，禁止仅靠同声母乱配）；
  - `Tier::UserWord`（`user-words.tsv` 清洗后的 Top 128 高权重词）：拉黑所有显式/自学习 `wrong` 错词，严滤 34 字首尾虚词碎片，要求 `learner.weight(word) >= 2`，**仅允许主读音精确同音**（`is_primary_homophone`），严禁替换原句已是 LM 认识的整词，且要求更高整子句 LM 净增益（3+ 字 `> 1.5`，2 字 `> 2.5`）。
- **词边界护栏 + 整子句 LM 双向校验**：`splits_segmented_word` 禁止任何同音替换拦腰切开原句 LM 最优分词的多字整词；候选整子句由 `score_han_clause` 统一打分（桌面 `MixedModel` 与安卓 `BigramModel` 共用），OOV 新词给以 `NEW_WORD_BASE_LOG_PROB = -15.5` 基线分，按信任档与原词是否为已知词校验 `delta > min_delta`。
- **阶段 C 中文数字 ITN（`voice_calib/itn/`）**：挂载于阶段 B 之后（空词库不短路），阶段 A/B 所有锁定正词、纯热词与替换结果通过 `final_locked_ranges` 原样跳过；覆盖百分数、小数与负数、年份/日期/时刻、大小写复合基数词（含万/亿读写友好格式与进位简称）、3+ 位纯读码串及精确/常规单位单字，并遵循四重防误杀：① 全量锁定区间跳过；② 序数 `第一`~`第十` 保留中文（仅 `第十一` 及以上转数字）；③ `segment_clause_spans` LM 非数字整词守门 + 内置成语/惯用语/星期/历史词兜底表；④ 单/复合约数、概数与孤立「一」泛指严格保持汉字，对已有阿拉伯数字严格幂等。

### 1.3 无感自学习与双端一致性

- **阈值对齐**：`VOICE_LEARNED_THRESHOLD = 2`，与 Windows / Android 设置页「累计两次自动记住并生效」完全一致。
- **重启保观察条**：`sanitize_learned_entries` 加载与写回 `voice-learned.tsv` 时，保留合法的 `count == 1` 待观察条（含尾字单字纠错），凑齐 2 次后自然激活。
- **精准质量过滤（`is_valid_learned_rule`）**：
  - 首字：仅 `'的'` 做单侧拦截（封死 `的X => 底X` / `的XX => 的XY`），`'得' | '了' | '着' | '个'` 仅在**共同首字**时拦截，不拦 `'地'` / `'过'`（保住 `地指 => 地址`、`第方 => 地方`、`过城 => 过程`、`国旅 => 过滤`、`哥人 => 个人`、`老姐 => 了解`）；
  - 尾字：共同尾字 `'的' | '了' | '着'` 拦截，右尾 `'的'` 拦截（防反向毒药），`wrong.len() >= 3` 且左尾 `'的' | '了' | '着'` 拦截（拦 `级别了 => 级别乐`，同时放行 `快了 => 快乐`、`可了 => 可乐`、`客老得 => 克劳德`、`道得 => 道德`、`直得 => 值得`、`决得 => 觉得`）。
- **无退格不误学**：`VoiceCommitTrace` 在 `erased_chars == 0` 时绝不触发 `match_unique_two_letter_prefix` 与纯汉字误学，并校验词边界与标点边界；3 字词首字虚词且用户仅改中间字时收缩为 2 字核心规则（`right - (left + 1) >= 2`）。
- **双端共享卫生**：
  - `qingjian_core::is_meaningful_voice_text` 统一过滤纯标点/噪声符号，Windows Server 与 Android Core 共用；
  - Android 远程语音直输电脑调用只读 `Engine::preview_voice`（不走 `commit_voice`，绝不写入手机本地历史、统计与 `voice_trace`）；
  - Android 空白结果不得早退跳过 `After.HIDE` 收起语音面板；
  - `qingjian_learning::count_voice_phrases` 与引擎加载口径保持一致（含带码 `=>` 规则）。

## 2. 关键实证参数表与设计依据

| 模块与常量 | 实证定稿值 | 所在文件 | 设计依据与实测收益 |
|---|---|---|---|
| `PAUSE_MIN_SEGMENT_SECS` | `7.0s` | `qingjian-voice-offline/.../segmenter/mod.rs` | 短于 7 秒的自然口语整段一次送入 Qwen3-ASR，上下文最完整、标点最自然，避免人为碎切破坏语义。 |
| `PAUSE_MIN_MS` / `PAUSE_TAIL_GUARD_MS` | `900ms` / `200ms` | `qingjian-voice-offline/.../segmenter/mod.rs` | 仅在真正的句末大换气停顿处切分，避开说话中 300~600ms 词间气口，并保留 200ms 尾音护边防吞收尾音节。 |
| `AUTOREGRESSIVE_MAX_SEGMENT` / `MIN_CUT` | 桌面 `18s / 12s`<br>安卓 `12s / 8s` | `qingjian-voice-offline/.../segmenter/mod.rs` | 兼顾连续长说不超时与移动端内存安全，与 `QWEN3_MAX_TOTAL_LEN` / `MAX_NEW_TOKENS` 严格匹配。 |
| `QWEN3_MAX_TOTAL_LEN` / `MAX_NEW_TOKENS` | 桌面 `768 / 256`<br>安卓 `512 / 160` | `qingjian-voice-offline/src/recognizer.rs` | 桌面撑满 18s 长窗与 16 词 Prompt 不截断，安卓保守控 KV Cache 峰值防低内存设备 OOM。 |
| 取消自回归 2.2s 阻塞抢跑预览 | `partial()` 对自回归直接返回 | `qingjian-voice-offline/.../session/mod.rs` | 单线程串行解码下，2.2s 抢跑会在松手瞬间阻塞最终解码；实测移除后 **6s 短句停说上屏耗时由 `2864ms` 降至 `1748ms`（提速 39%）**，且彻底消灭半句幻觉。 |
| `trim_edge_silence` 90 百分位与上限 | `ref = P90`, `threshold ∈ [0.0018, 0.004]`, `guard = 140ms` | `qingjian-voice-offline/.../segmenter/mod.rs` | 单次按键咔哒脉冲不再拉爆 `max_peak` 导致整段轻声人声被误切。 |
| `has_tail_speech` 最短帧数 | `>= 2` 帧（`40ms`）+ 元音核峰值 | `qingjian-voice-offline/.../segmenter/mod.rs` | 防止停顿切句后误吞句末 `100~150ms` 的清辅音+短元音短词（如“对 / 好 / 吧”）。 |
| `AUTOREGRESSIVE_POLL_EVERY` | `120ms` | `qingjian-voice-offline/.../session/mod.rs` | 及时捕捉 `900ms` 句末停顿，在用户换气间隙后台先算前段，缩短长段停说等待。 |
| `DEFAULT_VOICE_HOTWORDS` | `16` | `qingjian-core/src/engine/voice.rs` | 少而精：实测 32+ 词会显著推高 Qwen3-ASR 静音/弱音下的热词名单回声概率，16 词兼顾专词召回与零幻觉。 |
| `COMMON_LM_WORD_MIN_LOG_PROB` | `-13.0` | `qingjian-core/src/engine/voice.rs` | 实测产品 `lm.qj` 中日常词 unigram 集中在 `-7.8 ~ -12.6`（如 `问题 -7.81`、`地方 -7.99`、`怎么办 -8.84`、`识别 -11.35`、`时间段 -12.60`），`-13.0` 精准挡住高频普通词挤占 Prompt 槽。 |
| `PRIMARY_RATIO_DENOM` | `16`（`6.25%`） | `qingjian-core/src/voice_calib/pinyin.rs` | 实测真实词库中极罕见次读音如 `的=di` 仅占 `0.21%`、合成次读音基准 `5.0%`；`1/16 (6.25%)` 100% 封死冷门多音字误改，同时完整保住 `血=xie (19.8%)`、`乐=yue (19.1%)`、`重=chong (18.0%)`、`觉=jiao (17.3%)`、`弹=tan (16.0%)`、`得=dei (12.5%)`、`差=chai (10.8%)`、`行=hang (7.4%)` 全部合法高频第二读音。 |
| `NEW_WORD_BASE_LOG_PROB` | `-15.5` | `qingjian-core/.../calibrate/homophone.rs` | 补偿插值 bigram 对已知词的双向回退折扣（`2 * ln(0.2) ≈ -3.22`），使 OOV 专词严格低于真实常见整词（`-7 ~ -15`），又明显高于碎裂单字流（`-18 ~ -55`），消除旧版 `+12.0/+6.0` 强行覆写导致的反向误杀。 |
| `MIN_USER_WORD_VOICE_WEIGHT` / `MAX_USER_VOICE_HOTWORDS` | `2` / `128` | `qingjian-core/src/engine/voice.rs` | 剔除偶发一次敲出的噪声用户词，按使用权重降序截断控制后处理延迟与噪声面。 |
| `LEARNED_BOUNDARY_GUARD_MAX_CHARS` | `3` | `qingjian-core/.../calibrate/mod.rs` | 对短自学习规则启用词边界守门，阻止 `2~3` 字规则切开长整词，同时不误拦用户明确记住的长专词纠错。 |
| `VOICE_LEARNED_THRESHOLD` | `2` | `qingjian-learning/src/voice_lexicon/mod.rs` | 平衡防单次手误误学与真实纠错的可见反馈，与双端设置页文案严格一致。 |

## 3. 反模式黑名单（历史踩坑汇总）

以下做法均已被真实语料证伪，**严禁在任何优化或重构中重新引入**：

1. **短窗碎切与自回归抢跑预览**：将 Qwen3-ASR 设为 `2.4s / 320ms` 切段或在 `2.2s` 定时跑整段抢跑预览，会直接打碎完整语义、制造大量伪句号，并在松手时因单线程推理队列阻塞导致上屏延迟翻倍。
2. **停顿切分下宽泛降级句号**：在 `CutKind::Pause` 下把以 `了 / 的 / 可以 / 吧` 等常见结句词结尾的句号强降为逗号，或把正常 `？/！` 抹平，会毁掉正常多句停顿的标点结构。
3. **检出回声幻觉直接清空文本**：检测到热词名单回声后直接返回空字符串会让用户整段话凭空消失；必须保留原文音频执行一次 `hotwords_csv = None` 的无热词重试挽回。
4. **把普通打字短语或全量 `user-words.tsv` 塞进 ASR Prompt**：会导致带码长文案、低权重碎片词占满热词槽位，把用户刚加的纯语音专词挤出前 16，并诱发模型复读 Prompt。
5. **正词无金钟罩、锁定区间未排序合并、同音滑窗命中只走 `i += 1`**：例如已有规则 `的层配置 => 底层配置` 与 `怎么版 => 怎么办`，若用户词里残留噪声词 `的层` / `怎么版`，未全量保护正词或未整词跳过会导致正确识别出的 `底层配置`、`怎么办` 反被后处理改毁。
6. **允许自动用户词借冷门多音字或覆写 LM 已知词**：如用 `的=di`（占比 `0.21%`）把 `底` 配成 `的`，或用噪声词 `的是` 把 `精准的识别` 改坏；自动词表必须坚持主读音精确同音 + 不覆写 LM 已知整词 + 词边界护栏。
7. **自学习短词不检查词边界**：如自学习记住 `交易时 => 交易是` 或 `一版 => 原版` 后直接盲替换，会把正常词 `交易时间段`、`交易时段`、`第一版` 拦腰改毁为 `交易是间段`、`交易是段`、`第原版`。
8. **自学习清理误杀与无退格误学**：重启清掉 `count == 1` 让用户永远凑不够 2 次；`erased_chars == 0` 触发双字母前缀匹配会把正常继续打字误学为 `AI => 安装`；停用字单侧拦截过宽会永久抹除 `第方 => 地方`、`地指 => 地址`、`客老得 => 克劳德`、`快了 => 快乐` 等合法实词规则。
9. **空词库短路与粗暴正则清洗标点/口头禅**：词库全空时跳过规范化会让 `。。` / `嗯，你好` 失效；粗暴合并相邻标点会破坏英文省略号与路径语法（`...?` 变 `..?`、`../src` 与 `1..10` 变单点、`etc.,` 丢逗号）；不限边界地剥离 `那个` 会吞掉 `"我说，那个。"` 句号或误删 `"那个 Docker"` 中的指示代词。
10. **忽视双端状态与顺序差异**：Android 远程语音直输若调 `commitVoice` 会把发往电脑的文本记进手机本地统计和自学习痕迹；忽视 Android `PhraseBook` 头部插入与 Windows 末尾追加的方向差异，会让一端最新添加的热词反排到队尾。

## 4. 未来演进预留：Two-Pass 可选实时预览架构

当前 Qwen3-ASR 主通路采用“完整长窗一次精修”路线，已实现高准确率与低松手延迟。若未来需要补回“边说边出字”的实时字幕视觉体验，**严禁破坏 Qwen3-ASR 主通路的 `7.0s / 900ms / 18s(12s)` 切段参数或恢复阻塞抢跑预览**，须按以下 Two-Pass（双遍识别）可选架构演进：

- **定位与开关**：作为独立可选设置项（如「实时字幕预览（双遍识别）」，默认关闭或按设备内存门槛启用）；开关关闭时零额外内存、零 CPU 开销，行为与 v0.6.10 完全一致。
- **Pass 1（轻量草稿预览）**：仅在说话过程中，于独立低优先级线程使用非自回归轻量模型（如已内置支持的 SenseVoice，CPU 耗时 ~130ms 级）周期性输出 `TranscriptEvent::Partial` 供 UI 展示编辑态草稿；草稿文本不进入 `Segmenter::done`，绝不参与最终文本拼接，也不阻塞音频采集或 Qwen3-ASR 解码队列。
- **Pass 2（主通路整段精修）**：长停顿（`>= 7.0s` 且 `>= 900ms`）切段或用户松手 `Finish` 时，始终由 Qwen3-ASR 主通路对完整原声长窗执行高精度识别（含 16 词 Prompt、抗回声重试、跨段标点衔接与三段式防误杀校准），产出 `TranscriptEvent::Final` 整体替换 UI 草稿并上屏。
- **资源边界**：SenseVoice 预览识别器与 Qwen3-ASR 主识别器独立空闲回收（移动端低内存设备自动禁用或缩短预览实例空闲 TTL），发生取消或完成事件时立即丢弃在途 Pass 1 任务，确保最终上屏零额外等待。

## 5. 改动前后必跑验证清单

Windows PowerShell 执行前先关闭本机代理转发；若仓库位于中文路径，可按需设置纯英文 `CARGO_TARGET_DIR`：

```powershell
$env:NO_PROXY = 'localhost,127.0.0.1,::1'
# 可选：若仓库位于中文路径，指定纯英文构建缓存目录
# $env:CARGO_TARGET_DIR = '<ascii-cache-dir>\target'
```

### 5.1 核心自动化测试（每次改动必跑，100% 绿灯）

```powershell
# 1. 语音离线识别 + 核心校准/热词/自学习 + 学习落盘 + 双端胶水全量联调测试
cargo test -p qingjian-voice-offline -p qingjian-core -p qingjian-learning -p qingjian-windows-server -p qingjian-android -- --test-threads=2

# 2. 定向验证真实产品词库（data/generated/dict.qj）与语言模型（data/generated/lm.qj）回归
cargo test -p qingjian-windows-server real_product_lm_and_dict_pass_voice_regressions_when_present -- --nocapture

# 3. 零警告 Clippy 与 6 项架构守卫
cargo clippy -p qingjian-voice-offline -p qingjian-core -p qingjian-learning -p qingjian-windows-server -p qingjian-android --all-targets -- -D warnings
python tools/check-arch.py
```

### 5.2 真实 Qwen3-ASR 模型基准对照（改动识别/切段/热词/回声逻辑时必跑）

需本机已安装 Qwen3-ASR-0.6B 模型且 `SHERPA_LIB_DIR`（或 `target/installer/sherpa`）下有 `sherpa-onnx-c-api.dll`：

```powershell
cargo test -p qingjian-voice-offline --test qwen3_asr_benchmark -- --ignored --nocapture
```

对照核验指标：6s 短句停说上屏耗时无回退、长句自然停顿与强切标点无误杀、16 词高纯热词召回正常且静音/短音无名单回声幻觉。
