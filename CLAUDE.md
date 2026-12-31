# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 仓库现状

本工作区为基于青简改版的猛人输入法，当前范围见 `docs/design/mengren-public.md`，进度与剩余项见 `docs/plan/todo.md`；`docs/plan/roadmap.md` 主体为上游路线图。早期 0.3.x～0.5.1 的开发与发版记录见 `docs/notes/history-03x-04x.md`。
Core 平台无关，各平台只做壳；下面的 crate 地图及上游 macOS/Linux 资料继续作为架构参考，不表示本轮要扩展所有平台。

## 目录地图

一行一个，只说它是什么、入口在哪；实现要点（数据文件、常数、生成命令）在 `docs/notes/crate-notes.md`，改了实现要同步那里。

- `crates/qingjian-core`：引擎。`Engine` 是对外唯一门面，`Translator` / `Learner` 等 trait 在 `engine` 模块；拼音解析、纠错、候选、排序、整句、双拼、注音、九宫格（`nine_key`）、英文模式、繁体输出、emoji 与符号都在这里。
- `crates/qingjian-dictionary`：词库（TSV 或 `.qj` mmap），按音节位置二分查询。
- `crates/qingjian-translate`：释义表 `Glossary`、词汇等级表 `LevelTable`。
- `crates/qingjian-learning`：用户侧落盘：词频 / 用户词 / 个人 n-gram / 敲错表（`FrequencyLearner`）、输入日志（`InputLog`）、输入统计（`UsageStats`）、词汇记录（`VocabularyBook`）。
- `crates/qingjian-predict`：云联想 `CloudPredictor`（OpenAI 兼容接口）与释义兜底 `CloudGlossFiller`；`PredictConfig` 是 `[predict]` 分节。
- `crates/qingjian-voice`：云端语音识别，实现 Core 的 `Transcriber`；现在是火山引擎豆包流式语音识别 `VolcengineTranscriber`（WebSocket + rustls，后台线程）。
- `crates/qingjian-voice-offline`：本机离线语音识别，实现 Core 的 `Transcriber`：sherpa-onnx（运行时加载）跑 SenseVoice / Qwen3-ASR，含模型下载、校验、清理；安卓「语音识别」的「本机离线」选项用它。
- `crates/qingjian-lm`：整句转换的 bigram 语言模型 `BigramModel`，另有读知意 `zh.ngram` 的 `TrigramModel` 与插值用的 `MixedModel`。
- `crates/qingjian-neural`：本地神经模型推理，`hanzhang/`（含章字级 Transformer：`CharScorer` 打分、`P2c` 按拼音生成整句）与 `zhiyi/`（知意选词模型）。
- `crates/qingjian-format`：`.qj` 数据容器（mmap 读、零拷贝视图、写入器、哈希索引）。
- `crates/qingjian-platform`：平台层共用：`Config`（TOML 配置）、`extra_dictionaries`、`protocol` 线上类型（Windows Server ↔ DLL，以及 `protocol::linux` 的 Server ↔ 各前端）。
- `crates/qingjian-render`：候选窗与状态条：帧数据 + 主题 → 场景树，画在 bamboo-slip 上，各平台只贴图。见 `docs/design/rendering.md`。
- `crates/bamboo-slip`：自绘 UI 引擎（场景树、布局、文字、动画 → 位图，另有控件库与窗口宿主），候选窗与设置程序共用；不放任何青简的概念，约定见该目录的 `CLAUDE.md`。双许可，见该目录的 `LICENSE.md`。
- `crates/bamboo-slip-i18n`：界面文案多语言：各 crate 的 `locales/*.toml` 编译时嵌入，`tr` 按进程级的界面语言查，回退英文再回退中文。双许可，见该目录的 `LICENSE.md`。
- `crates/qingjian-update`：更新：读猛人 GitHub 的签名索引，按平台挑新版、下载并校验安装包，壳负责系统安装；发版侧的签名工具是 `tools/release-sign`。见 `docs/design/update.md`。
- `crates/qingjian-code`：认出一段文字像不像代码并切高亮片段，输入法与剪贴板共用；core 里转出为 `qingjian_core::code`。
- `crates/qingjian-clipboard`：剪贴板历史存储（SQLite，留好同步要用的字段）与面板位置，平台无关，不放窗口与界面。
- `crates/qingjian-clipboard-sync`：剪贴板的设备间同步：配对、加密通道、合并、发现与扫描，不依赖具体存储；Windows 与 Android 共用。
- `apps/settings`：设置程序（三平台共用，画在 bamboo-slip 上，读写同一份配置文件），页面与设置项按 `docs/design/settings.md`；macOS 装在 `Qingjian.app/Contents/Applications/`，Windows、Linux 与 Server 同目录。`--png <目录>` 拷一份配置按脚本截图。
- `apps/clipboard`：青简剪贴板（独立进程，Windows 与 macOS）：监听复制、全局快捷键呼出卡片面板、粘贴回原窗口，画在 bamboo-slip 上；系统相关的在 `src/system/{windows,macos}/`，霓虹灯的节奏与像素在共用的 `src/system/neon/`。macOS 版是输入法包里的 `QingjianClipboard.app`，由输入法按配置拉起。
- `apps/cli`：Core 的验证工具：查询、逐键计时、输入日志回放、整句评测、常数扫描。排序 / 整句 / 纠错的改动先跑它再合。
- `apps/macos`：IMK 壳，按 `app / host / imk / candidates / menubar / preferences` 分目录（`preferences` 是旧版设置，新版 `apps/settings` 为主、旧版只作兜底）；`scripts/bundle.sh --install` 装到本机，`--pkg` 出分发包。
- `apps/windows`：`server`（Server 进程：Engine + IPC + 自绘候选窗与状态条）+ `tsf`（TSF DLL）+ `translator`（独立翻译窗口）+ `installer`（Inno）。DLL 不能带 Engine 的依赖树，所以是两个 package。
- `apps/linux`：`server`（Engine + Unix socket）+ `fcitx5` / `fcitx4`（框架事件、默认面板）+ `ibus`（第二个前端：IBus，按键 / 焦点 / 面板已通，对着真 daemon 验过）+ `scripts`（用户级安装卸载、`package.sh` 打 Fcitx5 预编译包）+ `packaging`（`build.sh` 在容器里打 deb / rpm，见 `docs/notes/linux-packaging.md`）；Server 手动启动或装成 systemd 用户服务，见 `docs/notes/linux-fcitx5.md` 和 `docs/notes/linux-fcitx4.md`。
- `apps/android`：`core`（Rust crate：Engine 装配 + `Session` + JNI，编成 `libqingjian_android.so`）+ `app`（Kotlin `InputMethodService` 壳，自绘键盘，候选条贴渲染器位图）；Gradle 构建时自动跑 `cargo ndk`，见 `apps/android/README.md`。
- `tools/dict-convert`、`tools/gloss-gen`、`tools/corpus`：产品数据生成（词库 / 语言模型 / 释义表 / emoji / 英文词表），输出到 `data/generated/`（gitignore）。
- `assets/`：随包数据源与样例，各目录有 README 写来源与许可。雾凇拼音（GPL）已彻底移除，不要再引入。

