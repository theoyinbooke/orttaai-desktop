//! Text injection at the cursor (Mac `TextInjectionService`,
//! `SelectionCaptureService`, `KeyEventPoster`).
//!
//! Two layers:
//! - [`TextInjector`] — the OS-specific key sender: type text, send the paste
//!   and copy chords, and report whether the focused field is a password field.
//!   Backends: `enigo` (Windows `SendInput`, X11 XTest), `wtype` (wlroots
//!   Wayland), the XDG RemoteDesktop portal (GNOME/KDE Wayland).
//! - [`InjectionService`] — the portable delivery policy on top: `auto` /
//!   `type` / `paste` modes, clipboard save → paste → restore when
//!   `preserve_clipboard`, the honest fallback that leaves the text on the
//!   clipboard when everything fails, the secure-field guard, and selection
//!   capture for voice edit (copy chord into a saved-and-restored clipboard).
//!
//! Secure-field detection has no reliable Linux equivalent — the trait returns
//! [`SecureFieldStatus::Unknown`] there (see `docs/gaps.md`).

use crate::clipboard::Clipboard;
use crate::error::{CoreError, Result};
use crate::settings::InjectionMode;
use crate::types::{InjectionMethod, InjectionResult, SecureFieldStatus};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub mod edit_watch;

/// Which key chord asks the focused app to paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteChord {
    /// Ctrl+V — every GUI app.
    CtrlV,
    /// Shift+Insert — terminals (where Ctrl+V inserts a literal ^V) and most
    /// GTK/Qt/Win32 edit controls.
    ShiftInsert,
}

pub trait TextInjector: Send + Sync {
    /// Make `text` appear at the cursor via synthesized keystrokes.
    fn type_text(&self, text: &str) -> Result<()>;

    /// Send the paste chord to the focused app.
    fn paste_chord(&self, chord: PasteChord) -> Result<()>;

    /// Send the copy chord (Ctrl+C) to the focused app.
    fn copy_chord(&self) -> Result<()>;

    /// Best-effort secure/password-field check for the focused element.
    fn is_secure_field_focused(&self) -> SecureFieldStatus;

    /// Secure-field check bounded by `limit`. Backends with an asynchronous
    /// accessibility query honor `limit`; others delegate to
    /// [`is_secure_field_focused`](Self::is_secure_field_focused).
    fn is_secure_field_focused_with_limit(&self, _limit: Duration) -> SecureFieldStatus {
        self.is_secure_field_focused()
    }

    /// Start the secure-field check early (when recording starts), so the
    /// answer is ready by the paste. Backends without a slow check ignore it.
    fn prepare_secure_check(&self) {}

    /// Human-readable backend name, for diagnostics.
    fn backend_name(&self) -> &'static str;

    /// How typed text is recorded in history.
    fn typing_method(&self) -> InjectionMethod {
        InjectionMethod::Typed
    }

    /// Type `text` (legacy one-shot API used by the CLI).
    fn inject(&self, text: &str) -> Result<InjectionResult> {
        if text.is_empty() {
            return Ok(InjectionResult::NoTranscript);
        }
        self.type_text(text)?;
        Ok(InjectionResult::Success)
    }
}

impl<T: TextInjector + ?Sized> TextInjector for Box<T> {
    fn type_text(&self, text: &str) -> Result<()> {
        (**self).type_text(text)
    }
    fn paste_chord(&self, chord: PasteChord) -> Result<()> {
        (**self).paste_chord(chord)
    }
    fn copy_chord(&self) -> Result<()> {
        (**self).copy_chord()
    }
    fn is_secure_field_focused(&self) -> SecureFieldStatus {
        (**self).is_secure_field_focused()
    }
    fn is_secure_field_focused_with_limit(&self, limit: Duration) -> SecureFieldStatus {
        (**self).is_secure_field_focused_with_limit(limit)
    }
    fn prepare_secure_check(&self) {
        (**self).prepare_secure_check();
    }
    fn backend_name(&self) -> &'static str {
        (**self).backend_name()
    }
    fn typing_method(&self) -> InjectionMethod {
        (**self).typing_method()
    }
}

// ---- Delivery policy --------------------------------------------------------

/// In `auto` mode, text this long (or multi-line) is pasted instead of typed:
/// pasting is near-instant and keeps line breaks, typing is per-character.
pub const AUTO_PASTE_MIN_CHARS: usize = 40;
/// How long the target app gets to read our clipboard before it's restored.
/// Longer than the Mac's verified 90 ms: without a post-paste verification
/// read, X11/Wayland/Win32 apps that fetch the selection asynchronously need
/// the margin, or they'd paste the restored (old) clipboard.
pub const RESTORE_DELAY_MS: u64 = 250;
/// Settle time between staging the clipboard and sending the chord.
/// On Windows `SetClipboardData` + `CloseClipboard` commits synchronously in
/// win32k kernel memory before returning, so only a brief 5 ms margin is needed;
/// X11/Wayland ownership handoff is asynchronous and keeps 20 ms.
#[cfg(target_os = "windows")]
const CLIPBOARD_SETTLE_MS: u64 = 5;
#[cfg(not(target_os = "windows"))]
const CLIPBOARD_SETTLE_MS: u64 = 20;
/// Maximum time the paste path waits on Windows UI Automation for the optional
/// password-field guard when `strict_secure` is off (default). Warm apps answer
/// in 3-25 ms; capping at 250 ms prevents busy Electron renderers from adding
/// 1.5 s stalls just to fall back to `Unknown` anyway.
#[cfg_attr(
    not(all(feature = "injection", target_os = "windows")),
    allow(dead_code)
)]
const DEFAULT_SECURE_LIMIT: Duration = Duration::from_millis(250);
/// Budget when `strict_secure` is on (where `Unknown` blocks pasting).
#[cfg_attr(
    not(all(feature = "injection", target_os = "windows")),
    allow(dead_code)
)]
const STRICT_SECURE_LIMIT: Duration = Duration::from_millis(1500);
/// Pause before the copy chord so the user's fingers are off the edit
/// shortcut's modifiers (a held Shift would turn Ctrl+C into Ctrl+Shift+C).
pub const SELECTION_SETTLE_MS: u64 = 120;
/// Bounded wait for a copy to land (Mac `copyPollAttempts` × `copyPollInterval`).
pub const COPY_POLL_ATTEMPTS: u32 = 6;
pub const COPY_POLL_INTERVAL_MS: u64 = 50;

/// How text reaches the focused app.
#[derive(Debug, Clone)]
pub struct InjectionConfig {
    pub mode: InjectionMode,
    pub preserve_clipboard: bool,
    /// Treat an unverifiable field (`Unknown`) as secure.
    pub strict_secure: bool,
}

impl Default for InjectionConfig {
    fn default() -> Self {
        Self {
            mode: InjectionMode::Auto,
            preserve_clipboard: true,
            strict_secure: false,
        }
    }
}

/// What one delivery did.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub result: InjectionResult,
    pub method: InjectionMethod,
    /// Why delivery failed, when it did.
    pub error: Option<String>,
    pub ms: i64,
}

/// Result of reading the focused app's selection (Mac `SelectionCaptureResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionCapture {
    Captured(String),
    NoSelection,
    /// The focused element is a password field. Its contents are never read.
    BlockedSecureField,
}

