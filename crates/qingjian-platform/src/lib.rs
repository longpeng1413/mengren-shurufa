//! 平台层共用的、与具体窗口系统无关的部分：配置文件，以及将来 Core 与壳之间的协议类型。
//!
//! 这里的类型必须可序列化：macOS / Linux 上 Core 与壳同进程，Windows 上 Core 在独立
//! Server 进程，同一套类型两边都用。

pub mod aux_schemes;
pub mod candidate_menu;
pub mod code_schemes;
pub mod code_tables;
mod config;
mod error;
pub mod extra_dictionaries;
#[cfg(windows)]
pub mod global_hotkey;
mod i18n;
pub mod logs;
#[cfg(windows)]
pub mod member;
pub mod model_words;
pub mod resources;
mod scheme;
pub mod shuangpin_schemes;

pub use qingjian_ipc::{dirs, ffi, foreground, protocol};

pub use config::{
    Appearance, AppsConfig, AuxCodeConfig, CLIPBOARD_HISTORY_LIMITS, CandidateRenderer,
    ClipboardConfig, ClipboardEdge, CodeRules, CommitKey, CommitKeys, CommitRoute, Config,
    DEFAULT_CLIPBOARD_EXCLUDED_APPS, DEFAULT_DOMAINS, DEFAULT_ENGLISH_CANDIDATES_ON,
    DEFAULT_ENGLISH_CANDIDATES_ON_LINUX, DEFAULT_ENGLISH_CANDIDATES_ON_MACOS,
    DEFAULT_ENGLISH_CANDIDATES_ON_WINDOWS, DEFAULT_GEMINI_API_KEY_ENV, DEFAULT_GEMINI_BASE_URL,
    DEFAULT_GEMINI_MODEL, DEFAULT_KEY_HINT_OPACITY, DEFAULT_PAGE_KEYS, DEFAULT_RESOURCE_ID,
    DEFAULT_THEME, DictionariesConfig, EmojiCount, FontSize, GeneralConfig, HighlightKeys,
    HotkeyKey, HoverMode, KeyCombo, KeyHintMode, LEARNING_LANGUAGE_OFF, LayoutMode, LocalModel,
    LocalModelConfig, LogLevel, LookupConfig, MAX_PAGE_SIZE, Modifiers, NumpadDigit,
    OFFLINE_MODEL_QWEN3, OFFLINE_MODEL_SENSEVOICE, PAGE_KEY_OPTIONS, PROVIDER_GOOGLE,
    PROVIDER_NONE, PROVIDER_OFFLINE, PROVIDER_VOLCENGINE, PageKeys, PreeditMode, Scheme,
    ShiftLetter, ShortcutConfig, SwitchKey, SwitchKeys, ThirdInputMethod, UI_LANGUAGE_DEFAULT,
    UI_LANGUAGE_SYSTEM, UpdateChannel, UpdateConfig, VoiceConfig, VoiceHotkey, ZhiyiTier,
    export_phrases, export_settings, import_phrases, import_settings, scheme_label, scheme_name,
};
pub use error::ConfigError;
pub use scheme::{SchemeMeta, SchemeSlot};

pub mod windows_text;
