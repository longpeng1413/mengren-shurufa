//! 「语音」页（仅 Windows）：识别服务（本机离线 / 豆包 / 关闭）、豆包密钥与资源 ID、长按触发时长，
//! 以及离线模型的状态、下载 / 取消 / 测试 / 删除。与「云服务」页（云联想、翻译）分开存。

use bamboo_slip::taffy::NodeId;
use bamboo_slip::{
    Button, RenderError, Segmented, SettingRow, Stepper, Ui, group, paragraph, section_title,
};

use qingjian_platform::{
    DEFAULT_GEMINI_BASE_URL, DEFAULT_GEMINI_MODEL, OFFLINE_MODEL_QWEN3, OFFLINE_MODEL_SENSEVOICE,
    PROVIDER_GOOGLE, PROVIDER_NONE, PROVIDER_OFFLINE, PROVIDER_VOLCENGINE,
};
use qingjian_voice_offline::OfflineModelKind;

use crate::i18n::{tr, tr_args};
use crate::jobs::voice::{Stage, model_installed, model_size, model_total_bytes};
use crate::message::{FieldId, Message};
use crate::page_id::PageId;
use crate::system::action::Action;
use crate::view::Page;
use crate::view::pages::cloud::field;
use crate::view::parts::actions::with_notice;
use crate::view::parts::controls::{choice, toggle_info};

/// 长按触发的毫秒范围与步进。
const HOLD_MIN: u64 = 150;
const HOLD_MAX: u64 = 1500;
const HOLD_STEP: u64 = 50;

pub fn voice(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let config = &page.settings.config.voice;
    let mut out = Vec::new();

    let providers = [
        PROVIDER_NONE,
        PROVIDER_OFFLINE,
        PROVIDER_VOLCENGINE,
        PROVIDER_GOOGLE,
    ];
    let provider_labels = [
        tr("voice.provider_none"),
        tr("voice.provider_offline"),
        tr("voice.provider_volcengine"),
        tr("voice.provider_google"),
    ];
    let selected = providers
        .iter()
        .position(|p| *p == config.provider)
        .unwrap_or(0);
    let provider =
        Segmented::new(&provider_labels, selected).build(ui, theme, "voice-provider", |index| {
            Message::set("voice", "provider", providers[index])
        })?;
    let mut rows = vec![
        SettingRow::new(tr("voice.provider"))
            .info(tr("voice.provider_info"))
            .control(provider)
            .build(ui, theme)?,
    ];

    let triggers = ["right_alt", "right_ctrl", "win", "shortcut", "none"];
    use qingjian_platform::VoiceHotkey;
    let active = match config.trigger() {
        VoiceHotkey::RightAlt => 0,
        VoiceHotkey::RightCtrl => 1,
        VoiceHotkey::Win => 2,
        VoiceHotkey::Shortcut => 3,
        VoiceHotkey::None => 4,
    };
    let control = choice(
        ui,
        page,
        "voice-trigger",
        &triggers,
        triggers[active],
        |k| match k {
            "right_ctrl" => tr("voice.right_ctrl"),
            "win" => tr("voice.win"),
            "shortcut" => tr("voice.custom"),
            "none" => tr("voice.no_trigger"),
            _ => tr("voice.right_alt"),
        },
        |value| Message::set("voice", "hotkey", value),
    )?;
    rows.push(
        SettingRow::new(tr("voice.trigger"))
            .control(control)
            .build(ui, theme)?,
    );
    if active == 3 {
        rows.push(super::shortcuts::recorder(
            ui,
            page,
            crate::shortcut::Shortcut::Voice,
            tr("shortcut.global_hint"),
            false,
        )?);
    }
    if active < 3 {
        let hold = config.hold_ms.clamp(HOLD_MIN, HOLD_MAX);
        let hold_control = Stepper::new(&tr_args("voice.hold_ms", &[("n", &hold)]))
            .limits(hold > HOLD_MIN, hold < HOLD_MAX)
            .build(
                ui,
                theme,
                "voice-hold",
                Message::set(
                    "voice",
                    "hold_ms",
                    hold.saturating_sub(HOLD_STEP).clamp(HOLD_MIN, HOLD_MAX) as i64,
                ),
                Message::set(
                    "voice",
                    "hold_ms",
                    hold.saturating_add(HOLD_STEP).clamp(HOLD_MIN, HOLD_MAX) as i64,
                ),
            )?;
        rows.push(
            SettingRow::new(tr("voice.hold"))
                .info(tr("voice.hold_info"))
                .control(hold_control)
                .build(ui, theme)?,
        );
    }
    out.push(section_title(ui, theme, tr("voice.section_trigger"))?);
    out.push(group(ui, theme, &rows)?);

    match config.provider.as_str() {
        PROVIDER_VOLCENGINE => out.extend(volcengine(ui, page)?),
        PROVIDER_GOOGLE => out.extend(google(ui, page)?),
        PROVIDER_OFFLINE => out.extend(offline(ui, page)?),
        _ => out.push(paragraph(ui, theme, tr("voice.none_note"), None)?),
    }

    out.extend(calibration(ui, page)?);
    Ok(out)
}

