//! User settings. Serialized to JSON under the platform config dir
//! (`~/.config/orttaai` on Linux, `%APPDATA%\orttaai` on Windows) via `directories`.
//!
//! Mirrors the macOS app's `AppSettings` (UserDefaults keys) so every toggle the
//! Mac exposes has a home here. Every field is `#[serde(default)]`, so older
//! settings files load cleanly and new fields pick up their defaults.

use crate::error::Result;
use crate::types::{DecodeOptions, HotkeyCombo, Modifier};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Which speech engine transcribes dictations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpeechEngine {
    /// whisper.cpp (GGUF models) — every language, every platform.
    #[default]
    Whisper,
    /// Parakeet TDT via sherpa-onnx — English-only, fastest on CPU ("Express").
    Express,
}

/// How transcripts are cleaned before they are typed (Mac `TextStyleMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StyleMode {
    /// Exactly what the recognizer heard (after dictionary/snippets).
    Raw,
    /// Fillers and stutters removed, light punctuation/casing fixes.
    #[default]
    Clean,
    Formal,
    Casual,
}

/// Which local LLM server backs the AI features.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LlmProvider {
    #[default]
    Ollama,
    LmStudio,
}

/// Which engine polishes transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PolishEngine {
    /// OrttaKey Polish Pro v3 (0.6B 28L, 32k vocab, 291 MB), served by the local LLM host.
    #[default]
    PolishProV3,
    /// Legacy S1-mini polish model (Qwen3 0.6B fine-tune), served by the local LLM host.
    S1Mini,
    /// Any general model on the local LLM host.
    LocalLlm,
}

/// How text reaches the focused app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InjectionMode {
    /// Paste for long text (fast, keeps formatting), type for short text.
    #[default]
    Auto,
    /// Always synthesize keystrokes.
    Type,
    /// Always paste via the clipboard (restored afterwards when `preserve_clipboard`).
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDepth {
    #[default]
    Low,
    Medium,
    High,
}

/// Whisper's advanced decoding knobs (Mac "Advanced Decoding" sliders).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedDecoding {
    pub enabled: bool,
    pub temperature: f32,
    pub best_of: i32,
    pub temperature_fallback_count: i32,
    pub compression_ratio_threshold: f32,
    pub logprob_threshold: f32,
    pub no_speech_threshold: f32,
}