`docs/` 分四类（索引在 `docs/README.md`）：`design/` 设计与决定、`plan/` 路线与待办、`notes/` 工程记录（性能、复盘、踩坑、crate 实现要点）、
`user/` 用户文档（官网构建时拉取渲染，约定见 `docs/user/README.md`，措辞面向用户、不出现实现词）。

## 常用命令

```bash
cargo build                                   # 整个 workspace
cargo test                                    # 全部测试；-p <crate> 单个，加测试名过滤
cargo clippy --all-targets -- -D warnings
cargo fmt --all
cargo run -p qingjian-cli -- <拼音>...          # Core 的主要验证方式；--replay / --eval-text 见 crate-notes
apps/macos/scripts/bundle.sh --install        # mac 壳装到 ~/Library/Input Methods/（IMK 不能 cargo run 验证）
```

本机 Windows 使用 MSVC 工具链构建，猛人两端构建入口为 `mengren/build.ps1`；Android 的中文路径与独立缓存约束见本机私人开发笔记。macOS 端到端验证可用 `osascript` 往 TextEdit 发按键再读回文本，相关部署见各平台 README。

## 约定

架构约束、代码组织、版本号、提交信息、文档同步、提交前检查与发版都在 `docs/contributing.md`，随本文件一起载入：

@docs/contributing.md