/// 识别校准与词库：开关、词条统计、打开词库/学习表、清空学习。
fn calibration(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let config = &page.settings.config.voice;
    let stats = page.settings.voice_stats;

    let summary = tr_args(
        "voice.lexicon_summary",
        &[
            ("hotwords", &stats.hotwords),
            ("rules", &stats.replacements),
            ("learned", &stats.learned_total),
            ("active", &stats.learned_active),
        ],
    );

    let manage_phrases = Button::new(tr("voice.edit_lexicon")).build(
        ui,
        theme,
        "voice-manage-phrases",
        Message::Page(PageId::Phrases),
    )?;
    let open_learned = Button::new(tr("voice.open_learned")).build(
        ui,
        theme,
        "voice-open-learned",
        Message::Run(Action::OpenVoiceLearned),
    )?;
    let buttons = ui.scene().node(
        bamboo_slip::taffy::Style {
            flex_direction: bamboo_slip::taffy::FlexDirection::Row,
            gap: page.gap(8.0),
            ..bamboo_slip::taffy::Style::default()
        },
        bamboo_slip::Visual::Group,
        &[manage_phrases, open_learned],
    )?;
    let armed = page.settings.armed == Some(Action::ClearVoiceLearned);
    let mut clear_learned = Button::new(if armed {
        tr("voice.clear_learned_confirm")
    } else {
        tr("voice.clear_learned")
    });
    if armed {
        clear_learned = clear_learned.primary();
    }
    let clear_learned = clear_learned.build(
        ui,
        theme,
        "voice-clear-learned",
        Message::Run(Action::ClearVoiceLearned),
    )?;

    let rows = vec![
        toggle_info(
            ui,
            page,
            tr("voice.calibration_enabled"),
            Some(tr("voice.calibration_enabled_info")),
            ("voice", "calibration_enabled"),
            config.calibration_enabled,
            false,
        )?,
        toggle_info(
            ui,
            page,
            tr("voice.use_user_words"),
            Some(tr("voice.use_user_words_info")),
            ("voice", "use_user_words"),
            config.use_user_words,
            false,
        )?,
        toggle_info(
            ui,
            page,
            tr("voice.auto_learn"),
            Some(tr("voice.auto_learn_info")),
            ("voice", "auto_learn"),
            config.auto_learn,
            false,
        )?,
        toggle_info(
            ui,
            page,
            tr("voice.smooth_colloquial"),
            Some(tr("voice.smooth_colloquial_info")),
            ("voice", "smooth_colloquial"),
            config.smooth_colloquial,
            false,
        )?,
        SettingRow::new(tr("voice.lexicon_files"))
            .detail(&summary)
            .control(buttons)
            .build(ui, theme)?,
        with_notice(
            ui,
            page,
            SettingRow::new(tr("voice.clear_learned")).control(clear_learned),
            "voice-lexicon",
        )?,
    ];

    Ok(vec![
        section_title(ui, theme, tr("voice.section_calibration"))?,
        group(ui, theme, &rows)?,
        paragraph(ui, theme, tr("voice.calibration_note"), None)?,
    ])
}

/// 豆包：资源 ID（按时长 / 并发 / 文件）、API Key、测试连接、清除密钥。
fn volcengine(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let config = &page.settings.config.voice;
    let resources = [
        "volc.seedasr.sauc.duration",
        "volc.seedasr.sauc.concurrent",
        "volc.seedasr.auc",
    ];
    let selected = resources
        .iter()
        .position(|r| *r == config.resource_id)
        .unwrap_or(0);
    let resource = choice(
        ui,
        page,
        "voice-resource",
        &resources,
        resources[selected],
        |r| match r {
            "volc.seedasr.sauc.duration" => tr("voice.resource_duration"),
            "volc.seedasr.sauc.concurrent" => tr("voice.resource_concurrent"),
            _ => tr("voice.resource_file"),
        },
        |r| Message::set("voice", "resource_id", r),
    )?;
    let key_set = page.settings.voice_key_set();
    let key = field(
        ui,
        page,
        FieldId::VoiceApiKey,
        tr("voice.api_key"),
        Some(tr("voice.api_key_info")),
        if key_set {
            tr("voice.key_set")
        } else {
            tr("voice.key_unset")
        },
    )?;
    let running = page.settings.voice_test.running();
    let test = Button::new(if running {
        tr("voice.testing")
    } else {
        tr("voice.test")
    })
    .disabled(running)
    .build(ui, theme, "voice-test", Message::VoiceTest)?;
    let test = with_notice(
        ui,
        page,
        SettingRow::new(tr("voice.connection"))
            .info(tr("voice.connection_info"))
            .control(test),
        "voice",
    )?;
    let mut rows = vec![
        SettingRow::new(tr("voice.resource"))
            .info(tr("voice.resource_info"))
            .control(resource)
            .build(ui, theme)?,
        key,
        test,
    ];
    if key_set {
        let clear = Button::new(tr("voice.clear_key")).build(
            ui,
            theme,
            "voice-clear-key",
            Message::VoiceClearKey,
        )?;
        rows.push(
            SettingRow::new(tr("voice.clear_key"))
                .control(clear)
                .build(ui, theme)?,
        );
    }
    Ok(vec![
        section_title(ui, theme, tr("voice.section_volcengine"))?,
        group(ui, theme, &rows)?,
        paragraph(ui, theme, tr("voice.volcengine_note"), None)?,
    ])
}

