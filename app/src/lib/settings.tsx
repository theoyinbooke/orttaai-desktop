// App-wide settings context. The backend owns the `Settings` JSON (see
// core/src/settings.rs); the UI reads it whole and writes partial patches.
import { createContext, useCallback, useContext, useEffect, useState, type ReactNode } from "react";
import { call, useEvent } from "./api";

export type Modifier = "ctrl" | "shift" | "alt" | "meta";
export type HotkeyCombo = { key: string; modifiers: Modifier[] };

export type Settings = {
  model_id: string;
  engine: "whisper" | "express";
  decode: { preset: "fast" | "balanced" | "accuracy"; temperature: number; n_threads: number };
  advanced_decoding: {
    enabled: boolean;
    temperature: number;
    best_of: number;
    temperature_fallback_count: number;
    compression_ratio_threshold: number;
    logprob_threshold: number;
    no_speech_threshold: number;
  };
  vocabulary_bias: boolean;
  express_word_boost: boolean;
  express_live_segments: boolean;
  express_int8_math: boolean;
  /** Express model id (Fluid Speech Mini, or Parakeet v3), used when `engine` is "express". */
  express_model: string;
  warm_models: boolean;
  /** Custom speech-model folder; null = the default data folder. */
  models_dir: string | null;

  push_to_talk: HotkeyCombo;
  hands_free_enabled: boolean;
  hands_free_silence_stop: boolean;
  hands_free_silence_secs: number;
  hands_free_max_secs: number;
  /** Tap Right Ctrl to start, tap again to insert (Mac: Right Option). */
  right_ctrl_dictation_enabled: boolean;
  /** Windows Copilot key (Win+Shift+F23) tap to dictate, for laptops without Right Ctrl. */
  copilot_key_dictation_enabled: boolean;
  max_recording_secs: number;
  dictation_language: string;
  audio_device: string | null;
  sound_cues: boolean;

  edit_commands_enabled: boolean;
  edit_shortcut: HotkeyCombo;
  edit_timeout_ms: number;
  edit_max_chars: number;
  /** With text selected, an instruction said on the dictation shortcut edits it. English only. */
  edit_with_dictation_key: boolean;
  /** Tap Right Shift to edit the selection or the last dictation (Mac: Right Command). */
  right_shift_edit_enabled: boolean;

  style_mode: "raw" | "clean" | "formal" | "casual";
  spoken_formatting: boolean;
  auto_paragraphs: boolean;
  dictionary_enabled: boolean;
  fuzzy_dictionary: boolean;
  snippets_enabled: boolean;
  disfluency_cleanup: boolean;
  ai_suggestions: boolean;
  learn_from_edits: boolean;

  injection_mode: "auto" | "type" | "paste";
  preserve_clipboard: boolean;
  wayland_restore_token: string | null;
  strict_secure: boolean;

  llm_provider: "ollama" | "lm_studio";
  ollama_endpoint: string;
  lmstudio_endpoint: string;
  polish_enabled: boolean;
  polish_engine: "polish_pro_v3" | "s1_mini" | "local_llm";
  polish_model: string;
  polish_timeout_ms: number;
  polish_max_chars: number;
  chat_model: string;
  chat_thinking: "low" | "medium" | "high";
  insights_enabled: boolean;
  insights_model: string;
  insights_context_tokens: number;
  insights_thinking: boolean;
  semantic_enabled: boolean;
  semantic_auto_index: boolean;
  semantic_keyword_fallback: boolean;
  semantic_embedding_model: string;
  semantic_summary_enabled: boolean;
  semantic_summary_model: string;

  coach_enabled: boolean;
  coach_first_run_done: boolean;
  coach_persona: string;
  coach_app_overrides: Record<string, string>;
  coach_partner_model: string;
  coach_judge_model: string;
  // Coach: note writer ("" = automatic), coach per way of talking, read-aloud,
  // hands-free scenes, setup card seen, preferred speech voice ("" = automatic).
  coach_model: string;
  coach_personas: Record<string, string>;
  coach_read_aloud: boolean;
  coach_hands_free: boolean;
  coach_model_setup_seen: boolean;
  coach_voice: string;

  appearance: "system" | "light" | "dark";
  launch_at_login: boolean;
  start_engine_on_launch: boolean;
  /** Windows: keep a small pill on screen while idle (hover hint, click to dictate). */
  celebrate_milestones: boolean;
  has_completed_setup: boolean;
  auto_download_updates: boolean;
  analytics_time_range: string;
  last_whats_new_version: string | null;
  // Analytics/home: Home's GitHub star prompt state.
  github_star_prompt_completed: boolean;
  github_star_prompt_shown_count: number;
  github_star_prompt_last_shown_at: number;
  last_speed_test: SpeedTestRecord | null;
  speed_test_offer_dismissed: boolean;
};

export type SpeedTestRecord = {
  model: string;
  best: number;
  best_ms: number;
  recommended: number;
  recommended_ms: number | null;
  /** Fluid Speech Mini with integer maths, when timed, and whether it was kept. */
  int8_math_ms?: number | null;
  int8_math?: boolean;
  at: number;
};

type DeepPartial<T> = { [K in keyof T]?: T[K] extends object ? DeepPartial<T[K]> | T[K] : T[K] };
export type SettingsPatch = DeepPartial<Settings>;

const Ctx = createContext<{
  settings: Settings | null;
  /** Why the settings couldn't be loaded, until a reload succeeds. */
  error: string | null;
  patch: (p: SettingsPatch) => Promise<Settings | null>;
  reload: () => void;
}>({ settings: null, error: null, patch: async () => null, reload: () => {} });

export function SettingsProvider({ children }: { children: ReactNode }) {
  const [settings, setSettings] = useState<Settings | null>(null);
  const [error, setError] = useState<string | null>(null);
  const reload = useCallback(() => {
    setError(null);
    call<Settings>("get_settings")
      .then(setSettings)
      .catch((e) => setError(String(e)));
  }, []);
  useEffect(reload, [reload]);
  useEvent<Settings>("settings-changed", (s) => {
    setSettings(s);
    setError(null);
  });
  const patch = useCallback(async (p: SettingsPatch) => {
    const next = await call<Settings>("update_settings", { patch: p });
    setSettings(next);
    return next;
  }, []);
  return <Ctx.Provider value={{ settings, error, patch, reload }}>{children}</Ctx.Provider>;
}

/** `{ settings, error, patch, reload }` — `patch` saves immediately and rejects with the error. */
export const useSettings = () => useContext(Ctx);

export function comboToString(c: HotkeyCombo | undefined | null): string {
  if (!c) return "";
  const names: Record<Modifier, string> = { ctrl: "Ctrl", shift: "Shift", alt: "Alt", meta: "Super" };
  return [...c.modifiers.map((m) => names[m]), c.key].join("+");
}