交流用中文。

## 语音识别防退化铁律（v0.6.10 实证定稿）

离线语音与语音后处理链路的完整架构、实证参数与踩坑黑名单见 `docs/design/voice-pipeline.md`。以下 6 条红线严禁回退：

1. **先对标再改动 + 必跑真实回归**：禁止拍脑袋调参；任何语音链路改动前须先确认基线，改动后必跑 `qingjian-voice-offline`、`voice_calib`、`voice_lexicon` 与 `real_lm`（真实 `dict.qj`/`lm.qj`）回归，涉及识别层再跑 `qwen3_asr_benchmark`。
2. **自回归模型（Qwen3-ASR）长窗与停顿底线**：保持 `>= 7.0s` 起切、`>= 900ms` 句末真停顿、桌面 `18s` / 安卓 `12s` 长窗（对应 `max_total_len = 768/512`、`max_new_tokens = 256/160`）与 90 百分位抗脉冲静音裁剪（门限上限 `0.004`）；严禁退回 2.4s/320ms 碎切或 2.2s 阻塞抢跑预览；跨段标点衔接仅在 `CutKind::Forced` 降级强切伪句号，严禁在 `CutKind::Pause` 下误伤普通结句词（如 `了/的/可以`）或正常 `？/！`；未来若加“边说边出字”，必须走独立轻量模型的 Two-Pass 可选开关，不破坏主通路。
3. **ASR Prompt 热词少而精 + 幻觉无热词重试兜底**：Prompt 上限 `16` 词，优先级固定为 `voice_lexicon` → 显式 `=>` 正词（含带码与无码）→ 无码纯语音热词（双端均最新优先）→ 过滤 LM 高频词后的自学习正词；带码普通打字短语与 `user-words.tsv` 严禁占 Prompt 槽；检出回声幻觉必须无热词重试挽回，严禁直接清空丢弃，且 `is_hotword_echo` 须结合去重计数与时长/前缀异常防误杀。
4. **后处理纠错防误杀铁律**：显式正词与纯语音热词全量锁定金钟罩（并排除同词库 `wrong` 左侧冲突）、锁定区间统一排序合并、同音滑窗命中原热词整词跳过；多音字主读音门槛保持 `1/16 (6.25%)`（封死极低频次读音、保住常见双读音字）；`user-words.tsv` 须拉黑错词、滤虚词碎片、按权重截断并仅走低信任严格主读音 + 词边界 + LM 守门；`<= 3` 字自学习规则须过 `text_segment` 词边界守门。
5. **规范顺序与自学习底线**：固定 `标点归一化 → 口语顺滑（开关）→ 版本号 ITN` 且不因空词库短路（保留 `...`/`..`/`...?`/`etc.,`，不吞句末标点与单句回答）；自学习生效阈值统一为 `2` 次（与双端设置页一致），重启保留 `count == 1` 观察条，停用字仅拦虚词碎片防误删实词，`erased_chars == 0` 绝不触发无退格误学。
6. **双端一致性**：有效字符过滤统一走 `qingjian_core::is_meaningful_voice_text`；Android 远程语音直输走只读 `previewVoice`（严禁调 `commitVoice` 污染手机本地记录）；Android `PhraseBook` 头部新增顺序保持 `set_voice_phrases_newest_first(true)`，设置页 `count_voice_phrases` 与引擎口径一致。

## Windows TSF / 快捷键与热加载防复发铁律（v0.6.13 实证定稿）