/// Terminal-like apps get Shift+Insert, where Ctrl+V means "literal next".
pub fn paste_chord_for(app: Option<&str>) -> PasteChord {
    const TERMINALS: &[&str] = &[
        "term",
        "konsole",
        "alacritty",
        "kitty",
        "wezterm",
        "foot",
        "tilix",
        "terminator",
        "guake",
        "yakuake",
        "tilda",
        "ghostty",
        "cmd",
        "powershell",
        "pwsh",
        "conhost",
        "windowsterminal",
        "mintty",
        "putty",
        "warp",
    ];
    match app {
        Some(a) => {
            let a = a.to_ascii_lowercase();
            if TERMINALS.iter().any(|t| a.contains(t)) {
                PasteChord::ShiftInsert
            } else {
                PasteChord::CtrlV
            }
        }
        None => PasteChord::CtrlV,
    }
}

/// Whether `auto` mode pastes `text`.
pub fn auto_pastes(text: &str) -> bool {
    text.contains('\n') || text.chars().count() >= AUTO_PASTE_MIN_CHARS
}

/// A clipboard restore a paste left for after the target app has read the
/// pasted text. Its own thread runs it when it's due, unless the next use of
/// the clipboard runs it first ([`InjectionService::flush_restore`]): the
/// clipboard keeps a single saved copy, so saving again before it ran would
/// save our pasted text over what the user had.
struct PendingRestore {
    /// The paste that left it, so an older paste's thread leaves it alone.
    gen: u64,
    due: Instant,
    preserve: bool,
    /// Clipboard sequence token right after staging the transcript, so the
    /// deferred restore skips if the user copied something else meanwhile.
    staged_token: Option<u64>,
    /// The PRIMARY selection a Shift+Insert paste replaced.
    primary: Option<Option<String>>,
}

impl PendingRestore {
    fn run(&self, clipboard: &dyn Clipboard) {
        if self.preserve {
            match clipboard.restore_if_unchanged(self.staged_token) {
                Ok(true) => {}
                Ok(false) => {
                    tracing::debug!("clipboard changed after paste; keeping newer contents");
                }
                Err(e) => tracing::warn!("couldn't restore the clipboard: {e}"),
            }
        }
        if let Some(held) = &self.primary {
            if let Err(e) = clipboard.set_primary(held.as_deref()) {
                tracing::warn!("couldn't restore the selection: {e}");
            }
        }
    }
}

/// Portable delivery policy over a key sender and a clipboard.
pub struct InjectionService {
    injector: Box<dyn TextInjector>,
    clipboard: std::sync::Arc<dyn Clipboard>,
    config: InjectionConfig,
    /// Test seam: real sleeps by default.
    sleep: Box<dyn Fn(Duration) + Send + Sync>,
    /// Restore the saved clipboard asynchronously after `RESTORE_DELAY_MS` so
    /// dictation returns to Idle immediately after Ctrl+V lands.
    restore_async: bool,
    /// Monotonic paste generation, telling a restore thread whether the
    /// pending restore is still its own.
    paste_gen: AtomicU64,
    /// The restore the last paste left, until it has run (or was cancelled).
    pending_restore: Arc<Mutex<Option<PendingRestore>>>,
}

impl InjectionService {
    pub fn new(injector: Box<dyn TextInjector>, clipboard: Box<dyn Clipboard>) -> Self {
        Self {
            injector,
            clipboard: std::sync::Arc::from(clipboard),
            config: InjectionConfig::default(),
            sleep: Box::new(std::thread::sleep),
            restore_async: true,
            paste_gen: AtomicU64::new(0),
            pending_restore: Arc::default(),
        }
    }