fn google(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let config = &page.settings.config.voice;
    let presets = [
        DEFAULT_GEMINI_MODEL,
        "gemini-4-hydrogen",
        "gemini-3.8-flash",
    ];
    let preset_selected = presets
        .iter()
        .position(|model| *model == config.gemini_model.trim())
        .unwrap_or(0);
    let model_preset = choice(
        ui,
        page,
        "voice-gemini-model-preset",
        &presets,
        presets[preset_selected],
        |model| match model {
            "gemini-4-hydrogen" => tr("voice.gemini_model_hydrogen"),
            "gemini-3.8-flash" => tr("voice.gemini_model_flash"),
            _ => tr("voice.gemini_model_transcribe"),
        },
        |model| Message::set("voice", "gemini_model", model),
    )?;
    let model_custom = field(
        ui,
        page,
        FieldId::VoiceGeminiModel,
        tr("voice.gemini_model_custom"),
        Some(tr("voice.gemini_model_info")),
        DEFAULT_GEMINI_MODEL,
    )?;
    let modes = ["verbatim", "smart"];
    let mode_selected = if config.gemini_mode.trim().eq_ignore_ascii_case("smart") {
        1
    } else {
        0
    };
    let mode = choice(
        ui,
        page,
        "voice-gemini-mode",
        &modes,
        modes[mode_selected],
        |mode| match mode {
            "smart" => tr("voice.gemini_mode_smart"),
            _ => tr("voice.gemini_mode_verbatim"),
        },
        |mode| Message::set("voice", "gemini_mode", mode),
    )?;
    let base_url = field(
        ui,
        page,
        FieldId::VoiceGeminiBaseUrl,
        tr("voice.gemini_base_url"),
        Some(tr("voice.gemini_base_url_info")),
        DEFAULT_GEMINI_BASE_URL,
    )?;
    let key_set = page.settings.voice_gemini_key_set();
    let key = field(
        ui,
        page,
        FieldId::VoiceGeminiApiKey,
        tr("voice.gemini_api_key"),
        Some(tr("voice.api_key_info")),
        if key_set {
            tr("voice.key_set")
        } else {
            tr("voice.key_unset")
        },
    )?;
    let running = page.settings.voice_test.running();
    let test = Button::new(if running {
        tr("voice.testing")
    } else {
        tr("voice.test")
    })
    .disabled(running)
    .build(ui, theme, "voice-gemini-test", Message::VoiceTest)?;
    let test = with_notice(
        ui,
        page,
        SettingRow::new(tr("voice.connection"))
            .info(tr("voice.gemini_connection_info"))
            .control(test),
        "voice",
    )?;
    let mut rows = vec![
        SettingRow::new(tr("voice.gemini_model"))
            .control(model_preset)
            .build(ui, theme)?,
        model_custom,
        SettingRow::new(tr("voice.gemini_mode"))
            .info(tr("voice.gemini_mode_info"))
            .control(mode)
            .build(ui, theme)?,
        base_url,
        key,
        test,
    ];
    if key_set {
        let clear = Button::new(tr("voice.clear_key")).build(
            ui,
            theme,
            "voice-gemini-clear-key",
            Message::VoiceClearGeminiKey,
        )?;
        rows.push(
            SettingRow::new(tr("voice.clear_key"))
                .control(clear)
                .build(ui, theme)?,
        );
    }
    Ok(vec![
        section_title(ui, theme, tr("voice.section_google"))?,
        group(ui, theme, &rows)?,
        paragraph(ui, theme, tr("voice.gemini_note"), None)?,
    ])
}

