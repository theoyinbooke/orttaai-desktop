//! Express Core: Cohere Transcribe 2.0 Nano (`CohereLabs/cohere-transcribe-2.0-nano`,
//! Apache 2.0) running on ONNX Runtime via [`super::onnx`].
//!
//! Includes:
//! - Exact Slaney log-mel frontend (`16 kHz`, `n_fft=512`, `win_length=400`,
//!   `hop_length=160`, `128` bins, `preemphasis=0.97`).
//! - Dynamic-length INT8 FastConformer encoder with precomputed 4-layer
//!   cross-attention K/V and built-in 80 ms 14,965-class CTC word-alignment head.
//! - Unified KV-cached INT8 GQA decoder (1-shot 6-token prompt prefill +
//!   single-token autoregressive steps with repetition-loop guard).
//! - Built-in CTC Viterbi forced aligner (`<1 ms`) producing word-level
//!   timestamps for Word Boost and Sound Anchors with zero separate CTC model.
//! - Mid-decode cancellation via [`super::onnx::StopOnCancel`].

use super::onnx::{Input, Session, SessionConfig};
use crate::error::{CoreError, Result};
use rustfft::num_complex::Complex64;
use rustfft::FftPlanner;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SAMPLE_RATE: usize = 16_000;
const N_FFT: usize = 512;
const HALF_FFT: usize = 256;
const N_FREQ_BINS: usize = 257;
const WIN_LENGTH: usize = 400;
const HOP_LENGTH: usize = 160;
const N_MELS: usize = 128;
const PREEMPHASIS: f32 = 0.97;
const LOG_ZERO_GUARD: f32 = 5.960_464_5e-8; // 2^-24
const NORM_EPS: f32 = 1e-5;
const FRAME_SECONDS: f32 = 0.08;
/// Single-pass limit (34 s = 3400 mel frames = 425 enc frames, well inside MAX_ENC_LEN=512).
const MAX_SINGLE_PASS_SAMPLES: usize = 34 * SAMPLE_RATE;

/// Files in a Cohere Transcribe 2.0 Nano ONNX model folder.
pub const FILES: [&str; 6] = [
    "encoder.int8.onnx",
    "decoder.int8.onnx",
    "vocab.json",
    "alignment_vocab.json",
    "mel_filters_128x257_f32.bin",
    "cohere_manifest.json",
];

pub fn is_model_dir(dir: &Path) -> bool {
    files(dir).iter().all(|f| f.is_file())
}

pub fn files(dir: &Path) -> Vec<PathBuf> {
    FILES.iter().map(|f| dir.join(f)).collect()
}

/// Output of one Cohere transcription: text + word-level timestamps from the
/// built-in 80 ms CTC alignment head (edge punctuation stripped).
#[derive(Debug, Clone, Default)]
pub struct Decoded {
    pub text: String,
    pub tokens: Vec<String>,
    pub starts: Vec<f32>,
    pub durations: Vec<f32>,
}

#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    decoder_start_id: i64,
    startofcontext_id: i64,
    startoftranscript_id: i64,
    pnc_id: i64,
    clean_id: i64,
    unklang_id: i64,
    eos_id: i64,
    languages: HashMap<String, i64>,
    max_dec_len: usize,
    max_enc_len: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct AlignVocabFile {
    vocab_size: usize,
    blank_id: usize,
    token_to_id: HashMap<String, usize>,
}

struct CtcAligner {
    vocab_size: usize,
    blank_id: usize,
    token_to_id: HashMap<String, usize>,
    max_piece_chars: usize,
}

