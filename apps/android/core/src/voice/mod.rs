//! 语音识别的配置：设置页「语音识别」那份（与云端大模型分开），可选火山引擎豆包流式语音识别或本机离线识别。
//! 密钥同云端那份一样由 Kotlin 从 Android Keystore 解出来交过来，只放在内存里。

mod computer;
mod settings;

use std::sync::Mutex;
use std::time::Instant;

use qingjian_voice_offline::OfflineConfig;

pub use settings::VoiceSettings;

static ACTIVE_OFFLINE: Mutex<Option<OfflineConfig>> = Mutex::new(None);

pub(crate) fn set_active_offline(config: Option<OfflineConfig>) {
    let mut slot = ACTIVE_OFFLINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    *slot = config;
}

/// 若当前配置为离线模型且模型已安装，则在后台静默预热（已加载时内部快速跳过）。
pub fn warmup_active_offline() {
    let config = ACTIVE_OFFLINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    if let Some(config) = config
        && config.model.installed()
    {
        qingjian_voice_offline::warmup_offline(config);
    }
}

pub fn trim_offline_memory(urgent: bool, min_idle_ms: u64) -> bool {
    let urgency = if urgent {
        qingjian_voice_offline::TrimUrgency::Aggressive
    } else {
        qingjian_voice_offline::TrimUrgency::IdleOnly {
            min_idle: std::time::Duration::from_millis(min_idle_ms),
        }
    };
    qingjian_voice_offline::trim_shared_async(urgency)
}

pub fn test_voice(settings: &VoiceSettings) -> Result<String, String> {
    if let Some(config) = settings.offline() {
        let elapsed =
            qingjian_voice_offline::test_recognizer(&config).map_err(|error| error.describe())?;
        return Ok(format!(
            "离线识别可以用，加载并识别用时 {} 毫秒",
            elapsed.as_millis()
        ));
    }
    if let Some(config) = settings.volcengine() {
        let elapsed = qingjian_voice::volcengine::test_connection(&config)?;
        return Ok(format!("连上了，用时 {} 毫秒", elapsed.as_millis()));
    }
    if settings.provider == settings::PROVIDER_GOOGLE {
        let config = settings
            .gemini()
            .ok_or_else(|| "请先填写 Google Gemini API Key".to_owned())?;
        let elapsed = qingjian_voice::gemini::test_connection(&config)?;
        return Ok(format!(
            "Google Gemini 连上了，用时 {} 毫秒",
            elapsed.as_millis()
        ));
    }
    if settings.is_computer() {
        let Some(client) = crate::jni::clipboard::voice_asr_client() else {
            return Err("请先开启跨设备剪贴板同步并配对电脑".to_owned());
        };
        let started = Instant::now();
        let (peer, resp) = client.probe().map_err(|err| err.describe())?;
        if resp.ready {
            let model = if resp.model.trim().is_empty() {
                "默认模型"
            } else {
                resp.model.trim()
            };
            return Ok(format!(
                "已连上「{peer}」（模型 {model}，用时 {} 毫秒）",
                started.elapsed().as_millis()
            ));
        }
        let reason = resp
            .error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("电脑端尚未安装离线模型或输入法服务未运行");
        return Err(format!("已连上「{peer}」，但暂时不可用：{reason}"));
    }
    Err("还没选识别服务".to_owned())
}
