//! Which transcript pipeline and voice-edit rewriter the engine uses.
//!
//! The pipeline mirrors the Mac's finalize path: the text processor
//! (dictionary → fuzzy dictionary → snippets → filler cleanup → spoken
//! formatting → automatic paragraphs), then the optional local-LLM polish
//! (S1-mini or a general model), which never fails — it falls back to the
//! cleaned text. Express (Parakeet) output gets the Mac's number formatting
//! first. The engine rebuilds both on `settings-changed` and `memory-changed`,
//! so changes apply without a restart.

use orttaai_core::coordinator::{EditRewriter, PipelineOutput, TranscriptPipeline};
use orttaai_core::llm::{client_from_settings, polish_pro_v3_client, LlmClient};
use orttaai_core::memory::MemoryService;
use orttaai_core::polish::{PolishOptions, Polisher};
use orttaai_core::settings::Settings;
use orttaai_core::store::Store;
use orttaai_core::text::{format_numbers, TextOptions, TextProcessor};
use std::sync::Arc;
use std::time::Instant;

/// The full desktop pipeline: text processor + optional polish.
pub struct AppPipeline {
    processor: TextProcessor,
    polisher: Option<Polisher>,
    /// Express on English dictation: its number words are formatted the way
    /// Whisper writes them. Other languages keep the model's text.
    express: bool,
}

impl TranscriptPipeline for AppPipeline {
    fn process(&self, raw: &str, app: Option<&str>) -> PipelineOutput {
        let started = Instant::now();
        let input = if self.express {
            format_numbers(raw)
        } else {
            raw.to_string()
        };
        let out = self.processor.process_for_app(&input, app);
        let text_ms = started.elapsed().as_millis() as i64;

        // A snippet is the user's own exact text — never rewrite it (Mac skips
        // polish when a snippet expanded).
        let (text, polished, polish_ms) = match &self.polisher {
            Some(p) if out.snippet_hits.is_empty() && !out.text.trim().is_empty() => {
                let o = p.polish(&out.text, app);
                (o.text, o.polished, o.ms)
            }
            _ => (out.text, false, 0),
        };
        PipelineOutput {
            text,
            dictionary_hits: out.dictionary_hits,
            snippet_hits: out.snippet_hits,
            polished,
            text_ms,
            polish_ms,
        }
    }

    fn warm_if_idle(&self) {
        if let Some(p) = &self.polisher {
            p.warm_if_idle();
        }
    }
}

/// The text processor for these settings, falling back to an empty memory if
/// the store can't be opened (dictation must never fail on it).
fn processor(settings: &Settings) -> TextProcessor {
    match Store::open_default().and_then(|s| s.load_memory_rules()) {
        Ok(mut memory) => {
            // A pair from an ordinary word to a word with a sound anchor
            // ("email" to Eimailar) is decided by the sound in the engine,
            // not rewritten every time the ordinary word is said.
            let anchors = crate::sound::book(settings);
            if !anchors.is_empty() {
                memory.leave_to_sound(|source, target| {
                    orttaai_core::sound::learn::pair_decided_by_sound(&anchors, source, target)
                });
            }
            TextProcessor::new(TextOptions::from_settings(settings), memory)
        }
        Err(e) => {
            eprintln!("orttaai: personal memory unavailable ({e}); dictating without it");
            TextProcessor::new(TextOptions::from_settings(settings), MemoryService::new())
        }
    }
}

/// The transcript pipeline for these settings.
pub fn build_pipeline(settings: &Settings) -> Box<dyn TranscriptPipeline> {
    let processor = processor(settings);
    // Formal and Casual are written by Polish, so they apply only while Polish
    // is on (Settings › Text says so); otherwise dictation reads as Clean.
    let polisher = settings.polish_enabled.then(|| {
        let opts = PolishOptions::from_settings(settings);
        let protected = processor.dictionary_targets();
        let client = if settings.polish_engine == orttaai_core::settings::PolishEngine::PolishProV3
        {
            polish_pro_v3_client(settings)
        } else {
            client_from_settings(settings)
        };
        Polisher::new(client, opts.with_protected_words(protected))
    });
    Box::new(AppPipeline {
        processor,
        polisher,
        express: settings.express_english(),
    })
}

