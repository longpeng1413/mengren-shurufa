# 语音在密码尾部追加「Okay.」（2026-11-29）

## 现象

用户反馈：语音听写的开头和末尾经常出现「Okay.」「hello」这类词；用快捷键粘贴密码时，
密码尾部被追加了同一句「Okay.」，导致密码错误。用户以为是快捷键模式或某个选项被误开。

## 日志与事实

`%APPDATA%\Qingjian\input-log.jsonl` 有多条 `source=voice`、`text="Okay."` 的提交，落在
`1Password.exe`、`msedge.exe`、`Claude.exe` 等程序里；`%LOCALAPPDATA%\Qingjian\logs\server.*.log`
里对应的录音都是 0.3～1.3 秒、原始峰值 0.0007～0.0103（−63～−40 dBFS）的近乎无声片段。例如：

```
2026-11-24T01:19:06.808 voice started session=SessionId(25584) private=false provider="offline"   # 1Password
2026-11-24T01:19:07.337 voice capture stopped ... seconds="0.53" ... peak="0.0062" peak_dbfs="-44.1"
2026-11-24T01:19:07.757 voice final ... chars=5 peak="0.0062" seconds="0.53"
2026-11-24T01:19:07.774 voice final delivered to input thread session=SessionId(25584)
2026-11-24T01:19:07.775 输入框私密状态 session=SessionId(25584) private=true
```

本机配置 `[voice] provider="offline"`、`hold_ms=150`，没写 `hotkey`，所以触发是**长按右 Alt
150 毫秒**。剪贴板呼出键是 `Ctrl+Alt+V`（`Hotkey::DEFAULT`），按住 Alt 找 V 的这段时间
就会越过 150 ms 开始录音；用户日志里也有大量 0.3～0.9 秒、峰值接近 0 的独立录音，说明
按右 Alt 的时机稍慢或犹豫就会开一段空的。

用本机 SenseVoice 模型对合成音频实测（`cargo run -p qingjian-voice-offline --example transcribe`）：

| 输入 | 识别结果 |
| --- | --- |
| 1 秒数字静音 | `그.` |
| 0.5 秒轻碰麦克风（峰值约 0.006） | `Yeah.` |
| 0.5 秒正常音量的按键脉冲（峰值约 0.25） | `Yeah.` |
| 1.3 秒低底噪（峰值约 0.009） | `그.` |
| 同样的按键脉冲 + 真实说话 + 脉冲 | `好。`（不追加噪音词） |

即：**「Okay.」不是长句首尾被加上去的，而是安静 / 只有按键声的短片段被模型整段猜成了一个词**。
开头、末尾出现，是因为用户按右 Alt 后停顿一下、或松开后又按了一次，生成了独立的空片段。

## 根因

1. **按住说话期间按别的键不会取消已经开始的录音。** `hotkey.rs` 只在 `pending`（还没到阈值）
   时清掉待触发；一旦 `tick` 越过阈值开了录音，再按 V、Tab 等键只走普通分支，录音继续，
   直到松开右 Alt。于是 `Ctrl+Alt+V` 这类含 Alt 的快捷键会顺带录一段按键噪声。
2. **离线模型的空片段保护太窄。** 原来只有整段峰值低于 0.0005（数字静音）才丢，而且
   `meaningful()` 把 `Okay.`、`Yeah.` 当成正常英文放行。0.005～0.01 的底噪和按键声都能通过。
3. **输入框变成密码框时，已经在等上屏的听写结果不会作废。** 1Password 那次私密标记比
   交付晚 1 毫秒；即使早到，原实现也没有在私密状态变化时处理语音待交付队列。

## 修改

- `apps/windows/server/src/hotkey.rs`：新增 `State::cancel_hold`。按住说话期间按了任何别的键
  （普通键或修饰键）或点了鼠标，都发 `Work::VoiceCancel`，并把 `held_voice` 清空，松开触发键时
  不再补发结束。
- `apps/windows/server/src/dispatch/voice/mod.rs`：
  - 记录录音线程每个 20 ms 块的原始峰值；最终结果同时看峰值与「有声音」的时长：
    - 整段峰值低于 `SPEECH_PEAK = 0.02`（约 −34 dBFS）→ 当没说话；
    - 20 ms 块里峰值不低于整段峰值 1/10 的算「有声音」，不足 `MIN_VOICED = 120 ms` → 当按键脉冲；
    - 电平块不足 `MIN_SPEECH_CHECK = 300 ms` 时不据此丢字（松手过快的极短段）。
  - 丢弃时仍按峰值给「没有收到声音」或「没有听清」提示；日志新增 `voiced_ms`、`no_speech`。
  - 输入框变成密码框时，取消正在录的一段、丢掉该会话待上屏的结果。
- 测试：`another_key_during_the_hold_cancels_the_recording`、`silent_or_click_only_finals_are_not_typed`、
  `a_field_becoming_private_drops_active_and_pending_voice`；原有语音测试全部保留。

## 还要用户做的

- `hold_ms=150` 仍偏短：按右 Alt 去够别的键、或按住 Alt 等菜单，都会让面板闪一下。建议在
  「设置 → 语音 → 长按触发时长」改回 300～400 ms。代码已经保证空片段不会写入，调大只是
  减少面板闪动和模型白跑一趟。
- 真机复测：在 1Password / 浏览器密码框里用 `Ctrl+Alt+V` 粘密码，确认不再追加文字；
  按住右 Alt 不说话、只按一下 V、按 Win+Shift+S，都不应上屏任何内容。

## 测试包复测（2026-12-01）

0.5.2-dev 测试包安装后到 12-01 19:00（约两天）的日志：

- `voice hold cancelled` 51 次（11-29 19 次、11-30 17 次、12-01 15 次）：按其他键 / 点鼠标时
  已经开始的录音被及时取消，不再继续录到松手。
- `no_speech=true` 丢弃 14 次：0.3～1.8 秒、峰值 −50～−54 dBFS 的片段不再出「Okay.」「Yeah.」。
- `input-log.jsonl` 里最后一次 `Okay.` 是 11-28；安装测试包后没有新的 `Okay.` 提交。
- 仍有两次短片段上屏：
  - 12-01 15:29:58 在 ChatGPT 写入「う。」：录音 0.26 秒、峰值 0.0007（−62.7 dBFS）。原因是
    「电平块不足 300 ms 就不判没说话」把峰值检查也一起跳过了。已改为**峰值检查不限长度**，
    只有「有声音」时长检查才要求至少 300 ms 的电平块；补了 0.26 秒的回归用例。
  - 11-29 18:52:28 写入「Yeah.」：录音 0.82 秒、峰值 0.1423、`voiced_ms=240`。它通过了现有
    阈值（峰值 > 0.02、有声音 240 ms），可能是用户当时在试英文词（同一分钟还有三条
    「Hello, hello.」），也可能仍是底噪猜词，需用户确认；若确认不是自己说的，再收紧短片段
    的峰值 / 有声时长，或改用 VAD。