impl Default for AdvancedDecoding {
    fn default() -> Self {
        Self {
            enabled: false,
            temperature: 0.0,
            best_of: 5,
            temperature_fallback_count: 3,
            compression_ratio_threshold: 2.4,
            logprob_threshold: -1.0,
            no_speech_threshold: 0.6,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    // ---- Speech model ------------------------------------------------------
    pub model_id: String,
    pub engine: SpeechEngine,
    pub decode: DecodeOptions,
    pub advanced_decoding: AdvancedDecoding,
    /// Bias decoding towards dictionary words (whisper initial prompt).
    pub vocabulary_bias: bool,
    pub express_word_boost: bool,
    /// Express decodes each stretch of speech at your pauses while you talk
    /// (Mac "Decode while I speak"; off by default while it's tested).
    #[serde(default)]
    pub express_live_segments: bool,
    /// Fluid Speech Mini multiplies its compressed layers in 8-bit integers
    /// rather than floats (faster on recent Intel CPUs). Set by the speed
    /// test, only where it measured faster.
    #[serde(default)]
    pub express_int8_math: bool,
    /// Which Express (Parakeet) model to use when `engine` is `express`.
    pub express_model: String,
    /// Keep the model resident and run a silent warm-up decode at start.
    pub warm_models: bool,
    /// Custom folder for speech models; `None` = `<data-dir>/models`.
    pub models_dir: Option<String>,

    // ---- Dictation ---------------------------------------------------------
    pub push_to_talk: HotkeyCombo,
    /// A short tap of the shortcut starts hands-free recording.
    pub hands_free_enabled: bool,
    pub hands_free_silence_stop: bool,
    /// Seconds of silence before a hands-free recording stops (1–10).
    pub hands_free_silence_secs: f32,
    /// Hands-free hard cap in seconds (120–1800).
    pub hands_free_max_secs: u32,
    /// Tap Right Ctrl to start a hands-free recording and tap it again to
    /// insert (Mac "Tap Right Option to Dictate"). Off by default.
    #[serde(default)]
    pub right_ctrl_dictation_enabled: bool,
    /// Windows Copilot key (`LWin + LShift + F23`) tap to dictate, for laptops
    /// where the Copilot key replaced Right Ctrl (e.g. Surface Laptop Ultra).
    pub copilot_key_dictation_enabled: bool,
    /// Push-to-talk hard cap in seconds (10–300).
    pub max_recording_secs: u32,
    pub dictation_language: String,
    pub audio_device: Option<String>,
    pub sound_cues: bool,

    // ---- Voice edit --------------------------------------------------------
    pub edit_commands_enabled: bool,
    pub edit_shortcut: HotkeyCombo,
    pub edit_timeout_ms: u64,
    pub edit_max_chars: usize,
    /// With text selected, an instruction said on the dictation shortcut
    /// ("make this shorter") edits it; anything else replaces it as before
    /// (Mac "Edit with the Dictation Shortcut"). English only.
    pub edit_with_dictation_key: bool,
    /// Tap Right Shift to record an edit (of the selection, or the last
    /// dictation) and tap it again to apply it (Mac "Tap Right Command to
    /// Edit"). Off by default; Windows and X11 only.
    pub right_shift_edit_enabled: bool,

    // ---- Text --------------------------------------------------------------
    pub style_mode: StyleMode,
    pub spoken_formatting: bool,
    pub auto_paragraphs: bool,
    pub dictionary_enabled: bool,
    pub fuzzy_dictionary: bool,
    pub snippets_enabled: bool,
    pub disfluency_cleanup: bool,
    pub ai_suggestions: bool,
    pub learn_from_edits: bool,

    // ---- Injection ---------------------------------------------------------
    pub injection_mode: InjectionMode,
    pub preserve_clipboard: bool,
    /// XDG RemoteDesktop portal restore token (Wayland) — lets us re-open the
    /// input-injection session on later launches without re-prompting.
    pub wayland_restore_token: Option<String>,
    /// Refuse to type when the focused field can't be confirmed non-secure.
    pub strict_secure: bool,

    // ---- Local AI ----------------------------------------------------------
    pub llm_provider: LlmProvider,
    pub ollama_endpoint: String,
    pub lmstudio_endpoint: String,
    pub polish_enabled: bool,
    pub polish_engine: PolishEngine,
    pub polish_model: String,
    pub polish_timeout_ms: u64,
    pub polish_max_chars: usize,
    pub chat_model: String,
    pub chat_thinking: ThinkingDepth,
    pub insights_enabled: bool,
    pub insights_model: String,
    pub insights_context_tokens: u32,
    pub insights_thinking: bool,
    pub semantic_enabled: bool,
    pub semantic_auto_index: bool,
    pub semantic_keyword_fallback: bool,
    pub semantic_embedding_model: String,
    pub semantic_summary_enabled: bool,
    pub semantic_summary_model: String,

    // ---- Coach -------------------------------------------------------------
    pub coach_enabled: bool,
    pub coach_first_run_done: bool,
    /// The coach for every way of talking without its own pick in `coach_personas`.
    pub coach_persona: String,
    /// Per-app "way of talking" override, keyed like the Mac's `CoachAppCatalog.key`
    /// (the lowercased app id, else `name:` + the lowercased app name) →
    /// `ai|people|writing|elsewhere|off`.
    pub coach_app_overrides: BTreeMap<String, String>,
    /// Plays the scene partners; empty = the coach model.
    pub coach_partner_model: String,
    /// Answers the judged checks; empty = automatic (the best model that passed
    /// the judge check, else the one recommended for this machine's memory).
    pub coach_judge_model: String,
    /// Writes the note after each rep; empty = automatic, as for the judge.
    pub coach_model: String,
    /// The coach per way of talking (`ai|people|writing|elsewhere` → persona id).
    pub coach_personas: BTreeMap<String, String>,
    /// Read the coach's note aloud after each rep.
    pub coach_read_aloud: bool,
    /// Spoken scenes: your turn starts when the partner stops and ends on a pause.
    pub coach_hands_free: bool,
    /// Model setup was finished or put off, so it doesn't open by itself again.
    pub coach_model_setup_seen: bool,
    /// Preferred system voice for Coach (WebView speech synthesis); empty = automatic.
    pub coach_voice: String,

    // ---- General -----------------------------------------------------------
    pub appearance: Appearance,
    pub launch_at_login: bool,
    pub start_engine_on_launch: bool,
    pub celebrate_milestones: bool,
    pub has_completed_setup: bool,
    pub auto_download_updates: bool,
    pub analytics_time_range: String,
    /// Version whose What's New card was last shown.
    pub last_whats_new_version: Option<String>,
    // Analytics/home: Home's "Enjoying Orttaai?" GitHub star prompt (Mac
    // `githubStarPrompt*`): done for good, times shown, last shown (Unix s).
    pub github_star_prompt_completed: bool,
    pub github_star_prompt_shown_count: u32,
    pub github_star_prompt_last_shown_at: i64,
    /// The last speed test's result (Settings › Model › Performance).
    pub last_speed_test: Option<crate::speedtest::SpeedTestRecord>,
    /// "Not now" on the card that offers the speed test.
    pub speed_test_offer_dismissed: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model_id: "ggml-base.en-q5_1".to_string(),
            engine: SpeechEngine::Whisper,
            decode: DecodeOptions::default(),
            advanced_decoding: AdvancedDecoding::default(),
            vocabulary_bias: true,
            express_word_boost: true,
            express_live_segments: false,
            express_int8_math: false,
            express_model: COHERE_NANO_ID.to_string(),
            warm_models: true,
            models_dir: None,

            push_to_talk: HotkeyCombo::default(),
            hands_free_enabled: true,
            hands_free_silence_stop: true,
            hands_free_silence_secs: 4.0,
            hands_free_max_secs: 600,
            right_ctrl_dictation_enabled: false,
            copilot_key_dictation_enabled: false,
            max_recording_secs: 90,
            dictation_language: "en".to_string(),
            audio_device: None,
            sound_cues: true,

            edit_commands_enabled: true,
            edit_shortcut: HotkeyCombo {
                key: "E".to_string(),
                modifiers: vec![Modifier::Ctrl, Modifier::Shift],
            },
            edit_timeout_ms: 6000,
            edit_max_chars: 1500,
            edit_with_dictation_key: true,
            right_shift_edit_enabled: false,

            style_mode: StyleMode::Clean,
            spoken_formatting: true,
            auto_paragraphs: true,
            dictionary_enabled: true,
            fuzzy_dictionary: true,
            snippets_enabled: true,
            disfluency_cleanup: true,
            ai_suggestions: false,
            learn_from_edits: true,

            injection_mode: InjectionMode::Auto,
            preserve_clipboard: true,
            wayland_restore_token: None,
            strict_secure: false,

            llm_provider: LlmProvider::Ollama,
            ollama_endpoint: "http://localhost:11434".to_string(),
            lmstudio_endpoint: "http://localhost:1234".to_string(),
            polish_enabled: false,
            polish_engine: PolishEngine::PolishProV3,
            polish_model: "gemma4:e2b".to_string(),
            polish_timeout_ms: 3000,
            polish_max_chars: 400,
            chat_model: String::new(),
            chat_thinking: ThinkingDepth::Low,
            insights_enabled: false,
            insights_model: "gemma4:e2b".to_string(),
            insights_context_tokens: 16_384,
            insights_thinking: false,
            semantic_enabled: true,
            semantic_auto_index: true,
            semantic_keyword_fallback: true,
            semantic_embedding_model: "all-minilm".to_string(),
            semantic_summary_enabled: true,
            semantic_summary_model: "gemma4:e2b".to_string(),

            coach_enabled: true,
            coach_first_run_done: false,
            coach_persona: "mentor".to_string(),
            coach_app_overrides: BTreeMap::new(),
            coach_partner_model: "nemotron-3.5-bolt:e4b".to_string(),
            coach_judge_model: String::new(),
            coach_model: String::new(),
            coach_personas: BTreeMap::new(),
            coach_read_aloud: false,
            coach_hands_free: true,
            coach_model_setup_seen: false,
            coach_voice: String::new(),

            appearance: Appearance::System,
            launch_at_login: false,
            start_engine_on_launch: true,
            celebrate_milestones: true,
            has_completed_setup: false,
            auto_download_updates: true,
            analytics_time_range: "30d".to_string(),
            last_whats_new_version: None,
            github_star_prompt_completed: false,
            github_star_prompt_shown_count: 0,
            github_star_prompt_last_shown_at: 0,
            last_speed_test: None,
            speed_test_offer_dismissed: false,
        }
    }
}

