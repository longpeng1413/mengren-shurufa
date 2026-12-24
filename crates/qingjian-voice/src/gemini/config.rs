pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_MODEL: &str = "gemini-3.5-transcribe";
pub const API_REVISION: &str = "2026-05-20";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GeminiTranscriptionMode {
    #[default]
    Verbatim,
    Smart,
}

impl GeminiTranscriptionMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Verbatim => "verbatim",
            Self::Smart => "smart",
        }
    }
}

#[derive(Clone)]
pub struct GeminiConfig {
    pub api_key: String,
    pub model: String,
    pub base_url: String,
    pub proxy: String,
    pub mode: GeminiTranscriptionMode,
}

impl GeminiConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into().trim().to_owned(),
            model: DEFAULT_MODEL.to_owned(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            proxy: String::new(),
            mode: GeminiTranscriptionMode::default(),
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into().trim().to_owned();
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim().trim_end_matches('/').to_owned();
        self
    }

    pub fn with_proxy(mut self, proxy: impl Into<String>) -> Self {
        self.proxy = proxy.into().trim().to_owned();
        self
    }

    pub fn with_mode(mut self, mode: GeminiTranscriptionMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn ready(&self) -> bool {
        !self.api_key.trim().is_empty()
    }

    pub fn effective_model(&self) -> &str {
        let trimmed = self.model.trim();
        if trimmed.is_empty() {
            DEFAULT_MODEL
        } else {
            trimmed
        }
    }

    pub fn effective_base_url(&self) -> &str {
        let trimmed = self.base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            DEFAULT_BASE_URL
        } else {
            trimmed
        }
    }

    pub fn is_dedicated_transcribe(&self) -> bool {
        self.effective_model()
            .to_ascii_lowercase()
            .contains("transcribe")
    }

    pub(crate) fn effective_proxy(&self) -> Option<&str> {
        let trimmed = self.proxy.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}
