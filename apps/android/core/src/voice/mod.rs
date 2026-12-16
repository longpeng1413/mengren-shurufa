//! 语音识别的配置：设置页「语音识别」那份（与云端大模型分开），可选火山引擎豆包流式语音识别或本机离线识别。
//! 密钥同云端那份一样由 Kotlin 从 Android Keystore 解出来交过来，只放在内存里。

mod settings;

use std::sync::Mutex;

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

/// 设置页「测试连接 / 测试识别」：阻塞到有结果，Kotlin 在后台线程调。成功回 `Ok(提示)`，失败回 `Err(给用户看的原因)`。
pub fn test_voice(settings: &VoiceSettings) -> Result<String, String> {
    if let Some(config) = settings.offline() {
        let elapsed =
            qingjian_voice_offline::test_recognizer(&config).map_err(|error| error.describe())?;
        return Ok(format!(
            "离线识别可以用，加载并识别用时 {} 毫秒",
            elapsed.as_millis()
        ));
    }
    let config = settings
        .volcengine()
        .ok_or_else(|| "还没选识别服务".to_owned())?;
    let elapsed = qingjian_voice::volcengine::test_connection(&config)?;
    Ok(format!("连上了，用时 {} 毫秒", elapsed.as_millis()))
}