/// Express Core: Cohere Transcribe 2.0 Nano (14 languages + auto-detect, Apache 2.0).
pub const COHERE_NANO_ID: &str = "cohere-transcribe-2.0-nano-onnx";

/// Express models that dictate more than English: Express Core (Cohere
/// Transcribe 2.0 Nano), Express Fluid (Fluid Speech Pro), and Parakeet v3.
pub const MULTILINGUAL_EXPRESS_MODELS: &[&str] = &[
    COHERE_NANO_ID,
    "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8",
    "fluid-speech-pro-onnx",
];

/// Multilingual models that also run when the language is "auto": Express Core
/// (Cohere Transcribe 2.0 Nano) and Parakeet v3. Express Fluid needs a chosen
/// language, since "auto" may mean one it doesn't know.
pub const AUTO_DETECT_EXPRESS_MODELS: &[&str] =
    &[COHERE_NANO_ID, "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8"];

/// The 14 languages Cohere Transcribe 2.0 Nano dictates natively (plus "auto").
pub const COHERE_NANO_LANGUAGES: &[&str] = &[
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

/// The 25 languages Parakeet TDT v3 and Fluid Speech Pro transcribe.
pub const PARAKEET_V3_LANGUAGES: &[&str] = &[
    "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt",
    "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
];

impl Settings {
    /// The language dictation runs in (Mac `effectiveDictationLanguage`).
    pub fn effective_language(&self) -> String {
        let lang = self.dictation_language.trim().to_lowercase();
        if lang.is_empty() {
            "auto".to_string()
        } else {
            lang
        }
    }

    /// Express runs only when it is chosen and can dictate the language: English,
    /// or one of the multilingual model's languages (and "auto" for Express Core
    /// and Parakeet v3). Anything else dictates with the Whisper model (Mac
    /// `isExpressEngineActive`).
    pub fn express_active(&self) -> bool {
        if self.engine != SpeechEngine::Express {
            return false;
        }
        let lang = self.effective_language();
        let model = self.express_model.trim();
        if lang == "en" {
            return true;
        }
        if model == COHERE_NANO_ID {
            return lang == "auto" || COHERE_NANO_LANGUAGES.contains(&lang.as_str());
        }
        MULTILINGUAL_EXPRESS_MODELS.contains(&model)
            && (PARAKEET_V3_LANGUAGES.contains(&lang.as_str())
                || (lang == "auto" && AUTO_DETECT_EXPRESS_MODELS.contains(&model)))
    }

    /// Express on English dictation: when its English-only steps run, the
    /// number formatter and Word Boost (Mac `isExpressWordBoostActive`). On
    /// other languages, or "auto", Express's text is kept as the model wrote it.
    pub fn express_english(&self) -> bool {
        self.express_active() && self.effective_language() == "en"
    }

    /// Cross-platform config-file path, or `None` if no home dir can be resolved.
    pub fn config_path() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("ORTTAAI_CONFIG_DIR") {
            return Some(PathBuf::from(dir).join("settings.json"));
        }
        ProjectDirs::from("org", "orttaai", "Orttaai")
            .map(|dirs| dirs.config_dir().join("settings.json"))
    }

    /// Load settings from disk, falling back to defaults on any error.
    pub fn load_or_default() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(json) => Self::from_json_lenient(&json),
            Err(_) => Self::default(),
        }
    }

    /// Parse settings, migrating keys from older desktop builds. Never fails:
    /// unknown/invalid input yields defaults.
    pub fn from_json_lenient(json: &str) -> Self {
        let mut s: Settings = serde_json::from_str(json).unwrap_or_default();
        // v0.2.x stored the old default model; keep whatever the user picked.
        s.clamp();
        s
    }

    /// Persist settings to the config path, creating the directory if needed.
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()
            .ok_or_else(|| std::io::Error::other("no config directory available"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        // Write-then-rename so a crash mid-write never corrupts settings.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Merge a JSON object of changed fields into these settings (the UI sends
    /// partial patches). Invalid patches leave settings untouched.
    pub fn merged(&self, patch: &serde_json::Value) -> Result<Self> {
        let mut base = serde_json::to_value(self)?;
        merge_json(&mut base, patch);
        let mut next: Settings = serde_json::from_value(base)?;
        next.clamp();
        Ok(next)
    }

    /// Keep numeric settings inside the ranges the UI allows.
    pub fn clamp(&mut self) {
        self.hands_free_silence_secs = self.hands_free_silence_secs.clamp(1.0, 10.0);
        self.hands_free_max_secs = self.hands_free_max_secs.clamp(120, 1800);
        self.max_recording_secs = self.max_recording_secs.clamp(10, 300);
        self.decode.n_threads = self.decode.n_threads.clamp(0, 256);
        self.polish_timeout_ms = self.polish_timeout_ms.clamp(500, 30_000);
        self.polish_max_chars = self.polish_max_chars.clamp(50, 5000);
        self.edit_timeout_ms = self.edit_timeout_ms.clamp(1000, 60_000);
        self.edit_max_chars = self.edit_max_chars.clamp(100, 20_000);
        self.insights_context_tokens = self.insights_context_tokens.clamp(2048, 131_072);
    }

    /// The endpoint for the configured LLM provider.
    pub fn llm_endpoint(&self) -> &str {
        match self.llm_provider {
            LlmProvider::Ollama => &self.ollama_endpoint,
            LlmProvider::LmStudio => &self.lmstudio_endpoint,
        }
    }
}

/// Recursive JSON object merge: objects merge key-by-key, everything else replaces.
pub fn merge_json(base: &mut serde_json::Value, patch: &serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
            for (k, v) in p {
                match b.get_mut(k) {
                    Some(slot) if slot.is_object() && v.is_object() => merge_json(slot, v),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, p) => *b = p.clone(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn express_runs_only_for_supported_languages() {
        // Default Express Core (Cohere Nano): 14 languages + auto-detect.
        let mut s = super::Settings {
            engine: super::SpeechEngine::Express,
            ..super::Settings::default()
        };
        assert_eq!(s.express_model, super::COHERE_NANO_ID);
        for lang in ["en", "fr", "de", "ar", "ja", "zh", "auto"] {
            s.dictation_language = lang.into();
            assert!(s.express_active(), "Express Core supports {lang}");
        }
        s.dictation_language = "sv".into();
        assert!(
            !s.express_active(),
            "Swedish falls back to Whisper on Express Core"
        );

        // Express Lite (Fluid Speech Mini): English only.
        s.express_model = "fluid-speech-mini-onnx".into();
        s.dictation_language = "en".into();
        assert!(s.express_active());
        s.dictation_language = "fr".into();
        assert!(
            !s.express_active(),
            "French dictates with Whisper on Express Lite"
        );
        s.dictation_language = "auto".into();
        assert!(!s.express_active(), "auto may not be English");

        // Parakeet v3: 25 European languages + auto, not Japanese.
        s.express_model = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8".into();
        assert!(s.express_active(), "Parakeet v3 handles auto");
        s.dictation_language = "de".into();
        assert!(s.express_active());
        s.dictation_language = "ja".into();
        assert!(!s.express_active(), "not one of Parakeet v3's languages");
        s.engine = super::SpeechEngine::Whisper;
        assert!(!s.express_active());
    }

    #[test]
    fn fluid_speech_pro_needs_a_chosen_language() {
        let mut s = super::Settings {
            engine: super::SpeechEngine::Express,
            express_model: "fluid-speech-pro-onnx".into(),
            ..super::Settings::default()
        };
        for lang in ["en", "fr", "de", "uk", "mt"] {
            s.dictation_language = lang.into();
            assert!(s.express_active(), "{lang}");
        }
        s.dictation_language = "auto".into();
        assert!(!s.express_active(), "auto stays on Whisper, as on the Mac");
        s.dictation_language = "ja".into();
        assert!(!s.express_active());
    }

    #[test]
    fn english_only_steps_run_only_on_english_express_dictation() {
        let mut s = super::Settings {
            engine: super::SpeechEngine::Express,
            express_model: super::MULTILINGUAL_EXPRESS_MODELS[0].into(),
            ..super::Settings::default()
        };
        s.dictation_language = "en".into();
        assert!(s.express_english());
        for lang in ["de", "auto"] {
            s.dictation_language = lang.into();
            assert!(s.express_active(), "{lang}");
            assert!(
                !s.express_english(),
                "{lang}: no English number formatting or Word Boost"
            );
        }
        s.engine = super::SpeechEngine::Whisper;
        s.dictation_language = "en".into();
        assert!(!s.express_english());
    }

    use super::*;

    #[test]
    fn old_settings_files_still_load() {
        let old = r#"{"model_id":"ggml-small.en","push_to_talk":{"key":"Space","modifiers":["ctrl","shift"]},"preserve_clipboard":false,"low_latency":false,"ollama_endpoint":"http://x:1"}"#;
        let s = Settings::from_json_lenient(old);
        assert_eq!(s.model_id, "ggml-small.en");
        assert!(!s.preserve_clipboard);
        assert_eq!(s.ollama_endpoint, "http://x:1");
        assert!(s.hands_free_enabled);
        assert_eq!(s.max_recording_secs, 90);
    }

    #[test]
    fn garbage_yields_defaults() {
        let s = Settings::from_json_lenient("not json");
        assert_eq!(s.model_id, Settings::default().model_id);
    }

    #[test]
    fn merge_patch_updates_nested_and_clamps() {
        let s = Settings::default();
        let next = s
            .merged(&serde_json::json!({
                "decode": {"preset": "fast"},
                "max_recording_secs": 9999,
                "style_mode": "formal"
            }))
            .unwrap();
        assert_eq!(next.decode.preset, crate::types::DecodePreset::Fast);
        assert_eq!(next.decode.language.as_deref(), Some("en"));
        assert_eq!(next.max_recording_secs, 300);
        assert_eq!(next.style_mode, StyleMode::Formal);
    }

    #[test]
    fn bad_patch_errors() {
        let s = Settings::default();
        assert!(s
            .merged(&serde_json::json!({"max_recording_secs": "x"}))
            .is_err());
    }
}