    /// Replace the sleep function (tests skip real waits and run restore synchronously).
    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.sleep = Box::new(sleep);
        self.restore_async = false;
        self
    }

    pub fn config(&self) -> &InjectionConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: InjectionConfig) {
        self.config = config;
    }

    pub fn backend_name(&self) -> &'static str {
        self.injector.backend_name()
    }

    pub fn secure_status(&self) -> SecureFieldStatus {
        let limit = if self.config.strict_secure {
            STRICT_SECURE_LIMIT
        } else {
            DEFAULT_SECURE_LIMIT
        };
        self.injector.is_secure_field_focused_with_limit(limit)
    }

    /// Start the clipboard snapshot and secure-field check while the speaker is
    /// still talking, so neither stalls paste time.
    pub fn prepare(&self) {
        self.prepare_clipboard();
        self.injector.prepare_secure_check();
    }

    /// Prefetch only the clipboard snapshot (used when another background task,
    /// such as selection peek, is already querying accessibility on the same
    /// focused window).
    pub fn prepare_clipboard_only(&self) {
        self.prepare_clipboard();
    }

    fn prepare_clipboard(&self) {
        if !self.config.preserve_clipboard {
            return;
        }
        let pending_due = self.lock_pending_restore().as_ref().map(|r| (r.gen, r.due));
        let Some((gen, due)) = pending_due else {
            self.clipboard.prepare_snapshot();
            return;
        };
        // A previous paste's restore hasn't landed yet: wait until it finishes
        // so we snapshot the user's restored clipboard, not our prior paste.
        let clipboard = Arc::clone(&self.clipboard);
        let pending = Arc::clone(&self.pending_restore);
        let _ = std::thread::Builder::new()
            .name("orttaai-clip-prep-wait".into())
            .spawn(move || {
                let wait = due.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                }
                {
                    let mut guard = pending.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.as_ref().is_some_and(|r| r.gen == gen) {
                        if let Some(restore) = guard.take() {
                            restore.run(&*clipboard);
                        }
                    }
                }
                clipboard.prepare_snapshot();
            });
    }

    /// Whether `status` refuses injection under the current secure-field policy.
    pub fn is_secure_blocked_status(&self, status: SecureFieldStatus) -> bool {
        match status {
            SecureFieldStatus::Secure => true,
            SecureFieldStatus::Unknown => self.config.strict_secure,
            SecureFieldStatus::NotSecure => false,
        }
    }

    /// Whether the secure-field policy refuses the focused field.
    pub fn secure_blocked(&self) -> bool {
        self.is_secure_blocked_status(self.secure_status())
    }

    /// Put `text` on the clipboard and leave it there (manual-paste recovery).
    /// A restore an earlier paste left pending is dropped, so it can't replace
    /// the text.
    pub fn leave_on_clipboard(&self, text: &str) -> bool {
        self.lock_pending_restore().take();
        self.clipboard.set_text(text).is_ok()
    }

    fn lock_pending_restore(&self) -> MutexGuard<'_, Option<PendingRestore>> {
        self.pending_restore
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Run the restore an earlier paste left pending now, before the clipboard
    /// is saved or staged again. It first waits out the rest of that restore's
    /// delay, so the app that paste went to still reads the pasted text. The
    /// lock is held throughout, so a restore thread can't run it as well.
    fn flush_restore(&self) {
        let mut pending = self.lock_pending_restore();
        if let Some(restore) = pending.take() {
            let wait = restore.due.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                (self.sleep)(wait);
            }
            restore.run(&*self.clipboard);
        }
    }

    /// Deliver `text` to the focused app (whose name, when known, picks the
    /// paste chord). Checks the secure-field policy once before touching the
    /// clipboard. On total failure the text is left on the clipboard so it can
    /// be pasted by hand.
    pub fn deliver(&self, text: &str, app: Option<&str>) -> Delivery {
        self.deliver_with_status(text, app).0
    }

    /// Like [`deliver`](Self::deliver), also returning the single
    /// [`SecureFieldStatus`] observation so the coordinator never has to query
    /// UI Automation twice for the same dictation.
    pub fn deliver_with_status(
        &self,
        text: &str,
        app: Option<&str>,
    ) -> (Delivery, SecureFieldStatus) {
        let started = Instant::now();
        let done = |result, method, error: Option<String>, secure: SecureFieldStatus| {
            (
                Delivery {
                    result,
                    method,
                    error,
                    ms: started.elapsed().as_millis() as i64,
                },
                secure,
            )
        };
        if text.is_empty() {
            return done(
                InjectionResult::NoTranscript,
                InjectionMethod::Failed,
                None,
                SecureFieldStatus::NotSecure,
            );
        }
        let secure_start = Instant::now();
        let secure = self.secure_status();
        let secure_ms = secure_start.elapsed().as_millis() as i64;
        if self.is_secure_blocked_status(secure) {
            return done(
                InjectionResult::BlockedSecureField,
                InjectionMethod::Blocked,
                None,
                secure,
            );
        }
        let paste = match self.config.mode {
            InjectionMode::Paste => true,
            InjectionMode::Type => false,
            InjectionMode::Auto => auto_pastes(text),
        };
        let error = if paste {
            match self.paste(text, paste_chord_for(app), app, secure_ms) {
                Ok(()) => {
                    return done(
                        InjectionResult::Success,
                        InjectionMethod::Paste,
                        None,
                        secure,
                    )
                }
                Err(paste_err) => {
                    tracing::warn!("paste failed ({paste_err}); typing instead");
                    match self.injector.type_text(text) {
                        Ok(()) => {
                            return done(
                                InjectionResult::Success,
                                self.injector.typing_method(),
                                None,
                                secure,
                            )
                        }
                        Err(e) => e.to_string(),
                    }
                }
            }
        } else {
            match self.injector.type_text(text) {
                Ok(()) => {
                    return done(
                        InjectionResult::Success,
                        self.injector.typing_method(),
                        None,
                        secure,
                    )
                }
                Err(e) => e.to_string(),
            }
        };
        let method = if self.leave_on_clipboard(text) {
            InjectionMethod::Clipboard
        } else {
            InjectionMethod::Failed
        };
        done(InjectionResult::Failed, method, Some(error), secure)
    }

    fn paste(
        &self,
        text: &str,
        chord: PasteChord,
        app: Option<&str>,
        secure_ms: i64,
    ) -> Result<()> {
        let t0 = Instant::now();
        // An earlier paste's restore goes first: saving now would save that
        // paste's text over what the user had.
        self.flush_restore();
        let flush_ms = t0.elapsed().as_millis() as i64;
        let gen = self.paste_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let preserve = self.config.preserve_clipboard;
        let t_save = Instant::now();
        if preserve {
            if let Err(e) = self.clipboard.save() {
                tracing::warn!("couldn't save the clipboard before pasting: {e}");
            }
        }
        let save_ms = t_save.elapsed().as_millis() as i64;
        let t_stage = Instant::now();
        if preserve {
            self.clipboard.set_text_transient(text)?;
        } else {
            self.clipboard.set_text(text)?;
        }
        let staged_token = preserve.then(|| self.clipboard.change_token()).flatten();
        // Shift+Insert pastes the PRIMARY selection, not the clipboard, in xterm
        // and others: without this they'd paste whatever was last highlighted.
        let primary = (chord == PasteChord::ShiftInsert).then(|| {
            let held = self.clipboard.get_primary().unwrap_or(None);
            if let Err(e) = self.clipboard.set_primary(Some(text)) {
                tracing::warn!("couldn't stage the selection: {e}");
            }
            held
        });
        let stage_ms = t_stage.elapsed().as_millis() as i64;
        (self.sleep)(Duration::from_millis(CLIPBOARD_SETTLE_MS));
        let t_chord = Instant::now();
        if let Err(e) = self.injector.paste_chord(chord) {
            if preserve {
                let _ = self.clipboard.restore();
            }
            if let Some(held) = &primary {
                let _ = self.clipboard.set_primary(held.as_deref());
            }
            return Err(e);
        }
        let chord_ms = t_chord.elapsed().as_millis() as i64;
        if preserve || primary.is_some() {
            let delay = Duration::from_millis(RESTORE_DELAY_MS);
            let restore = PendingRestore {
                gen,
                due: Instant::now() + delay,
                preserve,
                staged_token,
                primary,
            };
            if self.restore_async {
                // Left pending, so a paste or selection capture that comes
                // before the thread wakes runs it first.
                *self.lock_pending_restore() = Some(restore);
                let clipboard = Arc::clone(&self.clipboard);
                let pending = Arc::clone(&self.pending_restore);
                let _ = std::thread::Builder::new()
                    .name("orttaai-clipboard-restore".into())
                    .spawn(move || {
                        std::thread::sleep(delay);
                        let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
                        if pending.as_ref().is_some_and(|r| r.gen == gen) {
                            if let Some(restore) = pending.take() {
                                restore.run(&*clipboard);
                            }
                        }
                    });
            } else {
                (self.sleep)(delay);
                restore.run(&*self.clipboard);
            }
        }
        let total_ms = secure_ms + t0.elapsed().as_millis() as i64;
        if total_ms >= 80 {
            tracing::info!(
                "paste into {}: secure={}ms flush={}ms save={}ms stage={}ms chord={}ms total={}ms",
                app.unwrap_or("?"),
                secure_ms,
                flush_ms,
                save_ms,
                stage_ms,
                chord_ms,
                total_ms
            );
        } else {
            tracing::debug!(
                "paste into {}: secure={}ms flush={}ms save={}ms stage={}ms chord={}ms total={}ms",
                app.unwrap_or("?"),
                secure_ms,
                flush_ms,
                save_ms,
                stage_ms,
                chord_ms,
                total_ms
            );
        }
        Ok(())
    }

    /// Read the focused app's selection for a voice edit: secure-field guard
    /// first (a password's contents must never reach a model), then the copy
    /// chord into a saved-and-restored clipboard. The clipboard is staged with a
    /// unique sentinel so a copy that lands is detectable even when the
    /// selection equals what was already on the clipboard.
    pub fn capture_selection(&self) -> SelectionCapture {
        if self.secure_blocked() {
            return SelectionCapture::BlockedSecureField;
        }
        (self.sleep)(Duration::from_millis(SELECTION_SETTLE_MS));
        // A paste's pending restore runs first: saving now would save the
        // pasted text over the user's clipboard, and the restore would land
        // mid-capture, where its text would read as the selection.
        self.flush_restore();
        let _ = self.clipboard.save();
        let sentinel = format!(
            "\u{2063}orttaai-selection-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        if self.clipboard.set_text(&sentinel).is_err() {
            return SelectionCapture::NoSelection;
        }
        let mut copied: Option<String> = None;
        let mut whole_line = false;
        if self.injector.copy_chord().is_ok() {
            for _ in 0..COPY_POLL_ATTEMPTS {
                (self.sleep)(Duration::from_millis(COPY_POLL_INTERVAL_MS));
                match self.clipboard.get_text() {
                    Ok(Some(t)) if t != sentinel => {
                        // VS Code and its forks copy the whole line when
                        // nothing is selected; that line is not a selection.
                        whole_line = self.clipboard.copied_from_empty_selection();
                        copied = Some(t);
                        break;
                    }
                    _ => {}
                }
            }
        }
        let _ = self.clipboard.restore();
        if whole_line {
            tracing::info!("no selection: the editor copied the current line");
            return SelectionCapture::NoSelection;
        }
        match copied {
            Some(t) if !t.trim().is_empty() => SelectionCapture::Captured(t),
            _ => SelectionCapture::NoSelection,
        }
    }
}