/// 离线模型：引擎切换、状态、下载 / 取消 / 测试识别 / 删除。
fn offline(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let settings = page.settings;
    let root = settings.voice_model_root();
    let kind = OfflineModelKind::from_id(&settings.config.voice.offline_model);
    let installed = model_installed(&root, kind);
    let stage = settings.voice_download.stage();
    let busy = settings.voice_download.busy();

    let kinds = [OFFLINE_MODEL_QWEN3, OFFLINE_MODEL_SENSEVOICE];
    let selected_kind = kinds.iter().position(|id| *id == kind.id()).unwrap_or(0);
    let kind_choice = choice(
        ui,
        page,
        "voice-offline-kind",
        &kinds,
        kinds[selected_kind],
        |id| match id {
            OFFLINE_MODEL_QWEN3 => tr("voice.offline_kind_qwen3"),
            _ => tr("voice.offline_kind_sensevoice"),
        },
        |id| Message::set("voice", "offline_model", id),
    )?;

    let status = match &stage {
        Some(Stage::Downloading { .. }) => {
            let (done, total) = settings.voice_download.progress();
            let speed = settings.voice_download.speed_bps();
            if total > 0 {
                let percent = done.saturating_mul(100).checked_div(total).unwrap_or(0);
                let base = tr_args(
                    "voice.offline_downloading",
                    &[
                        ("percent", &percent),
                        ("done", &megabytes(done)),
                        ("total", &megabytes(total)),
                    ],
                );
                if speed > 0 {
                    format!("{base} · {}", format_speed(speed))
                } else {
                    base
                }
            } else {
                tr("voice.offline_connecting").to_owned()
            }
        }
        Some(Stage::Failed(error)) => error.clone(),
        Some(Stage::Cancelled) | Some(Stage::Done) | None if installed => tr_args(
            "voice.offline_installed",
            &[("size", &megabytes(model_size(&root, kind)))],
        ),
        Some(Stage::Cancelled) | Some(Stage::Done) | None => tr_args(
            "voice.offline_missing",
            &[("total", &megabytes(model_total_bytes(&root, kind)))],
        ),
    };
    let mut rows = vec![
        SettingRow::new(tr("voice.offline_kind"))
            .control(kind_choice)
            .build(ui, theme)?,
        SettingRow::new(tr("voice.offline_model"))
            .detail(&status)
            .build(ui, theme)?,
    ];

    let downloading = matches!(stage, Some(Stage::Downloading { .. }));
    if downloading {
        let cancel = Button::new(tr("voice.offline_cancel")).build(
            ui,
            theme,
            "voice-model-cancel",
            Message::VoiceCancelDownload,
        )?;
        rows.push(
            SettingRow::new(tr("voice.offline_cancel"))
                .control(cancel)
                .build(ui, theme)?,
        );
    } else if !installed {
        let label = if matches!(stage, Some(Stage::Failed(_))) {
            tr("voice.offline_retry")
        } else {
            tr("voice.offline_download")
        };
        let download = Button::new(label).disabled(busy).build(
            ui,
            theme,
            "voice-model-download",
            Message::VoiceDownloadModel,
        )?;
        rows.push(SettingRow::new(label).control(download).build(ui, theme)?);
    } else {
        let running = settings.voice_test.running();
        let test = Button::new(if running {
            tr("voice.testing")
        } else {
            tr("voice.offline_test")
        })
        .disabled(running)
        .build(ui, theme, "voice-offline-test", Message::VoiceTest)?;
        rows.push(with_notice(
            ui,
            page,
            SettingRow::new(tr("voice.offline_test"))
                .info(tr("voice.offline_test_info"))
                .control(test),
            "voice",
        )?);
    }

    if !downloading && (installed || model_size(&root, kind) > 0) {
        let armed = settings.voice_remove_armed;
        let mut remove = Button::new(if armed {
            tr("voice.offline_delete_confirm")
        } else {
            tr("voice.offline_delete")
        });
        if armed {
            remove = remove.primary();
        }
        let remove = remove.build(ui, theme, "voice-model-remove", Message::VoiceRemoveModel)?;
        rows.push(
            SettingRow::new(tr("voice.offline_delete"))
                .control(remove)
                .build(ui, theme)?,
        );
    }

    Ok(vec![
        section_title(ui, theme, tr("voice.section_offline"))?,
        group(ui, theme, &rows)?,
        paragraph(ui, theme, tr("voice.offline_note"), None)?,
    ])
}

fn megabytes(bytes: u64) -> String {
    format!("{} MB", (bytes + 524_288) / 1_048_576)
}

fn format_speed(bps: u64) -> String {
    if bps >= 1_048_576 {
        format!("{:.1} MB/s", bps as f64 / 1_048_576.0)
    } else {
        format!("{} KB/s", (bps / 1024).max(1))
    }
}