impl CtcAligner {
    fn load(path: &Path) -> Result<Self> {
        let parsed: AlignVocabFile = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|e| CoreError::Transcription(format!("Cohere alignment vocab: {e}")))?;
        let max_piece_chars = parsed
            .token_to_id
            .keys()
            .map(|k| k.chars().count())
            .max()
            .unwrap_or(16);
        Ok(Self {
            vocab_size: parsed.vocab_size,
            blank_id: parsed.blank_id,
            token_to_id: parsed.token_to_id,
            max_piece_chars,
        })
    }

    fn strip_edge_punctuation(raw: &str) -> &str {
        let mut start = None;
        let mut end = 0usize;
        for (idx, ch) in raw.char_indices() {
            if ch.is_alphanumeric() {
                if start.is_none() {
                    start = Some(idx);
                }
                end = idx + ch.len_utf8();
            }
        }
        match start {
            Some(s) if s < end => &raw[s..end],
            _ => "",
        }
    }

    fn encode_word(&self, raw: &str) -> Vec<usize> {
        let folded: Vec<char> = raw.to_lowercase().chars().collect();
        let mut cleaned = String::with_capacity(folded.len());
        for (i, &ch) in folded.iter().enumerate() {
            // Letters, digits and apostrophes, plus a decimal point between digits.
            let decimal_point = ch == '.'
                && i > 0
                && i + 1 < folded.len()
                && folded[i - 1].is_ascii_digit()
                && folded[i + 1].is_ascii_digit();
            if ch.is_alphanumeric() || ch == '\'' || decimal_point {
                cleaned.push(ch);
            }
        }
        if cleaned.is_empty() {
            return Vec::new();
        }
        let target: Vec<char> = format!("▁{cleaned}").chars().collect();
        let mut ids = Vec::new();
        let mut idx = 0usize;
        while idx < target.len() {
            let max_len = self.max_piece_chars.min(target.len() - idx);
            let mut matched = false;
            for len in (1..=max_len).rev() {
                let piece: String = target[idx..idx + len].iter().collect();
                if let Some(&id) = self.token_to_id.get(&piece) {
                    if id != self.blank_id {
                        ids.push(id);
                        idx += len;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                idx += 1;
            }
        }
        ids
    }

    /// Viterbi forced alignment of `transcript` against `[1, T_enc, vocab_size]` CTC logits.
    fn align(
        &self,
        transcript: &str,
        ctc_logits: &[f32],
        valid_frames: usize,
    ) -> (Vec<String>, Vec<f32>, Vec<f32>) {
        if valid_frames == 0 || ctc_logits.len() < valid_frames * self.vocab_size {
            return Default::default();
        }
        let mut word_labels: Vec<(String, Vec<usize>)> = Vec::new();
        let mut flat_labels: Vec<usize> = Vec::new();
        for raw in transcript.split_whitespace() {
            let clean = Self::strip_edge_punctuation(raw);
            if clean.is_empty() {
                continue;
            }
            let ids = self.encode_word(clean);
            flat_labels.extend_from_slice(&ids);
            word_labels.push((clean.to_string(), ids));
        }
        if flat_labels.is_empty() {
            return Default::default();
        }
        let repeats = flat_labels.windows(2).filter(|w| w[0] == w[1]).count();
        let split = if valid_frames >= flat_labels.len() + repeats {
            1usize
        } else if valid_frames * 2 >= flat_labels.len() + repeats {
            2usize
        } else {
            return Default::default();
        };

        // Compute log-softmax only for blank + unique target labels.
        let mut unique_ids: Vec<usize> = Vec::new();
        let mut id_to_col: HashMap<usize, usize> = HashMap::new();
        for &id in std::iter::once(&self.blank_id).chain(flat_labels.iter()) {
            if let std::collections::hash_map::Entry::Vacant(e) = id_to_col.entry(id) {
                let col = unique_ids.len();
                e.insert(col);
                unique_ids.push(id);
            }
        }
        let blank_col = id_to_col[&self.blank_id];
        let num_cols = unique_ids.len();
        let t_steps = valid_frames * split;
        let mut col_log_probs = vec![-1e9f32; t_steps * num_cols];

        for f in 0..valid_frames {
            let row = &ctc_logits[f * self.vocab_size..(f + 1) * self.vocab_size];
            let max_v = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let sum_exp: f32 = row.iter().map(|&v| (v - max_v).exp()).sum();
            let lse = max_v + sum_exp.max(1e-30).ln();
            for s in 0..split {
                let out_off = (f * split + s) * num_cols;
                for (col, &tok_id) in unique_ids.iter().enumerate() {
                    col_log_probs[out_off + col] = row[tok_id] - lse;
                }
            }
        }

        let u_len = flat_labels.len();
        let s_len = 2 * u_len + 1;
        let neg_inf = -1e30f32;
        let mut prev = vec![neg_inf; s_len];
        let mut curr = vec![neg_inf; s_len];
        let mut back = vec![0u8; t_steps * s_len];
        let label_cols: Vec<usize> = flat_labels.iter().map(|id| id_to_col[id]).collect();

        prev[0] = col_log_probs[blank_col];
        if s_len > 1 {
            prev[1] = col_log_probs[label_cols[0]];
        }
        for t in 1..t_steps {
            let row_off = t * num_cols;
            let back_off = t * s_len;
            for s in 0..s_len {
                let emit = if s & 1 == 0 {
                    col_log_probs[row_off + blank_col]
                } else {
                    col_log_probs[row_off + label_cols[s >> 1]]
                };
                let mut best = prev[s];
                let mut mv = 0u8;
                if s >= 1 && prev[s - 1] > best {
                    best = prev[s - 1];
                    mv = 1;
                }
                if (s & 1 == 1) && s >= 3 {
                    let cur_l = flat_labels[s >> 1];
                    let prev_l = flat_labels[(s >> 1) - 1];
                    if cur_l != prev_l && prev[s - 2] > best {
                        best = prev[s - 2];
                        mv = 2;
                    }
                }
                curr[s] = best + emit;
                back[back_off + s] = mv;
            }
            std::mem::swap(&mut prev, &mut curr);
        }

        let mut state = if s_len >= 2 && prev[s_len - 2] > prev[s_len - 1] {
            s_len - 2
        } else {
            s_len - 1
        };
        let mut label_start = vec![t_steps; u_len];
        let mut label_end = vec![0usize; u_len];
        for t in (0..t_steps).rev() {
            if state & 1 == 1 {
                let u = state >> 1;
                label_start[u] = label_start[u].min(t);
                label_end[u] = label_end[u].max(t + 1);
            }
            if t > 0 {
                state = state.saturating_sub(usize::from(back[t * s_len + state]));
            }
        }

        let step_sec = FRAME_SECONDS / split as f32;
        let mut tokens = Vec::with_capacity(word_labels.len());
        let mut starts = Vec::with_capacity(word_labels.len());
        let mut durations = Vec::with_capacity(word_labels.len());
        let mut cursor = 0usize;
        for (word, ids) in word_labels {
            if ids.is_empty() {
                continue;
            }
            let first = cursor;
            let last = cursor + ids.len() - 1;
            cursor += ids.len();
            let s_frame = label_start[first];
            let e_frame = label_end[last];
            if s_frame < t_steps && e_frame > s_frame {
                let start = s_frame as f32 * step_sec;
                let dur = (e_frame - s_frame) as f32 * step_sec;
                tokens.push(format!("▁{word}"));
                starts.push(start);
                durations.push(dur);
            }
        }
        (tokens, starts, durations)
    }
}

pub struct CohereModel {
    manifest: Manifest,
    vocab: Vec<String>,
    special_ids: HashSet<i64>,
    aligner: CtcAligner,
    /// `[N_MELS][N_FREQ_BINS]` row-major Slaney mel filterbank.
    mel_filters: Vec<f32>,
    window: Vec<f64>,
    fft: Arc<dyn rustfft::Fft<f64>>,
    encoder: Session,
    decoder: Session,
}

impl CohereModel {
    pub fn load(dir: &Path, threads: i32) -> Result<Self> {
        for f in files(dir) {
            if !f.is_file() {
                return Err(CoreError::Transcription(format!(
                    "Express Core file missing: {}",
                    f.display()
                )));
            }
        }
        let manifest: Manifest =
            serde_json::from_slice(&std::fs::read(dir.join("cohere_manifest.json"))?)
                .map_err(|e| CoreError::Transcription(format!("Cohere manifest: {e}")))?;

        let vocab_map: HashMap<String, String> =
            serde_json::from_slice(&std::fs::read(dir.join("vocab.json"))?)
                .map_err(|e| CoreError::Transcription(format!("Cohere vocab: {e}")))?;
        let max_id = vocab_map
            .keys()
            .filter_map(|k| k.parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        let mut vocab = vec![String::new(); max_id + 1];
        let mut special_ids = HashSet::new();
        for (k, piece) in vocab_map {
            if let Ok(id) = k.parse::<usize>() {
                if piece.starts_with("<|") && piece.ends_with("|>") {
                    special_ids.insert(id as i64);
                }
                vocab[id] = piece;
            }
        }
        special_ids.insert(manifest.eos_id);
        special_ids.insert(manifest.startofcontext_id);
        special_ids.insert(manifest.startoftranscript_id);
        special_ids.insert(manifest.pnc_id);
        special_ids.insert(manifest.clean_id);
        special_ids.insert(manifest.unklang_id);

        let aligner = CtcAligner::load(&dir.join("alignment_vocab.json"))?;

        let filter_bytes = std::fs::read(dir.join("mel_filters_128x257_f32.bin"))?;
        let expected_bytes = N_MELS * N_FREQ_BINS * 4;
        if filter_bytes.len() != expected_bytes {
            return Err(CoreError::Transcription(format!(
                "Cohere mel filterbank size {} != {expected_bytes}",
                filter_bytes.len()
            )));
        }
        let mel_filters: Vec<f32> = filter_bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();

        let mut window = vec![0.0f64; N_FFT];
        let pad_left = (N_FFT - WIN_LENGTH) / 2;
        for i in 0..WIN_LENGTH {
            let w =
                0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (WIN_LENGTH - 1) as f64).cos();
            window[pad_left + i] = f64::from(w as f32);
        }
        let fft = FftPlanner::<f64>::new().plan_fft_forward(N_FFT);

        let enc_cfg = SessionConfig {
            threads,
            spin: true,
        };
        let dec_cfg = SessionConfig {
            threads: threads.clamp(1, 4),
            spin: false,
        };
        let encoder = Session::load(&dir.join("encoder.int8.onnx"), enc_cfg)?;
        let decoder = Session::load(&dir.join("decoder.int8.onnx"), dec_cfg)?;

        Ok(Self {
            manifest,
            vocab,
            special_ids,
            aligner,
            mel_filters,
            window,
            fft,
            encoder,
            decoder,
        })
    }

    pub fn supports_language(&self, lang: Option<&str>) -> bool {
        match lang {
            None | Some("auto") | Some("") => true,
            Some(code) => self
                .manifest
                .languages
                .contains_key(&code.to_ascii_lowercase()),
        }
    }

    /// Transcribe 16 kHz mono float samples in clean mode, optionally pinned to a language.
    pub fn transcribe(&self, samples: &[f32], language: Option<&str>) -> Result<Decoded> {
        if samples.is_empty() {
            return Ok(Decoded::default());
        }
        if samples.len() <= MAX_SINGLE_PASS_SAMPLES {
            return self.transcribe_chunk(samples, language);
        }
        // Split >34s recordings at quiet points into <=34s segments and stitch.
        let mut out = Decoded::default();
        let mut offset = 0usize;
        while offset < samples.len() {
            let remaining = samples.len() - offset;
            let end = if remaining <= MAX_SINGLE_PASS_SAMPLES {
                samples.len()
            } else {
                find_quiet_split(samples, offset, offset + MAX_SINGLE_PASS_SAMPLES)
            };
            let chunk = self.transcribe_chunk(&samples[offset..end], language)?;
            let time_offset = offset as f32 / SAMPLE_RATE as f32;
            if !chunk.text.is_empty() {
                if !out.text.is_empty() {
                    out.text.push(' ');
                }
                out.text.push_str(&chunk.text);
            }
            out.tokens.extend(chunk.tokens);
            out.starts
                .extend(chunk.starts.into_iter().map(|t| t + time_offset));
            out.durations.extend(chunk.durations);
            if end <= offset {
                break;
            }
            offset = end;
        }
        Ok(out)
    }

    fn transcribe_chunk(&self, samples: &[f32], language: Option<&str>) -> Result<Decoded> {
        let (feats, valid_frames, padded_frames) = self.mel_features(samples);
        if valid_frames == 0 {
            return Ok(Decoded::default());
        }
        let mel_shape = [1i64, padded_frames as i64, N_MELS as i64];
        let mel_len_arr = [valid_frames as i64];
        let enc_out = self.encoder.run_typed(
            &[
                (c"input_features", Input::F32(&feats, &mel_shape)),
                (c"mel_length", Input::I64(&mel_len_arr, &[1])),
            ],
            &[c"cross_k", c"cross_v", c"ctc_logits", c"enc_len"],
        )?;
        let mut enc_iter = enc_out.into_iter();
        let cross_k = enc_iter.next().unwrap().into_f32()?;
        let cross_v = enc_iter.next().unwrap().into_f32()?;
        let ctc_logits = enc_iter.next().unwrap().into_f32()?;
        let enc_len_t = enc_iter.next().unwrap().into_i64()?;
        let enc_len = enc_len_t.data.first().copied().unwrap_or(1).max(1);
        let t_enc = cross_k.shape.get(2).copied().unwrap_or(enc_len as usize) as i64;

        let lang_id = language
            .map(|l| l.trim().to_ascii_lowercase())
            .and_then(|l| self.manifest.languages.get(&l).copied())
            .unwrap_or(self.manifest.unklang_id);
        let prompt = [
            self.manifest.decoder_start_id,
            self.manifest.startofcontext_id,
            self.manifest.startoftranscript_id,
            lang_id,
            self.manifest.pnc_id,
            self.manifest.clean_id,
        ];

        let ck_shape = [4i64, 8, t_enc, 128];
        let cv_shape = [4i64, 8, t_enc, 128];
        let enc_len_arr = [enc_len];
        let mut past_k: Vec<f32> = Vec::new();
        let mut past_v: Vec<f32> = Vec::new();
        let mut past_len = 0i64;

        // 1-shot 6-token prompt prefill
        let pre_out = self.decoder.run_typed(
            &[
                (c"input_ids", Input::I64(&prompt, &[1, 6])),
                (c"cross_k", Input::F32(&cross_k.data, &ck_shape)),
                (c"cross_v", Input::F32(&cross_v.data, &cv_shape)),
                (c"enc_len", Input::I64(&enc_len_arr, &[1])),
                (c"past_k", Input::F32(&past_k, &[4, 4, past_len, 128])),
                (c"past_v", Input::F32(&past_v, &[4, 4, past_len, 128])),
            ],
            &[c"next_token", c"present_k", c"present_v"],
        )?;
        let mut pre_iter = pre_out.into_iter();
        let mut tok_id = pre_iter
            .next()
            .unwrap()
            .into_i64()?
            .data
            .first()
            .copied()
            .unwrap_or(self.manifest.eos_id);
        let pk = pre_iter.next().unwrap().into_f32()?;
        let pv = pre_iter.next().unwrap().into_f32()?;
        past_len = pk.shape.get(2).copied().unwrap_or(6) as i64;
        past_k = pk.data;
        past_v = pv.data;

        // Autoregressive decoding with repetition-loop guard
        let max_tokens = self
            .manifest
            .max_dec_len
            .saturating_sub(prompt.len() + 2)
            .min(256);
        let mut tokens: Vec<i64> = Vec::with_capacity(64);
        while tok_id != self.manifest.eos_id && tokens.len() < max_tokens {
            tokens.push(tok_id);
            if has_repetition_loop(&tokens) {
                // Trim the repeated tail so runaway loops never corrupt output.
                trim_repetition_tail(&mut tokens);
                break;
            }
            let step_id = [tok_id];
            let step_out = self.decoder.run_typed(
                &[
                    (c"input_ids", Input::I64(&step_id, &[1, 1])),
                    (c"cross_k", Input::F32(&cross_k.data, &ck_shape)),
                    (c"cross_v", Input::F32(&cross_v.data, &cv_shape)),
                    (c"enc_len", Input::I64(&enc_len_arr, &[1])),
                    (c"past_k", Input::F32(&past_k, &[4, 4, past_len, 128])),
                    (c"past_v", Input::F32(&past_v, &[4, 4, past_len, 128])),
                ],
                &[c"next_token", c"present_k", c"present_v"],
            )?;
            let mut it = step_out.into_iter();
            tok_id = it
                .next()
                .unwrap()
                .into_i64()?
                .data
                .first()
                .copied()
                .unwrap_or(self.manifest.eos_id);
            let pk = it.next().unwrap().into_f32()?;
            let pv = it.next().unwrap().into_f32()?;
            past_len = pk.shape.get(2).copied().unwrap_or(past_len as usize + 1) as i64;
            past_k = pk.data;
            past_v = pv.data;
        }

        let text = self.decode_tokens(&tokens);
        let (align_tokens, starts, durations) =
            self.aligner
                .align(&text, &ctc_logits.data, enc_len as usize);
        Ok(Decoded {
            text,
            tokens: align_tokens,
            starts,
            durations,
        })
    }

    fn decode_tokens(&self, ids: &[i64]) -> String {
        detokenize(&self.vocab, &self.special_ids, ids)
    }

    /// Per-feature normalized log-mel features `[padded_frames, 128]` row-major,
    /// matching Hugging Face `CohereAsrFeatureExtractor` and macOS `CohereMelSpectrogram`.
    fn mel_features(&self, samples: &[f32]) -> (Vec<f32>, usize, usize) {
        let n = samples.len();
        if n == 0 {
            return (Vec::new(), 0, 0);
        }
        let max_frames = self.manifest.max_enc_len * 8;
        let valid_frames = (n / HOP_LENGTH).max(1).min(max_frames);
        let padded_frames = valid_frames.div_ceil(8) * 8;

        // Preemphasis into zero-padded buffer [256 zeros | n samples | 256 zeros]
        let mut padded = vec![0.0f32; n + N_FFT];
        padded[HALF_FFT] = samples[0];
        for i in 1..n {
            padded[HALF_FFT + i] = samples[i] - PREEMPHASIS * samples[i - 1];
        }

        // Framed STFT power spectrum -> log-mel `[valid_frames, N_MELS]`
        let mut buf = vec![Complex64::new(0.0, 0.0); N_FFT];
        let mut power = vec![0.0f32; N_FREQ_BINS];
        let mut mel = vec![0.0f32; padded_frames * N_MELS];

        for f in 0..valid_frames {
            let base = f * HOP_LENGTH;
            for k in 0..N_FFT {
                buf[k] = Complex64::new(f64::from(padded[base + k]) * self.window[k], 0.0);
            }
            self.fft.process(&mut buf);
            for b in 0..N_FREQ_BINS {
                let c = buf[b];
                power[b] = (c.re * c.re + c.im * c.im) as f32;
            }
            let row_off = f * N_MELS;
            for m in 0..N_MELS {
                let filt = &self.mel_filters[m * N_FREQ_BINS..(m + 1) * N_FREQ_BINS];
                let mut acc = 0.0f32;
                for b in 0..N_FREQ_BINS {
                    acc += filt[b] * power[b];
                }
                mel[row_off + m] = (acc + LOG_ZERO_GUARD).ln();
            }
        }

        // Per-feature zero-mean unit-variance normalization across valid frames
        if valid_frames > 1 {
            let vf = valid_frames as f32;
            let denom = (valid_frames - 1) as f32;
            for m in 0..N_MELS {
                let mut sum = 0.0f32;
                for f in 0..valid_frames {
                    sum += mel[f * N_MELS + m];
                }
                let mean = sum / vf;
                let mut var_sum = 0.0f32;
                for f in 0..valid_frames {
                    let d = mel[f * N_MELS + m] - mean;
                    var_sum += d * d;
                }
                let inv_std = 1.0 / ((var_sum / denom).sqrt() + NORM_EPS);
                for f in 0..valid_frames {
                    let idx = f * N_MELS + m;
                    mel[idx] = (mel[idx] - mean) * inv_std;
                }
            }
        }

        (mel, valid_frames, padded_frames)
    }
}

/// Find the quietest 100 ms frame in the final 4 s before `hard_end`.
fn find_quiet_split(samples: &[f32], start: usize, hard_end: usize) -> usize {
    let search_start = hard_end
        .saturating_sub(4 * SAMPLE_RATE)
        .max(start + SAMPLE_RATE);
    let win = SAMPLE_RATE / 10;
    let mut best_pos = hard_end;
    let mut best_energy = f32::INFINITY;
    let mut pos = search_start;
    while pos + win <= hard_end {
        let e: f32 = samples[pos..pos + win].iter().map(|s| s * s).sum();
        if e < best_energy {
            best_energy = e;
            best_pos = pos + win / 2;
        }
        pos += win / 2;
    }
    best_pos
}

/// SentencePiece detokenizer with `<0xNN>` UTF-8 byte fallback (Mac
/// `CohereSpeechEngine.decodeTokens`). Byte pieces are gathered as raw bytes,
/// so characters the vocabulary spells byte by byte (CJK, emoji, rare
/// letters) come out whole; other pieces add their text with `▁` as a space;
/// control pieces (`<|…|>`, `<unk>`, `<pad>`) add nothing. A broken byte
/// sequence becomes U+FFFD rather than dropping the rest of the text.
fn detokenize(vocab: &[String], special_ids: &HashSet<i64>, ids: &[i64]) -> String {
    let mut bytes: Vec<u8> = Vec::with_capacity(ids.len() * 6);
    for &id in ids {
        if special_ids.contains(&id) {
            continue;
        }
        let Some(piece) = usize::try_from(id).ok().and_then(|i| vocab.get(i)) else {
            continue;
        };
        if is_control_piece(piece) {
            continue;
        }
        match byte_piece(piece) {
            Some(byte) => bytes.push(byte),
            None => bytes.extend_from_slice(piece.replace('▁', " ").as_bytes()),
        }
    }
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Pieces that stand for no text: `<|…|>` task tokens, `<unk>` and `<pad>`.
fn is_control_piece(piece: &str) -> bool {
    piece == "<unk>" || piece == "<pad>" || (piece.starts_with("<|") && piece.ends_with("|>"))
}

/// The byte a `<0xNN>` byte-fallback piece stands for.
fn byte_piece(piece: &str) -> Option<u8> {
    let hex = piece.strip_prefix("<0x")?.strip_suffix('>')?;
    if hex.len() != 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u8::from_str_radix(hex, 16).ok()
}

/// Consecutive copies of a `period`-token unit at the end of the decode that
/// mark a decoder loop. A single token needs 8, so digit runs spelled one
/// digit per piece ("555-5555", "10000") and natural repeats ("no no no no")
/// survive; a 2-token unit needs 6; 3..=6-token units need 4.
fn loop_copies(period: usize) -> usize {
    match period {
        1 => 8,
        2 => 6,
        _ => 4,
    }
}

/// The unit length (1..=6 tokens) of a repetition loop the decode ends in.
fn repetition_loop_period(tokens: &[i64]) -> Option<usize> {
    (1..=6).find(|&period| {
        let need = period * loop_copies(period);
        tokens.len() >= need && {
            let tail = &tokens[tokens.len() - need..];
            let unit = &tail[..period];
            tail.chunks_exact(period).all(|copy| copy == unit)
        }
    })
}

/// Detect pathological token repetition loops (see [`loop_copies`]).
fn has_repetition_loop(tokens: &[i64]) -> bool {
    repetition_loop_period(tokens).is_some()
}

/// Cut a repetition loop off the end of the decode, keeping one copy of the
/// repeated unit.
fn trim_repetition_tail(tokens: &mut Vec<i64>) {
    if let Some(period) = repetition_loop_period(tokens) {
        let keep = tokens.len() - period * (loop_copies(period) - 1);
        tokens.truncate(keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_edge_punctuation_preserves_internal_symbols() {
        assert_eq!(CtcAligner::strip_edge_punctuation("Orttaai,"), "Orttaai");
        assert_eq!(CtcAligner::strip_edge_punctuation("\"3:30\""), "3:30");
        assert_eq!(CtcAligner::strip_edge_punctuation("$4,250."), "4,250");
        assert_eq!(CtcAligner::strip_edge_punctuation("..."), "");
    }

    /// A tiny vocabulary laid out like Cohere's: control pieces first, then
    /// `<0xNN>` byte-fallback pieces and ordinary pieces.
    fn tiny_vocab() -> (Vec<String>, HashSet<i64>) {
        let vocab: Vec<String> = [
            "<unk>",         // 0
            "<|nospeech|>",  // 1
            "<pad>",         // 2
            "<|endoftext|>", // 3
            "▁Hello",        // 4
            "▁world",        // 5
            "▁",             // 6
            "<0xE4>",        // 7
            "<0xB8>",        // 8
            "<0xAD>",        // 9
            "<0xF0>",        // 10
            "<0x9F>",        // 11
            "<0x98>",        // 12
            "<0x80>",        // 13
            ".",             // 14
            "<0xZZ>",        // 15: not a byte piece
        ]
        .iter()
        .map(|p| p.to_string())
        .collect();
        // As `CohereModel::load` builds it: the `<|…|>` pieces (plus the
        // manifest's ids, which are among them).
        let special: HashSet<i64> = vocab
            .iter()
            .enumerate()
            .filter(|(_, p)| p.starts_with("<|") && p.ends_with("|>"))
            .map(|(i, _)| i as i64)
            .collect();
        (vocab, special)
    }

    #[test]
    fn byte_fallback_pieces_join_into_utf8_characters() {
        let (vocab, special) = tiny_vocab();
        // "▁Hello" "▁" <0xE4><0xB8><0xAD> = "Hello 中"
        assert_eq!(detokenize(&vocab, &special, &[4, 6, 7, 8, 9]), "Hello 中");
        // A character between ordinary pieces, and a 4-byte emoji.
        assert_eq!(
            detokenize(&vocab, &special, &[7, 8, 9, 5, 6, 10, 11, 12, 13, 14]),
            "中 world 😀."
        );
        assert_eq!(detokenize(&vocab, &special, &[4, 5, 14]), "Hello world.");
    }

    #[test]
    fn control_pieces_and_unknown_ids_add_nothing() {
        let (vocab, special) = tiny_vocab();
        // `<unk>` and `<pad>` aren't in the special set but still add nothing;
        // `<|…|>` pieces are skipped even when missing from it.
        assert_eq!(
            detokenize(&vocab, &special, &[0, 4, 2, 1, 5, 3, -1, 999]),
            "Hello world"
        );
        assert_eq!(
            detokenize(&vocab, &HashSet::new(), &[1, 4, 3, 5]),
            "Hello world"
        );
        assert_eq!(detokenize(&vocab, &special, &[]), "");
    }

    #[test]
    fn a_broken_byte_sequence_does_not_drop_the_text() {
        let (vocab, special) = tiny_vocab();
        // Two of the three bytes of 中, then a word: replaced, not lost.
        assert_eq!(
            detokenize(&vocab, &special, &[4, 6, 7, 8, 5]),
            "Hello \u{FFFD} world"
        );
        // A piece that only looks like a byte piece is text.
        assert_eq!(detokenize(&vocab, &special, &[15]), "<0xZZ>");
        assert_eq!(byte_piece("<0x0A>"), Some(b'\n'));
        assert_eq!(byte_piece("<0x+A>"), None);
        assert_eq!(byte_piece("<0xABC>"), None);
    }

    /// How many tokens in the loop guard first stops the decode (it runs
    /// after every token), or `None` when it never does.
    fn loop_found_at(tokens: &[i64]) -> Option<usize> {
        (1..=tokens.len()).find(|&n| has_repetition_loop(&tokens[..n]))
    }

    #[test]
    fn digit_runs_and_natural_repeats_do_not_trip_the_loop_guard() {
        // Single-digit pieces, as numbers are often spelled.
        let (d0, d1, d5, dash, no) = (100, 101, 105, 110, 200);
        let cases: [&[i64]; 6] = [
            &[d5, d5, d5, d5],                         // 5555
            &[d1, d0, d0, d0, d0],                     // 10000
            &[d5, d5, d5, dash, d5, d5, d5, d5],       // 555-5555
            &[d1, d0, d0, d0, d0, d0, d0, d0],         // 10000000
            &[no, no, no, no],                         // no no no no
            &[no, d5, no, d5, no, d5, no, d5, no, d5], // a 2-token unit 5 times
        ];
        for tokens in cases {
            assert_eq!(loop_found_at(tokens), None, "{tokens:?}");
            let mut kept = tokens.to_vec();
            trim_repetition_tail(&mut kept);
            assert_eq!(kept, tokens, "nothing to trim in {tokens:?}");
        }
    }

    #[test]
    fn true_loops_trip_the_guard_and_keep_one_copy() {
        // One token 8 times in a row.
        let mut t = vec![10, 20];
        t.extend([30; 8]);
        assert_eq!(loop_found_at(&t), Some(t.len()));
        trim_repetition_tail(&mut t);
        assert_eq!(t, vec![10, 20, 30]);

        // A 2-token unit 6 times.
        let mut t = vec![10, 20];
        for _ in 0..6 {
            t.extend([30, 40]);
        }
        assert_eq!(loop_found_at(&t), Some(t.len()));
        trim_repetition_tail(&mut t);
        assert_eq!(t, vec![10, 20, 30, 40]);

        // A 3-token unit 4 times.
        let mut t = vec![1];
        for _ in 0..4 {
            t.extend([2, 3, 4]);
        }
        assert_eq!(loop_found_at(&t), Some(t.len()));
        trim_repetition_tail(&mut t);
        assert_eq!(t, vec![1, 2, 3, 4]);

        // A 6-token unit 4 times.
        let unit = [5, 6, 7, 8, 9, 11];
        let mut t = vec![1, 2];
        for _ in 0..4 {
            t.extend(unit);
        }
        assert_eq!(loop_found_at(&t), Some(t.len()));
        trim_repetition_tail(&mut t);
        let mut want = vec![1, 2];
        want.extend(unit);
        assert_eq!(t, want);
    }

    /// Live parity test against the exported ONNX bundle on disk.
    /// Run with:
    /// `ORTTAAI_COHERE_DIR=<exported cohere_nano_onnx folder> ORTTAAI_COHERE_AUDIO_DIR=<folder with numbers_test.wav and stutter_test.wav> cargo test --features express cohere_live_parity -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn cohere_live_parity() {
        let dir = PathBuf::from(
            std::env::var("ORTTAAI_COHERE_DIR")
                .expect("set ORTTAAI_COHERE_DIR to cohere_nano_onnx folder"),
        );
        let model = CohereModel::load(&dir, 6).expect("load cohere onnx");
        let audio_dir = PathBuf::from(
            std::env::var("ORTTAAI_COHERE_AUDIO_DIR")
                .expect("set ORTTAAI_COHERE_AUDIO_DIR to the folder with the test recordings"),
        );
        for (file, must_contain) in [
            ("numbers_test.wav", "6.08%"),
            ("stutter_test.wav", "$4,250"),
        ] {
            let wav_bytes = std::fs::read(audio_dir.join(file)).expect("read wav");
            // Standard 44-byte PCM16 mono 16kHz WAV header
            let pcm: Vec<f32> = wav_bytes[44..]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                .collect();
            let t0 = std::time::Instant::now();
            let decoded = model.transcribe(&pcm, Some("en")).expect("transcribe");
            let ms = t0.elapsed().as_millis();
            println!(
                "[Rust ORT] {file}: {ms} ms, {} words aligned | {}",
                decoded.tokens.len(),
                decoded.text
            );
            assert!(
                decoded.text.contains(must_contain),
                "expected {must_contain:?} in {:?}",
                decoded.text
            );
            assert!(
                decoded.tokens.len() >= 20,
                "expected aligned word timestamps, got {}",
                decoded.tokens.len()
            );
        }
    }
}