// ---- Mock -------------------------------------------------------------------

/// Shared, cloneable record of what a [`MockTextInjector`] delivered — lets a
/// test inspect injected text after handing ownership to the coordinator.
#[derive(Clone, Default)]
pub struct InjectionLog(Arc<Mutex<Vec<String>>>);

impl InjectionLog {
    pub fn last(&self) -> Option<String> {
        self.0.lock().unwrap().last().cloned()
    }

    pub fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// Records delivered text instead of touching the OS. `paste_chord` "pastes"
/// whatever is on the attached clipboard; `copy_chord` copies the scripted
/// selection onto it. Used by tests and `demo`.
pub struct MockTextInjector {
    log: InjectionLog,
    chords: Arc<Mutex<Vec<String>>>,
    secure: SecureFieldStatus,
    secure_checks: Arc<std::sync::atomic::AtomicUsize>,
    fail: bool,
    fail_paste: bool,
    clipboard: Option<Arc<dyn Clipboard>>,
    selection: Arc<Mutex<Option<String>>>,
}

impl MockTextInjector {
    pub fn new() -> Self {
        Self {
            log: InjectionLog::default(),
            chords: Arc::default(),
            secure: SecureFieldStatus::NotSecure,
            secure_checks: Arc::default(),
            fail: false,
            fail_paste: false,
            clipboard: None,
            selection: Arc::default(),
        }
    }

    /// Number of times `is_secure_field_focused*` was queried.
    pub fn secure_checks(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.secure_checks)
    }

    /// Simulate a focused secure field (so injection is blocked).
    pub fn secure() -> Self {
        Self {
            secure: SecureFieldStatus::Secure,
            ..Self::new()
        }
    }

    /// Simulate an unverifiable field (the honest Linux/Wayland answer) so the
    /// `strict_secure` policy can be exercised.
    pub fn unknown() -> Self {
        Self {
            secure: SecureFieldStatus::Unknown,
            ..Self::new()
        }
    }

    /// Simulate key injection that fails entirely (e.g. no virtual keyboard).
    pub fn failing() -> Self {
        Self {
            fail: true,
            fail_paste: true,
            ..Self::new()
        }
    }

    /// Only the paste chord fails.
    pub fn failing_paste(mut self) -> Self {
        self.fail_paste = true;
        self
    }

    /// Attach the clipboard that paste reads from and copy writes to.
    pub fn with_clipboard(mut self, clipboard: Arc<dyn Clipboard>) -> Self {
        self.clipboard = Some(clipboard);
        self
    }

    /// The text currently "selected" in the focused app.
    pub fn with_selection(self, text: &str) -> Self {
        *self.selection.lock().unwrap() = Some(text.to_string());
        self
    }

    /// A handle to inspect what was delivered.
    pub fn log(&self) -> InjectionLog {
        self.log.clone()
    }

    /// Chords sent, e.g. `["copy", "paste:ctrl+v"]`.
    pub fn chords(&self) -> Arc<Mutex<Vec<String>>> {
        self.chords.clone()
    }
}

impl Default for MockTextInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl TextInjector for MockTextInjector {
    fn type_text(&self, text: &str) -> Result<()> {
        if self.fail {
            return Err(CoreError::Injection("mock injection failure".to_string()));
        }
        self.log.0.lock().unwrap().push(text.to_string());
        Ok(())
    }

    fn paste_chord(&self, chord: PasteChord) -> Result<()> {
        self.chords.lock().unwrap().push(match chord {
            PasteChord::CtrlV => "paste:ctrl+v".into(),
            PasteChord::ShiftInsert => "paste:shift+insert".into(),
        });
        if self.fail_paste {
            return Err(CoreError::Injection("mock paste failure".to_string()));
        }
        let pasted = self
            .clipboard
            .as_ref()
            .and_then(|c| c.get_text().ok().flatten())
            .ok_or_else(|| CoreError::Injection("nothing to paste".into()))?;
        self.log.0.lock().unwrap().push(pasted);
        Ok(())
    }

    fn copy_chord(&self) -> Result<()> {
        self.chords.lock().unwrap().push("copy".into());
        if self.fail {
            return Err(CoreError::Injection("mock copy failure".to_string()));
        }
        if let (Some(c), Some(sel)) = (&self.clipboard, self.selection.lock().unwrap().clone()) {
            c.set_text(&sel)?;
        }
        Ok(())
    }

    fn is_secure_field_focused(&self) -> SecureFieldStatus {
        self.secure_checks.fetch_add(1, Ordering::SeqCst);
        self.secure
    }

    fn backend_name(&self) -> &'static str {
        "mock"
    }
}

// ---- Real backend -----------------------------------------------------------

/// The real, OS-selected key sender.
///
/// With the `injection` feature it types via `enigo` (Windows `SendInput`,
/// macOS `CGEvent`, Linux X11) and uses `wtype` on Linux/Wayland, or the
/// RemoteDesktop portal when it was granted (`portal` feature). Without the
/// feature it returns [`CoreError::NotImplemented`] so behaviour stays honest.
pub struct SystemTextInjector {
    #[cfg(all(feature = "injection", target_os = "linux"))]
    wayland: bool,
    #[cfg(all(feature = "portal", target_os = "linux"))]
    portal: Option<portal::WaylandPortalInjector>,
}

impl SystemTextInjector {
    pub fn new() -> Self {
        Self {
            #[cfg(all(feature = "injection", target_os = "linux"))]
            wayland: is_wayland_session(),
            #[cfg(all(feature = "portal", target_os = "linux"))]
            portal: init_portal(),
        }
    }

    /// Whether typing goes through the RemoteDesktop portal.
    pub fn uses_portal(&self) -> bool {
        #[cfg(all(feature = "portal", target_os = "linux"))]
        {
            self.portal.is_some()
        }
        #[cfg(not(all(feature = "portal", target_os = "linux")))]
        {
            false
        }
    }
}

/// On Wayland, try to open a RemoteDesktop portal session (shows the permission
/// dialog the first time). `None` if unavailable or denied → `wtype`/clipboard.
#[cfg(all(feature = "portal", target_os = "linux"))]
fn init_portal() -> Option<portal::WaylandPortalInjector> {
    if !is_wayland_session() {
        return None;
    }
    match portal::WaylandPortalInjector::new() {
        Ok(p) if p.is_ready() => {
            tracing::info!("Wayland injection via the RemoteDesktop portal");
            Some(p)
        }
        Ok(_) => {
            tracing::warn!("RemoteDesktop portal not granted; falling back to wtype");
            None
        }
        Err(e) => {
            tracing::warn!("RemoteDesktop portal unavailable: {e}");
            None
        }
    }
}