1. **TSF 语音与无活跃组句提交铁律**：焦点语音提交及无活跃组句时的多字符 / 非 ASCII 上屏（覆盖 `SyncMode`、`KeyResult`、`Poll` 与 `preedit = window` 全路径），统一经带无副作用独立 `TransientCompositionSink` 的瞬态 `ITfComposition`（`StartComposition → SetText → move_selection_to_end → EndComposition`，`Drop` 兜底必然收尾，仅在宿主不支持 `ITfContextComposition` 时回退 `InsertTextAtSelection`）；`UpdateSession` 必须保持 `SingleShotCommit` 单次消费，纯无组句上屏严禁在 TSF 写锁内同步走管道上报前文；活跃组句 `SetText` 后无论移光标是否报错都必须 `EndComposition` 并清空句柄；后台或重入断连清场必须经独立 `CloseCompositionSession`（`TF_ES_READWRITE | TF_ES_ASYNC`），严禁受 `privacy_revision` 门控跳过。
2. **TSF Win32 HRESULT 拆包、分级退避与全入口 `ConnId` 隔离铁律**：`pipe.rs` 转换 `windows::core::Error` 时必须先剥离 `FACILITY_WIN32 (0x8007xxxx)` 高位再传给 `io::Error::from_raw_os_error`，确保 `ERROR_PIPE_BUSY` / `ERROR_SEM_TIMEOUT` 准确识别；任意 `EngineClient` IPC 失败必须先释放 `RefCell` 借用再统一走 `disconnect_for_error`，将超时/忙归类为 `DisconnectReason::ServerBusy` 短退避（严禁全线硬编码 0ms `TransientIo` 或滞留 `aborted` 死管道）；断连退避窗内 `OnTestKeyDown` 必须与 `eats_without_server` 对齐直通，杜绝 Chromium / Electron / 微信死键盘；服务端在单线程 `accept_loop` 分配强类型单调 `ConnId`，并在 `dispatch_conn` 全入口统一拦截旧连接残余/关后消息。
3. **Win32 `WH_KEYBOARD_LL` 吞键与修饰键校准铁律**：被低级键盘钩子返回 `LRESULT(1)` 吞掉的按键不会被 Windows 写入 `gafAsyncKeyState`（`GetAsyncKeyState(swallowed_vk)` 恒为 `0`），严禁对其调用 `GetAsyncKeyState` 判断是否按住或丢抬键，单测亦严禁伪造与真实内核相反的 mock；放行修饰键的后台定时校准须保留 `RECONCILE_GRACE` 宽限、按绝对 `deadline` 等待且仅在 `wait_timeout` 真超时后推进，防止第 0ms 误杀右 Alt / 右 Ctrl 或连续打字饿死收尾。
4. **Server 热加载与测试宿主隔离铁律**：Router 侧所有用户目录读取（主题、自定义短语、形码方案、语音模型与远程转写）必须统一经 `watched_user_dir()` / `user_dir_or_global()` / `local_data_dir_or_global()`，严禁硬编码全局 `dirs::user_dir()`；热加载涉及剪贴板进程、默认输入法注册表等慢副作用时，必须仅在配置项真实变化时通过具备自愈能力的单一后台 FIFO 队列（`SideEffectQueue`）串行执行，且在 `#[cfg(test)]` 下默认隔离不触碰宿主注册表与进程。


## 猛人输入法发版边界