/// Voice edit through the local LLM (Mac `EditCommandProcessor`), with its
/// circuit breaker: a model that is off or stuck is left alone for a while
/// instead of being waited on at every edit.
struct LlmRewriter {
    client: Arc<dyn LlmClient>,
    options: orttaai_core::edit::EditOptions,
    processor: orttaai_core::edit::EditCommandProcessor,
}

impl EditRewriter for LlmRewriter {
    fn rewrite(&self, selection: &str, instruction: &str) -> orttaai_core::Result<String> {
        self.processor
            .rewrite(self.client.as_ref(), &self.options, selection, instruction)
    }
}

/// The model voice edit uses: the polish model, as Settings says, unless it's
/// S1-mini (a polish-only fine-tune that can't follow edit instructions); then
/// the chat or insights model.
pub fn edit_model(settings: &Settings) -> Option<String> {
    [
        &settings.polish_model,
        &settings.chat_model,
        &settings.insights_model,
    ]
    .into_iter()
    .map(|m| m.trim())
    .find(|m| !m.is_empty() && !m.to_ascii_lowercase().contains("s1-mini"))
    .map(str::to_string)
}

/// The voice-edit rewriter for these settings; `None` when voice edit is off
/// or no local model is configured (the engine then explains what's missing).
pub fn build_rewriter(settings: &Settings) -> Option<Box<dyn EditRewriter>> {
    if !settings.edit_commands_enabled {
        return None;
    }
    let mut client = client_from_settings(settings);
    let mut word_hints = Vec::new();
    let v3_model = if settings.polish_engine == orttaai_core::settings::PolishEngine::PolishProV3 {
        let v3_client = polish_pro_v3_client(settings);
        let found = v3_client
            .list_models()
            .ok()
            .map(|models| models.into_iter().map(|m| m.name).collect::<Vec<_>>())
            .and_then(|names| orttaai_core::llm::catalog::installed_polish_pro_v3(&names));
        if found.is_some() {
            client = v3_client;
        }
        found
    } else {
        None
    };
    let model = match v3_model {
        Some(v3) => {
            word_hints = processor(settings).dictionary_targets();
            v3
        }
        None => edit_model(settings)?,
    };
    Some(Box::new(LlmRewriter {
        client,
        options: orttaai_core::edit::EditOptions {
            model,
            timeout_ms: settings.edit_timeout_ms,
            max_chars: settings.edit_max_chars,
            word_hints,
        },
        processor: orttaai_core::edit::EditCommandProcessor::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_model_skips_s1_mini_and_blanks() {
        let s = Settings {
            chat_model: " ".into(),
            polish_model: "hf.co/superwhisper/s1-mini-GGUF:Q4_K_M".into(),
            insights_model: "qwen3:4b".into(),
            ..Default::default()
        };
        assert_eq!(edit_model(&s).as_deref(), Some("qwen3:4b"));
        let none = Settings {
            chat_model: String::new(),
            polish_model: String::new(),
            insights_model: String::new(),
            ..Default::default()
        };
        assert!(edit_model(&none).is_none());
        let polish_first = Settings {
            chat_model: "llama3.2:3b".into(),
            polish_model: "qwen3:4b".into(),
            ..Default::default()
        };
        assert_eq!(edit_model(&polish_first).as_deref(), Some("qwen3:4b"));
    }

    #[test]
    fn pipeline_cleans_and_skips_polish_when_off() {
        let s = Settings {
            polish_enabled: false,
            ..Default::default()
        };
        let p = AppPipeline {
            processor: TextProcessor::new(TextOptions::from_settings(&s), MemoryService::new()),
            polisher: None,
            express: false,
        };
        let out = p.process("um so the meeting is at noon", None);
        assert!(!out.polished);
        assert!(!out.text.to_lowercase().starts_with("um"), "{}", out.text);
    }

    #[test]
    fn rewriter_needs_voice_edit_on() {
        let s = Settings {
            edit_commands_enabled: false,
            chat_model: "qwen3:4b".into(),
            ..Default::default()
        };
        assert!(build_rewriter(&s).is_none());
    }
}