impl Default for SystemTextInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl TextInjector for SystemTextInjector {
    fn type_text(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.send(Keys::Text(text))
    }

    fn paste_chord(&self, chord: PasteChord) -> Result<()> {
        self.send(Keys::Paste(chord))
    }

    fn copy_chord(&self) -> Result<()> {
        self.send(Keys::Copy)
    }

    fn is_secure_field_focused(&self) -> SecureFieldStatus {
        detect_secure_field(DEFAULT_SECURE_LIMIT)
    }

    fn is_secure_field_focused_with_limit(&self, limit: Duration) -> SecureFieldStatus {
        detect_secure_field(limit)
    }

    fn prepare_secure_check(&self) {
        #[cfg(all(feature = "injection", target_os = "windows"))]
        secure_windows::prime();
    }

    fn typing_method(&self) -> InjectionMethod {
        if self.uses_portal() {
            InjectionMethod::Portal
        } else {
            InjectionMethod::Typed
        }
    }

    #[allow(clippy::needless_return)]
    fn backend_name(&self) -> &'static str {
        #[cfg(not(feature = "injection"))]
        return "system (stub — build with --features injection)";
        #[cfg(all(feature = "injection", target_os = "windows"))]
        return "enigo/SendInput";
        #[cfg(all(feature = "injection", target_os = "macos"))]
        return "enigo/CGEvent";
        #[cfg(all(feature = "injection", target_os = "linux"))]
        return if self.uses_portal() {
            "RemoteDesktop portal (Wayland)"
        } else if self.wayland {
            "wtype (Wayland)"
        } else {
            "enigo (X11)"
        };
        #[cfg(all(
            feature = "injection",
            not(any(target_os = "windows", target_os = "macos", target_os = "linux"))
        ))]
        return "enigo";
    }
}

/// One key-sending request.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "injection"), allow(dead_code))]
enum Keys<'a> {
    Text(&'a str),
    Paste(PasteChord),
    Copy,
}

#[cfg(feature = "injection")]
impl SystemTextInjector {
    fn send(&self, keys: Keys<'_>) -> Result<()> {
        #[cfg(all(feature = "portal", target_os = "linux"))]
        if let Some(portal) = &self.portal {
            return match keys {
                Keys::Text(t) => portal.type_text(t),
                Keys::Paste(PasteChord::CtrlV) => portal.chord(&[portal::CONTROL_L], portal::KEY_V),
                Keys::Paste(PasteChord::ShiftInsert) => {
                    portal.chord(&[portal::SHIFT_L], portal::INSERT)
                }
                Keys::Copy => portal.chord(&[portal::CONTROL_L], portal::KEY_C),
            };
        }
        #[cfg(target_os = "linux")]
        if self.wayland {
            return wtype(keys);
        }
        #[cfg(target_os = "windows")]
        if !matches!(keys, Keys::Text(_)) {
            return send_chord_windows(keys);
        }
        enigo_send(keys)
    }
}

#[cfg(not(feature = "injection"))]
impl SystemTextInjector {
    fn send(&self, _keys: Keys<'_>) -> Result<()> {
        Err(CoreError::NotImplemented(
            "system text injection — rebuild with --features injection",
        ))
    }
}

/// Sends a Ctrl+V / Shift+Insert / Ctrl+C chord on Windows in ONE atomic
/// `SendInput` batch, releasing only modifiers that are actually held down
/// (checked via `GetAsyncKeyState`) instead of instantiating `enigo` and
/// firing six separate `SendInput` calls.
#[cfg(all(feature = "injection", target_os = "windows"))]
fn send_chord_windows(keys: Keys<'_>) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_C, VK_CONTROL, VK_INSERT,
        VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
        VK_RWIN, VK_SHIFT, VK_V,
    };

    let key_input = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let (modifier, key, key_ext): (VIRTUAL_KEY, VIRTUAL_KEY, KEYBD_EVENT_FLAGS) = match keys {
        Keys::Paste(PasteChord::ShiftInsert) => (VK_SHIFT, VK_INSERT, KEYEVENTF_EXTENDEDKEY),
        Keys::Paste(PasteChord::CtrlV) => (VK_CONTROL, VK_V, 0),
        Keys::Copy => (VK_CONTROL, VK_C, 0),
        Keys::Text(_) => unreachable!("handled by enigo_send"),
    };

    let mut events: Vec<INPUT> = Vec::with_capacity(14);
    // Only release modifiers that are actually pressed (e.g. a held hotkey
    // modifier that would turn Ctrl+V into Ctrl+Shift+V).
    let held_candidates: &[(VIRTUAL_KEY, KEYBD_EVENT_FLAGS)] = &[
        (VK_LSHIFT, 0),
        (VK_RSHIFT, 0),
        (VK_SHIFT, 0),
        (VK_LMENU, 0),
        (VK_RMENU, KEYEVENTF_EXTENDEDKEY),
        (VK_MENU, 0),
        (VK_LWIN, KEYEVENTF_EXTENDEDKEY),
        (VK_RWIN, KEYEVENTF_EXTENDEDKEY),
        (VK_LCONTROL, 0),
        (VK_RCONTROL, KEYEVENTF_EXTENDEDKEY),
        (VK_CONTROL, 0),
    ];
    for &(vk, ext) in held_candidates {
        // SAFETY: `GetAsyncKeyState` takes a virtual key code and has no pointer args.
        if unsafe { GetAsyncKeyState(vk as i32) } < 0 {
            events.push(key_input(vk, KEYEVENTF_KEYUP | ext));
        }
    }

    events.push(key_input(modifier, 0));
    events.push(key_input(key, key_ext));
    events.push(key_input(key, key_ext | KEYEVENTF_KEYUP));
    events.push(key_input(modifier, KEYEVENTF_KEYUP));

    // SAFETY: `events` is a contiguous initialized array of `INPUT` structs.
    let sent = unsafe {
        SendInput(
            events.len() as u32,
            events.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent as usize != events.len() {
        return Err(CoreError::Injection(format!(
            "SendInput delivered {sent} of {} key events",
            events.len()
        )));
    }
    Ok(())
}

#[cfg(feature = "injection")]
fn enigo_send(keys: Keys<'_>) -> Result<()> {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};
    let mut enigo = Enigo::new(&Settings::default())
        .map_err(|e| CoreError::Injection(format!("enigo init: {e}")))?;
    let err = |e: enigo::InputError| CoreError::Injection(format!("send keys: {e}"));
    match keys {
        Keys::Text(t) => enigo.text(t).map_err(err),
        Keys::Paste(_) | Keys::Copy => {
            // The user may still be holding the hotkey's modifiers; release the
            // ones that would turn Ctrl+C into Ctrl+Shift+C (devtools in a
            // browser) before sending the chord.
            for m in [Key::Shift, Key::Alt, Key::Meta] {
                let _ = enigo.key(m, Direction::Release);
            }
            let (modifier, key) = match keys {
                Keys::Paste(PasteChord::ShiftInsert) => (Key::Shift, insert_key()),
                Keys::Paste(PasteChord::CtrlV) => (Key::Control, letter_key('v')),
                _ => (Key::Control, letter_key('c')),
            };
            enigo.key(modifier, Direction::Press).map_err(err)?;
            let clicked = enigo.key(key, Direction::Click).map_err(err);
            enigo.key(modifier, Direction::Release).map_err(err)?;
            clicked
        }
    }
}

#[cfg(all(feature = "injection", target_os = "windows"))]
fn letter_key(c: char) -> enigo::Key {
    // Windows shortcuts need virtual-key codes, not Unicode input.
    match c {
        'v' => enigo::Key::V,
        _ => enigo::Key::C,
    }
}

#[cfg(all(feature = "injection", not(target_os = "windows")))]
fn letter_key(c: char) -> enigo::Key {
    enigo::Key::Unicode(c)
}

#[cfg(all(feature = "injection", any(target_os = "windows", target_os = "linux")))]
fn insert_key() -> enigo::Key {
    enigo::Key::Insert
}

#[cfg(all(
    feature = "injection",
    not(any(target_os = "windows", target_os = "linux"))
))]
fn insert_key() -> enigo::Key {
    // macOS has no Insert key; Shift+Insert is never chosen there in practice.
    enigo::Key::Unicode('v')
}