- 2026-11-07 用户已明确恢复打包与发布授权：发布 v0.3.8 供手机/电脑通过检查更新进行真机复测，替代此前暂停要求。保留原 v0.3.7 标签与附件，不将本版编译/自动测试通过写成真机故障已全面解决。
- 猛人官方仓库为公开库 `longpeng1413/mengren-shurufa`。有助维护的开发记录和提交历史可以公开；发布前必须检查源码、历史、文档和附件，排除私人文件、凭据、用户数据及本机敏感路径，并保留 GitHub 已有提交，不强推覆盖。
- **按平台独立发版（2026-11-08 用户最新要求）：哪边有实际改动，哪边才递增产品版本、构建和发布。** 仅安卓改动不升级 Windows，仅 Windows 改动不升级安卓；未改动平台保持原版本和原安装包，不为统一版本号、发布标签或满足旧脚本检查而重新打包。正式包不用 -dev；不跳过必要检查，不把编译通过称为真机验收。
- 共享代码改动先评估各平台实际运行行为和兼容性，只发布受影响的平台；文件位于共享 crate 本身不是两端同时发版的理由。确实影响两端时分别验证后发布，版本号仍独立管理。协议变化须说明最低兼容版本、旧端是否仍可互传及必要升级范围，不能仅按两端版本号是否相同判断兼容。
- 构建时显式选平台：安卓用 `mengren/build.ps1 -Android`，Windows 用 `mengren/build.ps1 -Windows`；只有两端都需交付时才使用默认的两端构建。每个平台随包组件内部保持安装器要求的版本一致，跨平台不要求相同。
- 发布说明和交接记录分别列出 Android / Windows 的版本与实际变化；只改文档不触发软件版本递增或安装包发布。已发布的 0.4.4 两端包是历史事实，保留标签和附件，不回退、不重发。
- **发布工具已按平台独立适配（2026-11-09，用于 0.4.5）。** `mengren/release.py` 必须用 `--platform android` / `--platform windows` 指明本次发版平台（两端都发写两次），只校验、只上传所选平台的新包；签名索引以 GitHub latest 上一版已验签索引为底稿，把本版加在最前，其他平台原有版本、下载地址和摘要原样保留。混合版本的客户端挑选由 `qingjian-update` 的测试覆盖，要求见 `docs/notes/release.md`。
- 通过相关检查后，沿用 `mengren/release.py` 的源码导出、隐私扫描、独立公开历史追加、签名和草稿附件校验流程。脚本须保留 GitHub 独立修改，遇同文件冲突先合并，禁止覆盖或强推。
- 更新仅来自猛人仓库，信任猛人专用公钥。签名私钥、安卓签名备份、私人说明和早期设计素材不公开；私钥在 `mengren/private/` 以 DPAPI 加密保存，不打印、不提交，不换掉已安装 APK 的签名。
- 每次新包成功并校验后，本机安装包目录每个平台只留最新包，旧包送回收站。2026-11-12 用户明确：旧版 GitHub 上都有，`target\release-dist`、`target\installer` 的旧安装包、核对用下载也只留最新一版（`build.ps1` / `release.py` 已自动清）；本机编译缓存的硬上限、分域锁、低空间熔断与受保护红线一律按下方 `## 编译缓存上限与强制清理铁律` 执行。发布附件用 ASCII 拼音名；用户设置和已安装目录不能作为旧包清理。发布工具的本机维护（如临时文件清理）记录在 `mengren/开发笔记.md`，不作为软件版本更新，也不默认发布到 GitHub。

## 编译缓存上限与强制清理铁律

- **单项与总计硬上限**（与 `D:\mengren-dev\cleanup-cache.ps1`、`verify-mengren-shurufa.mjs` 强制同源一致）：
  - `D:\猛人输入法开发\target\debug`：**硬上限 12 GB**（超过即清）。
  - `D:\猛人输入法开发\target` 总计：**硬上限 20 GB**（超过即按序清理 `debug` → `i686-pc-windows-msvc` / `aarch64-linux-android` / `doc` / `tmp` → `release\{deps,incremental,build,.fingerprint,examples}`，严格保留 `release\*.exe`、`installer`、`release-dist`、`privacy-audit`、`public-release`、`release-data`）。
  - `D:\mengren-dev\target`（Android Rust 缓存）：**硬上限 4 GB**（超过即清）。
  - `D:\mengren-dev\target-relay`：**硬上限 1.5 GB**（超过即清）。
- **D 盘剩余空间安全底线（紧急熔断）**：只要 D 盘可用空间 **< 25 GB**，无论上述各单项是否超标，立即强制清理全部当前未被进程占用的纯编译缓存。
- **分域锁隔离规则**：清理 `D:\猛人输入法开发\target`（及 `target-relay`）时仅因正在运行的 `cargo`/`rustc`/`lld-link`/`link`/`cl` 跳过，**严禁被常驻闲置的 `GradleDaemon`/`KotlinCompileDaemon` 一刀切拦截**；清理 `D:\mengren-dev\target` 时再单独检查 Gradle/NDK 占用。
- **受保护目录红线**：`D:\mengren-dev\sdk`、`D:\mengren-dev\shurufa`（目录联接）、`target\release\qingjian-release-sign.exe`、`target\installer`、`target\release-dist`、`target\privacy-audit`、`target\public-release` 永久禁止清理。
- **强制执行时机**：`mengren/build.ps1` 末尾、`verify-mengren-shurufa.mjs` 的 `doctor`（超标报红，严格只读）与 `cleanup`、开机自启快捷方式与每 2 小时定时任务，以及任何大型 `cargo test` / 验收收尾后必须巡检清理。

## 早期恢复开发记录

0.4.1～0.4.4 的恢复开发与发布范围归档在 `docs/notes/history-03x-04x.md`；当前发版边界见上一节。