#[cfg(all(feature = "injection", target_os = "linux"))]
fn wtype(keys: Keys<'_>) -> Result<()> {
    let args: Vec<&str> = match keys {
        Keys::Text(t) => vec!["--", t],
        Keys::Paste(PasteChord::CtrlV) => vec!["-M", "ctrl", "v", "-m", "ctrl"],
        Keys::Paste(PasteChord::ShiftInsert) => vec!["-M", "shift", "-k", "Insert", "-m", "shift"],
        Keys::Copy => vec!["-M", "ctrl", "c", "-m", "ctrl"],
    };
    match std::process::Command::new("wtype").args(&args).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(CoreError::Injection(format!("wtype exited with {status}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(CoreError::Injection(
            "Wayland typing needs the `wtype` tool, which isn't installed. \
             Install it with `sudo apt install wtype` (Debian/Ubuntu) or \
             `sudo dnf install wtype` (Fedora), then try again."
                .to_string(),
        )),
        Err(e) => Err(CoreError::Injection(format!("failed to run wtype: {e}"))),
    }
}

/// Whether the `wtype` binary is available on `PATH` (used for first-run checks).
pub fn wtype_available() -> bool {
    crate::clipboard::on_path("wtype")
}

/// Whether this is a Wayland session (Linux).
pub fn is_wayland_session() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var("XDG_SESSION_TYPE")
                .map(|s| s.eq_ignore_ascii_case("wayland"))
                .unwrap_or(false))
}

#[cfg(all(feature = "portal", target_os = "linux"))]
mod portal;

// ---- Secure-field detection -------------------------------------------------

/// Best-effort check of whether keyboard focus is in a password/secure field.
///
/// - **Windows**: UI Automation's `IsPassword` on the focused element — reliable.
/// - **Linux/Wayland & others**: no reliable per-field API exists, so this is
///   `Unknown` (honest). The `strict_secure` policy decides whether `Unknown`
///   blocks injection.
#[cfg(all(feature = "injection", target_os = "windows"))]
fn detect_secure_field(limit: Duration) -> SecureFieldStatus {
    secure_windows::focused_field_status(limit)
}

#[cfg(not(all(feature = "injection", target_os = "windows")))]
fn detect_secure_field(_limit: Duration) -> SecureFieldStatus {
    SecureFieldStatus::Unknown
}

/// Windows secure-field detection via fast Win32 `ES_PASSWORD` + a single
/// persistent UI Automation COM worker thread. Every step fails safe to
/// `Unknown`.
///
/// Asking an Electron or Chromium app (Claude, VS Code, Teams, browsers) for
/// its focused element makes it build its accessibility tree first, which
/// took 5-7 s on the owner's i5-1240P, and Chromium drops the tree again
/// after a while without such questions. So `prime()` kicks off the query
/// when recording starts while the speaker talks, and at paste time:
/// 1. Native Win32 `Edit` / `RichEdit` controls with `ES_PASSWORD` are caught
///    immediately in < 0.1 ms without touching COM or UIA.
/// 2. If `prime()` is still in flight for the exact same `(foreground, focus)`
///    window, paste awaits that existing query instead of firing a second
///    competing RPC behind it.
/// 3. All UIA calls reuse one persistent MTA COM thread + `IUIAutomation`
///    instance configured with tight `IUIAutomation2` connection/transaction
///    timeouts, eliminating per-paste thread + `CoCreateInstance` overhead and
///    leaked hung COM threads.
#[cfg(all(feature = "injection", target_os = "windows"))]
mod secure_windows {
    use crate::types::SecureFieldStatus;
    use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows::core::Interface;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, IUIAutomation2};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW,
        GetWindowThreadProcessId, ES_PASSWORD, GUITHREADINFO, GWL_STYLE,
    };

    /// Bounded COM/UIA timeouts so a wedged app doesn't hold the worker for
    /// UI Automation's default 20 s.
    const UIA_CONNECTION_TIMEOUT_MS: u32 = 250;
    const UIA_TRANSACTION_TIMEOUT_MS: u32 = 500;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct FocusKey {
        foreground: usize,
        focus: usize,
    }

    struct InFlightPrime {
        key: FocusKey,
        state: Arc<(Mutex<Option<SecureFieldStatus>>, Condvar)>,
    }

    struct Job {
        deadline: Instant,
        reply: Option<mpsc::Sender<SecureFieldStatus>>,
        prime_state: Option<Arc<(Mutex<Option<SecureFieldStatus>>, Condvar)>>,
    }

    static WORKER: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    static IN_FLIGHT_PRIME: Mutex<Option<InFlightPrime>> = Mutex::new(None);

    fn worker() -> Option<&'static mpsc::Sender<Job>> {
        WORKER
            .get_or_init(|| {
                let (tx, rx) = mpsc::channel::<Job>();
                std::thread::Builder::new()
                    .name("orttaai-secure-uia".into())
                    .spawn(move || run_worker(rx))
                    .ok()?;
                Some(tx)
            })
            .as_ref()
    }

    fn run_worker(rx: mpsc::Receiver<Job>) {
        // SAFETY: initialize MTA COM once for this long-lived worker thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut automation = unsafe { create_automation() }.ok();
        while let Ok(job) = rx.recv() {
            // Skip requests whose caller already timed out so backlogged RPCs
            // never stall subsequent dictations.
            if Instant::now() >= job.deadline {
                finish_job(job, SecureFieldStatus::Unknown);
                continue;
            }
            if automation.is_none() {
                automation = unsafe { create_automation() }.ok();
            }
            let status = match &automation {
                Some(uia) => match unsafe { query_with(uia) } {
                    Ok(true) => SecureFieldStatus::Secure,
                    Ok(false) => SecureFieldStatus::NotSecure,
                    Err(_) => {
                        // Drop cached COM proxy on error so the next call gets
                        // a fresh instance if UIA restarted.
                        automation = None;
                        SecureFieldStatus::Unknown
                    }
                },
                None => SecureFieldStatus::Unknown,
            };
            finish_job(job, status);
        }
    }

    fn finish_job(job: Job, status: SecureFieldStatus) {
        if let Some(reply) = job.reply {
            let _ = reply.send(status);
        }
        if let Some(state) = job.prime_state {
            if let Ok(mut guard) = state.0.lock() {
                *guard = Some(status);
            }
            state.1.notify_all();
        }
    }

    unsafe fn create_automation() -> windows::core::Result<IUIAutomation> {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        if let Ok(bounded) = automation.cast::<IUIAutomation2>() {
            let _ = bounded.SetConnectionTimeout(UIA_CONNECTION_TIMEOUT_MS);
            let _ = bounded.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS);
        }
        Ok(automation)
    }

    unsafe fn query_with(automation: &IUIAutomation) -> windows::core::Result<bool> {
        let focused = automation.GetFocusedElement()?;
        Ok(focused.CurrentIsPassword()?.as_bool())
    }

    /// Current `(foreground HWND, focused child HWND)` + fast-path check for
    /// native Win32 `ES_PASSWORD` edit controls (< 0.1 ms, no COM/UIA).
    fn inspect_win32_focus() -> (Option<FocusKey>, Option<SecureFieldStatus>) {
        // SAFETY: Win32 user32 calls with stack-allocated buffers.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return (None, None);
            }
            let thread_id = GetWindowThreadProcessId(fg, None);
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let focus_hwnd = if thread_id != 0 && GetGUIThreadInfo(thread_id, &mut info).is_ok() {
                info.hwndFocus
            } else {
                HWND::default()
            };
            let key = FocusKey {
                foreground: fg.0 as usize,
                focus: focus_hwnd.0 as usize,
            };
            if !focus_hwnd.0.is_null() && is_win32_password_edit(focus_hwnd) {
                return (Some(key), Some(SecureFieldStatus::Secure));
            }
            (Some(key), None)
        }
    }

    unsafe fn is_win32_password_edit(hwnd: HWND) -> bool {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        if style & ES_PASSWORD == 0 {
            return false;
        }
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut buf);
        if n <= 0 {
            return false;
        }
        let class = String::from_utf16_lossy(&buf[..n as usize]);
        class.eq_ignore_ascii_case("Edit") || class.to_ascii_lowercase().starts_with("richedit")
    }

    pub fn focused_field_status(limit: Duration) -> SecureFieldStatus {
        let (key, fast) = inspect_win32_focus();
        if let Some(status) = fast {
            return status;
        }

        // If `prime()` is still in flight for the exact same foreground + focus
        // window, wait on that query instead of queuing a duplicate RPC.
        if let Some(current_key) = key {
            let in_flight = IN_FLIGHT_PRIME.lock().ok().and_then(|mut slot| {
                let matching = slot.as_ref().is_some_and(|p| p.key == current_key);
                if matching {
                    let unfinished = slot
                        .as_ref()
                        .and_then(|p| p.state.0.lock().ok().map(|v| v.is_none()))
                        .unwrap_or(false);
                    if unfinished {
                        return slot.take().map(|p| p.state);
                    }
                }
                None
            });
            if let Some(state) = in_flight {
                if let Ok(guard) = state.0.lock() {
                    let (guard, _) = state
                        .1
                        .wait_timeout_while(guard, limit, |res| res.is_none())
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(status) = *guard {
                        return status;
                    }
                }
                tracing::warn!(
                    "primed password-field check took over {} ms; pasting without its answer",
                    limit.as_millis()
                );
                return SecureFieldStatus::Unknown;
            }
        }

        let Some(tx) = worker() else {
            return SecureFieldStatus::Unknown;
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        let job = Job {
            deadline: Instant::now() + limit,
            reply: Some(reply_tx),
            prime_state: None,
        };
        if tx.send(job).is_err() {
            return SecureFieldStatus::Unknown;
        }
        reply_rx.recv_timeout(limit).unwrap_or_else(|_| {
            tracing::warn!(
                "the password-field check took over {} ms; pasting without its answer",
                limit.as_millis()
            );
            SecureFieldStatus::Unknown
        })
    }

    /// Ask now while the speaker talks so Electron/Chromium builds its
    /// accessibility tree ahead of time. Keeps the in-flight handle so a short
    /// dictation can await it instead of launching a duplicate query.
    pub fn prime() {
        let (key, fast) = inspect_win32_focus();
        if fast.is_some() {
            return;
        }
        let Some(tx) = worker() else { return };
        let prime_state = Arc::new((Mutex::new(None), Condvar::new()));
        if let Some(key) = key {
            if let Ok(mut slot) = IN_FLIGHT_PRIME.lock() {
                *slot = Some(InFlightPrime {
                    key,
                    state: Arc::clone(&prime_state),
                });
            }
        }
        let _ = tx.send(Job {
            deadline: Instant::now() + Duration::from_secs(6),
            reply: None,
            prime_state: Some(prime_state),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::MockClipboard;

    fn service(injector: MockTextInjector, clip: Arc<MockClipboard>) -> InjectionService {
        InjectionService::new(Box::new(injector), Box::new(clip)).with_sleep(|_| {})
    }

    fn cfg(mode: InjectionMode, preserve: bool) -> InjectionConfig {
        InjectionConfig {
            mode,
            preserve_clipboard: preserve,
            ..Default::default()
        }
    }

    #[test]
    fn paste_mode_restores_the_users_clipboard() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let log = inj.log();
        let mut s = service(inj, clip.clone());
        s.set_config(cfg(InjectionMode::Paste, true));
        let d = s.deliver("hello world", Some("firefox"));
        assert_eq!(d.result, InjectionResult::Success);
        assert_eq!(d.method, InjectionMethod::Paste);
        assert_eq!(log.last().as_deref(), Some("hello world"));
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("user's copy"));
    }

    #[test]
    fn terminal_paste_stages_and_restores_the_primary_selection() {
        let clip = Arc::new(MockClipboard::new());
        clip.set_primary(Some("highlighted")).unwrap();
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let mut s = service(inj, clip.clone());
        s.set_config(cfg(InjectionMode::Paste, true));
        s.deliver("dictated", Some("xterm"));
        assert_eq!(
            clip.primary_history(),
            vec![
                Some("highlighted".to_string()),
                Some("dictated".to_string()),
                Some("highlighted".to_string()),
            ],
            "terminals paste PRIMARY on Shift+Insert, so it must hold the text"
        );
    }

    #[test]
    fn ordinary_paste_leaves_the_primary_selection_alone() {
        let clip = Arc::new(MockClipboard::new());
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let mut s = service(inj, clip.clone());
        s.set_config(cfg(InjectionMode::Paste, true));
        s.deliver("dictated", Some("firefox"));
        assert!(clip.primary_history().is_empty());
    }

    /// A service with real sleeps, so pastes restore the clipboard from their
    /// own thread as they do in the app.
    fn async_service(injector: MockTextInjector, clip: Arc<MockClipboard>) -> InjectionService {
        let mut s = InjectionService::new(Box::new(injector), Box::new(clip));
        s.set_config(cfg(InjectionMode::Paste, true));
        s
    }

    fn wait_for_clipboard(clip: &MockClipboard, want: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if clip.get_text().unwrap().as_deref() == Some(want) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn a_selection_capture_right_after_a_paste_keeps_the_users_clipboard() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        let inj = MockTextInjector::new()
            .with_clipboard(clip.clone())
            .with_selection("picked words");
        let log = inj.log();
        let s = async_service(inj, clip.clone());
        assert_eq!(
            s.deliver("dictated", Some("firefox")).result,
            InjectionResult::Success
        );
        // A voice edit before the paste's restore has run.
        assert_eq!(
            s.capture_selection(),
            SelectionCapture::Captured("picked words".into())
        );
        assert_eq!(log.last().as_deref(), Some("dictated"));
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("user's copy"));
        // The paste's own restore thread finds nothing left to do.
        std::thread::sleep(Duration::from_millis(RESTORE_DELAY_MS * 2));
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("user's copy"));
    }

    #[test]
    fn back_to_back_pastes_still_restore_the_users_clipboard() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let log = inj.log();
        let s = async_service(inj, clip.clone());
        s.deliver("first", Some("firefox"));
        s.deliver("second", Some("firefox"));
        assert_eq!(log.all(), vec!["first", "second"]);
        assert!(
            wait_for_clipboard(&clip, "user's copy"),
            "the second paste saved the first one's text instead of the user's"
        );
    }

    #[test]
    fn text_left_on_the_clipboard_outlasts_a_pending_restore() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let s = async_service(inj, clip.clone());
        s.deliver("pasted", Some("firefox"));
        assert!(s.leave_on_clipboard("for a manual paste"));
        std::thread::sleep(Duration::from_millis(RESTORE_DELAY_MS * 2));
        assert_eq!(
            clip.get_text().unwrap().as_deref(),
            Some("for a manual paste")
        );
    }

    #[test]
    fn paste_without_preserve_leaves_the_text() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let mut s = service(inj, clip.clone());
        s.set_config(cfg(InjectionMode::Paste, false));
        s.deliver("dictated", None);
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("dictated"));
    }

    #[test]
    fn auto_types_short_and_pastes_long_text() {
        let clip = Arc::new(MockClipboard::new());
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let chords = inj.chords();
        let mut s = service(inj, clip);
        s.set_config(cfg(InjectionMode::Auto, true));
        assert_eq!(s.deliver("short", None).method, InjectionMethod::Typed);
        assert!(chords.lock().unwrap().is_empty());
        let long = "a considerably longer sentence that is worth pasting quickly";
        assert_eq!(s.deliver(long, None).method, InjectionMethod::Paste);
        assert_eq!(
            s.deliver("line one\nline two", None).method,
            InjectionMethod::Paste
        );
    }

    #[test]
    fn terminals_get_shift_insert() {
        assert_eq!(
            paste_chord_for(Some("gnome-terminal-server")),
            PasteChord::ShiftInsert
        );
        assert_eq!(
            paste_chord_for(Some("WindowsTerminal")),
            PasteChord::ShiftInsert
        );
        assert_eq!(paste_chord_for(Some("firefox")), PasteChord::CtrlV);
        assert_eq!(paste_chord_for(None), PasteChord::CtrlV);
    }

    #[test]
    fn failed_paste_falls_back_to_typing_and_restores() {
        let clip = Arc::new(MockClipboard::with_text("mine"));
        let inj = MockTextInjector::new()
            .with_clipboard(clip.clone())
            .failing_paste();
        let log = inj.log();
        let mut s = service(inj, clip.clone());
        s.set_config(cfg(InjectionMode::Paste, true));
        let d = s.deliver("fallback text", None);
        assert_eq!(d.method, InjectionMethod::Typed);
        assert_eq!(log.last().as_deref(), Some("fallback text"));
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("mine"));
    }

    #[test]
    fn total_failure_leaves_text_on_clipboard() {
        let clip = Arc::new(MockClipboard::with_text("mine"));
        let mut s = service(MockTextInjector::failing(), clip.clone());
        s.set_config(cfg(InjectionMode::Type, true));
        let d = s.deliver("keep me", None);
        assert_eq!(d.result, InjectionResult::Failed);
        assert_eq!(d.method, InjectionMethod::Clipboard);
        assert!(d.error.is_some());
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("keep me"));
    }

    #[test]
    fn secure_and_strict_unknown_fields_are_blocked() {
        let clip = Arc::new(MockClipboard::new());
        let s = service(MockTextInjector::secure(), clip.clone());
        assert_eq!(s.deliver("pw", None).method, InjectionMethod::Blocked);
        let mut s = service(MockTextInjector::unknown(), clip);
        assert_eq!(s.deliver("ok", None).result, InjectionResult::Success);
        s.set_config(InjectionConfig {
            strict_secure: true,
            ..Default::default()
        });
        assert_eq!(
            s.deliver("no", None).result,
            InjectionResult::BlockedSecureField
        );
    }

    #[test]
    fn selection_capture_copies_then_restores_clipboard() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        let inj = MockTextInjector::new()
            .with_clipboard(clip.clone())
            .with_selection("the selected words");
        let s = service(inj, clip.clone());
        assert_eq!(
            s.capture_selection(),
            SelectionCapture::Captured("the selected words".into())
        );
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("user's copy"));
    }

    #[test]
    fn selection_equal_to_clipboard_is_still_detected() {
        let clip = Arc::new(MockClipboard::with_text("same"));
        let inj = MockTextInjector::new()
            .with_clipboard(clip.clone())
            .with_selection("same");
        let s = service(inj, clip);
        assert_eq!(
            s.capture_selection(),
            SelectionCapture::Captured("same".into())
        );
    }

    #[test]
    fn code_editor_line_copy_is_not_a_selection() {
        let clip = Arc::new(MockClipboard::with_text("user's copy"));
        clip.set_empty_selection_copy(true);
        let inj = MockTextInjector::new()
            .with_clipboard(clip.clone())
            .with_selection("let total = items.len();\n");
        let s = service(inj, clip.clone());
        assert_eq!(s.capture_selection(), SelectionCapture::NoSelection);
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("user's copy"));
    }

    #[test]
    fn no_selection_and_secure_selection() {
        let clip = Arc::new(MockClipboard::with_text("x"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let s = service(inj, clip.clone());
        assert_eq!(s.capture_selection(), SelectionCapture::NoSelection);
        assert_eq!(clip.get_text().unwrap().as_deref(), Some("x"));
        let s = service(MockTextInjector::secure().with_selection("pw"), clip);
        assert_eq!(s.capture_selection(), SelectionCapture::BlockedSecureField);
    }

    #[test]
    fn prepare_prefetches_clipboard_and_deliver_checks_secure_once() {
        let clip = Arc::new(MockClipboard::with_text("copied"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let checks = inj.secure_checks();
        let mut s = service(inj, clip.clone());
        s.set_config(cfg(InjectionMode::Paste, true));
        s.prepare();
        assert_eq!(clip.prepare_count(), 1);
        let (d, status) = s.deliver_with_status("hello world", Some("claude"));
        assert_eq!(d.result, InjectionResult::Success);
        assert_eq!(status, SecureFieldStatus::NotSecure);
        assert_eq!(checks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deferred_restore_does_not_overwrite_newer_user_copy() {
        let clip = Arc::new(MockClipboard::with_text("before"));
        let inj = MockTextInjector::new().with_clipboard(clip.clone());
        let s = async_service(inj, clip.clone());
        assert_eq!(
            s.deliver("dictated", Some("claude")).result,
            InjectionResult::Success
        );
        // User copies something new before RESTORE_DELAY_MS elapses.
        clip.set_text("user copied right after").unwrap();
        std::thread::sleep(Duration::from_millis(RESTORE_DELAY_MS * 2));
        assert_eq!(
            clip.get_text().unwrap().as_deref(),
            Some("user copied right after")
        );
    }
}
