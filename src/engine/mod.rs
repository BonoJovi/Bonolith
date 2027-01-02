/// Bonolith Conversion Engine
///
/// Orchestrates the 3-stage conversion pipeline:
/// 1. Dictionary lookup + segmentation (fast, < 1ms)
/// 2. Grammar scoring (fast, < 1ms)
/// 3. LLM reranking (20-40ms, background pre-computation)
///
/// Flow: keystroke → romaji → kana → dictionary segment → grammar score
///       → LLM rerank → candidate list → user selects → commit

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::{
    chars::is_katakana,
    dictionary::{connection_cost, Dictionary, DictionaryEntry, PartOfSpeech, Segment},
    grammar::GrammarEngine,
    llm::LlmEngine,
    romaji::RomajiConverter,
    store::DictStore,
    user_scorer::UserScorer,
};
use crate::sync::{MutexRecover, RwLockRecover};

// ── Candidate ranking (`effective_score_with` scale) ────────────────────────

/// Dictionary frequencies are divided by this to put them on the ranking
/// scale: a typical word (3000–9000) lands at 0.3–0.9.
const FREQUENCY_SCALE: f64 = 10000.0;
/// Weight of the user-learning score (0.0–1.0) against the scaled
/// frequency. Learning outweighs any dictionary frequency gap.
const USER_SCORE_WEIGHT: f64 = 2.0;
/// Base score of the plain-kana candidate before its own learning is added;
/// it sits below almost every dictionary entry until the user picks it.
const KANA_CANDIDATE_BASE_SCORE: f64 = 0.1;
/// Penalty for an all-katakana surface that differs from the reading
/// (イイ for いい, テキ for てき): rarely the wanted conversion.
const KATAKANA_ONLY_PENALTY: f64 = -0.3;
/// Bonus for a kana surface equal to the reading, by part of speech: lone
/// particles / auxiliaries (1–2 chars), predicates and adverbs, and nouns
/// (pronouns such as これ / それ).
const KANA_FUNCTION_WORD_BONUS: f64 = 0.2;
const KANA_PREDICATE_BONUS: f64 = 0.15;
const KANA_NOUN_BONUS: f64 = 0.1;
/// Longest reading that still counts as a lone particle / auxiliary for
/// `KANA_FUNCTION_WORD_BONUS`; longer ones are compound merges.
const LONE_FUNCTION_WORD_MAX_CHARS: usize = 2;
/// Learned-score boost passed to the segmentation DP is multiplied by this
/// so it is significant against the DP's segment costs.
const LEARNED_SEGMENT_BOOST_SCALE: f64 = 10.0;

// ── Segmentation filter (`score_segmentation_heuristic` scale) ──────────────

/// Frequency assumed for a segment with no dictionary candidate.
const UNKNOWN_SEGMENT_FREQUENCY: f64 = 100.0;
/// Penalty for a single-char segment that is not a particle / auxiliary
/// (likely a fragment of a longer word).
const FRAGMENT_PENALTY: f64 = 1.0;
/// Scale on the POS connection cost, so a worst-case transition (~8.0)
/// costs ~2.4 — comparable to a weighted-frequency term but never
/// dominating it.
const CONNECTION_COST_WEIGHT: f64 = 0.3;
/// Penalty per segment, preferring cohesive segmentations.
const PER_SEGMENT_PENALTY: f64 = 0.5;
/// Time allowed for the two LLM calls of the segmentation tiebreak.
const SEGMENTATION_TIEBREAK_BUDGET: Duration = Duration::from_millis(250);
/// The LLM overrides the heuristic's pick only when it scores the DP's own
/// segmentation higher by more than this.
const SEGMENTATION_LLM_OVERRIDE_MARGIN: f64 = 0.15;

// ── LLM rerank (combined score per candidate) ───────────────────────────────

/// Dictionary rank term: 1.0 for the first candidate, falling by up to
/// this much for the last one reranked.
const RERANK_RANK_DECAY: f64 = 0.3;
/// Weights of the dictionary rank term and of the LLM score.
const RERANK_RANK_WEIGHT: f64 = 0.4;
const RERANK_LLM_WEIGHT: f64 = 0.6;

/// Candidate-ordering bonus (on the `effective_score_with` scale, where
/// freq/10000 ≈ 0.3–0.9 and user learning is ×2.0) for entries whose POS
/// matches the one the segmentation DP chose for the span. Large enough to
/// beat a ~2000-point raw-frequency gap, small enough that any learned
/// preference wins.
const DP_POS_BONUS: f64 = 0.2;

/// Frontend-agnostic key dispatcher shared by the Fcitx5 FFI and IBus
/// engine. See the module docs for the KeyEvent → KeyOutcome contract.
pub mod dispatch;

/// Per-segment state during conversion
#[derive(Debug, Clone)]
pub struct SegmentState {
    /// Hiragana reading for this segment
    pub reading: String,
    /// Start position in kana (char offset)
    pub start: usize,
    /// Candidate surfaces (sorted by score)
    pub candidates: Vec<String>,
    /// Currently selected candidate index
    pub selected: usize,
    /// Whether the user explicitly changed the candidate for this segment
    pub user_selected: bool,
}

/// Active conversion state (set after Space is pressed)
#[derive(Debug, Clone)]
pub struct ConversionState {
    /// The original kana string
    pub kana: String,
    /// Per-segment conversion state
    pub segments: Vec<SegmentState>,
    /// Currently focused segment index
    pub focus: usize,
    /// Case+spelling-preserved raw input snapshot for the whole
    /// conversion. Set only for single-segment conversions (F-key
    /// origin, or Space that yielded a single segment) so a follow-up
    /// F9/F10 form swap can round-trip "VIM"→"ＶＩＭ" and "shi"→"shi"
    /// via `convert_focused_to` instead of deriving from kana (which
    /// would flatten case and normalise spelling to "si"). `None` for
    /// multi-segment conversions — we don't track per-segment raw→kana
    /// boundaries, so `convert_focused_to` falls back to `KanaForm::apply`.
    pub raw_input: Option<String>,
    /// Segment boundaries at the moment start_conversion (or
    /// start_kana_conversion) built this state, expressed as segment
    /// start positions in char offsets and excluding 0. On commit,
    /// `commit_conversion` compares the final boundaries against this
    /// snapshot — if the user resized (`resize_segment`) into a
    /// different layout, the new segmentation is recorded via
    /// `UserScorer::record_segmentation` so the next time the same
    /// kana is typed the learned layout is applied up front.
    pub initial_boundaries: Vec<usize>,
    /// Pending romaji-buffer text (e.g. the "m" in "vim") that was
    /// captured from the converter at `start_conversion` /
    /// `start_kana_conversion` time. `cancel_conversion` always writes
    /// it back so Escape / Backspace restores the exact preedit the
    /// user had before ("vim → F7 → Esc" → "ゔぃm"). `commit_conversion`
    /// writes it back only when `pending_consumed_in_kana` is false —
    /// i.e. the Space path, whose kana does *not* include the pending
    /// buffer, so re-injecting it as buffered input matches Mozc parity
    /// (bug [16]). Empty when nothing was pending at start time.
    pub pending_from_romaji: String,
    /// True when `pending_from_romaji` is already part of `kana` and
    /// therefore of the eventual committed text — the F-key path
    /// (`start_kana_conversion`) appends the trailing buffer to kana so
    /// F7-F10 render "vim" → "ヴィム" instead of dropping the "m".
    /// `commit_conversion` must NOT restore the pending buffer in that
    /// case, or the "m" gets committed once and then also lingers in
    /// the romaji buffer for the next keystroke (bug [25]:
    /// "vim → F7 → Enter → a" → "ヴィムま"). False for the Space path,
    /// whose kana excludes the pending buffer by design.
    pub pending_consumed_in_kana: bool,
    /// True when `initial_boundaries` came from a learned
    /// segmentation applied at `start_conversion` time (rather than
    /// from the DP segmenter's own output). `commit_conversion` uses
    /// this to reinforce the learned row's count on a re-hit even
    /// when `final == initial`, so `user_segmentations` LRU-by-usage
    /// eviction actually reflects usage instead of behaving as
    /// FIFO — bug [2] in Fable-5 review 2026-08-31.
    pub initial_from_learned: bool,
}

/// Extract segment start positions (excluding 0) from a segment list.
/// Mirrors [`DictStore::record_segmentation`]'s wire format.
fn boundaries_of(segments: &[SegmentState]) -> Vec<usize> {
    segments.iter().skip(1).map(|s| s.start).collect()
}

/// Rebuild a segment list from a learned boundary layout. Returns
/// `None` if the boundaries don't line up with the kana char count
/// (defensive against corrupt DB rows). The reading for each slice is
/// looked up via [`Dictionary::candidates_for_unit`] so kanji
/// candidates still surface for the learned bunsetsu.
fn segments_from_boundaries(
    kana: &str,
    boundaries: &[usize],
    dict: &Dictionary,
) -> Option<Vec<Segment>> {
    let chars: Vec<char> = kana.chars().collect();
    let mut cuts = Vec::with_capacity(boundaries.len() + 2);
    cuts.push(0);
    cuts.extend_from_slice(boundaries);
    cuts.push(chars.len());

    let mut segments = Vec::with_capacity(cuts.len().saturating_sub(1));
    for w in cuts.windows(2) {
        let start = w[0];
        let end = w[1];
        if start >= end {
            return None;
        }
        let reading: String = chars[start..end].iter().collect();
        let candidates = dict.candidates_for_unit(&reading);
        segments.push(Segment {
            reading,
            start,
            len: end - start,
            candidates,
        });
    }
    Some(segments)
}

/// The five kana display forms Bonolith cycles through with F6-F10.
/// Used by [`ConversionEngine::convert_focused_to`] so the shared
/// "swap the focused segment's surface to X" code path has one place
/// to live instead of five near-identical wrappers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KanaForm {
    Hiragana,          // F6  — reading as-is
    Katakana,          // F7  — full-width カタカナ
    HalfwidthKatakana, // F8  — ｶﾀｶﾅ
    FullwidthRomaji,   // F9  — ａｂｃ (Mozc / Google IME / ATOK convention)
    Romaji,            // F10 — abc (half-width ASCII)
}

impl KanaForm {
    /// Transform the given hiragana reading into this form. Hiragana is
    /// the identity mapping; the others delegate to `core::romaji`.
    pub fn apply(self, reading: &str) -> String {
        match self {
            KanaForm::Hiragana => reading.to_string(),
            KanaForm::Katakana => crate::core::romaji::hiragana_to_katakana(reading),
            KanaForm::HalfwidthKatakana => {
                crate::core::romaji::hiragana_to_halfwidth_katakana(reading)
            }
            KanaForm::Romaji => crate::core::romaji::hiragana_to_romaji(reading),
            KanaForm::FullwidthRomaji => {
                crate::core::romaji::hiragana_to_fullwidth_romaji(reading)
            }
        }
    }
}

impl ConversionState {
    /// Get the composed text from all segments' selected candidates.
    pub fn composed_text(&self) -> String {
        self.segments
            .iter()
            .map(|seg| seg.candidates[seg.selected].as_str())
            .collect()
    }

    /// Get segment boundary info: Vec of (start_char, end_char) in composed text.
    pub fn segment_char_ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        let mut pos = 0;
        for seg in &self.segments {
            let text = &seg.candidates[seg.selected];
            let len = text.chars().count();
            ranges.push((pos, pos + len));
            pos += len;
        }
        ranges
    }
}

/// Opt-in conversion logger for evaluation dataset curation.
///
/// When `BONOLITH_LOG_CONVERSIONS=1` is set in the environment, every committed
/// conversion is appended as a JSONL record to
/// `$HOME/.local/share/bonolith/conversions.jsonl`. Records contain the reading,
/// composed output, per-segment alternatives, and which segments the user
/// explicitly re-selected (a strong signal that the system's first choice was
/// wrong). See `scripts/curate_cases.py` for the curation workflow.
///
/// Privacy: this logs raw committed text. Enable only for short collection
/// sessions and delete the log file when done. Errors are silently swallowed
/// so the IME never breaks because of logging.
fn log_conversion_for_eval(state: &ConversionState) {
    if std::env::var("BONOLITH_LOG_CONVERSIONS").ok().as_deref() != Some("1") {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else { return };
    let dir = std::path::Path::new(&home).join(".local/share/bonolith");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("conversions.jsonl");

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let segments: Vec<serde_json::Value> = state
        .segments
        .iter()
        .map(|seg| {
            serde_json::json!({
                "reading": seg.reading,
                "selected": seg.candidates.get(seg.selected).cloned().unwrap_or_default(),
                "user_selected": seg.user_selected,
                "alternatives": seg.candidates.iter().take(5).cloned().collect::<Vec<_>>(),
            })
        })
        .collect();

    let record = serde_json::json!({
        "ts": timestamp,
        "kana": state.kana,
        "composed": state.composed_text(),
        "segments": segments,
        "version": env!("CARGO_PKG_VERSION"),
    });

    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    let _ = writeln!(file, "{}", record);
}

/// Shared heavy resources (dictionary, grammar, LLM, user scorer).
/// Initialized once per process and shared across all InputContexts.
pub struct SharedCore {
    pub dictionary: RwLock<Dictionary>,
    pub grammar: GrammarEngine,
    pub llm: Mutex<LlmEngine>,
    pub user_scorer: Mutex<UserScorer>,
    /// Persistent SQLite store for user entries and scores. None when
    /// the database could not be opened (in which case the engine still
    /// runs but mutations are not persisted).
    pub store: Option<Arc<DictStore>>,
    /// Buffered commit texts whose `update_context` couldn't take the
    /// `llm` lock because the background rerank worker was holding it
    /// (worker holds through all HTTP scoring, up to
    /// `RERANK_TOTAL_BUDGET` = 1800 ms). The prior code
    /// `try_lock().or(log::debug!)` dropped those commits on the floor
    /// so the LLM's committed-text history silently missed anything
    /// typed during a busy rerank — Devin PR #3 #3.
    ///
    /// Order preserved via `Vec<String>` (FIFO). Flushed into
    /// `LlmEngine::update_context` by whoever next acquires the `llm`
    /// lock (a later commit, or the next rerank worker at start).
    pub pending_llm_context: Mutex<Vec<String>>,
}

/// Global shared core, initialized on first use.
static SHARED_CORE: OnceLock<Arc<SharedCore>> = OnceLock::new();

impl SharedCore {
    /// Clear all user learning history (scores and learned segmentations)
    /// from memory and the database. Returns the number of rows deleted.
    /// Both frontends' "clear learning" menu items come here.
    pub fn clear_learning_history(&self) -> std::io::Result<usize> {
        self.user_scorer.lock_recover().clear_scores()
    }

    /// Get or initialize the global shared core.
    pub fn global() -> Arc<SharedCore> {
        SHARED_CORE
            .get_or_init(|| {
                let store = match DictStore::open_default_with_migration() {
                    Ok(s) => Some(Arc::new(s)),
                    Err(e) => {
                        log::warn!(
                            "failed to open user dictionary store: {}; \
                             persistence disabled",
                            e
                        );
                        None
                    }
                };

                let user_scorer = match &store {
                    Some(s) => UserScorer::from_store(s.clone()).unwrap_or_else(|e| {
                        log::warn!("failed to load user scores from store: {}", e);
                        UserScorer::new()
                    }),
                    None => UserScorer::new(),
                };

                let mut dictionary = Dictionary::new();
                if let Some(s) = &store {
                    dictionary.attach_store(s.clone());
                    match dictionary.load_from_store() {
                        Ok(n) if n > 0 => {
                            log::info!("loaded {} user dictionary entries from store", n)
                        }
                        Err(e) => log::warn!("failed to load user dictionary: {}", e),
                        _ => {}
                    }
                }

                // Unit tests must be hermetic: ConversionEngine::new() reaches
                // this global core, and binding it to a live llama-server makes
                // ranking-order tests depend on the server's model and the
                // background rerank's timing (flaky under parallel load). Use
                // the deterministic MockScorer in test builds; the #[ignore]
                // integration tests construct their own HttpLlamaScorer.
                let llm = if cfg!(test) {
                    LlmEngine::with_scorer(Box::new(crate::core::llm::MockScorer))
                } else {
                    LlmEngine::new()
                };

                Arc::new(SharedCore {
                    dictionary: RwLock::new(dictionary),
                    grammar: GrammarEngine::new(),
                    llm: Mutex::new(llm),
                    user_scorer: Mutex::new(user_scorer),
                    store,
                    pending_llm_context: Mutex::new(Vec::new()),
                })
            })
            .clone()
    }

    /// Build a fresh, isolated core for evaluation harnesses, wired to a
    /// specific LLM scorer.
    ///
    /// Unlike [`global`], this does not touch the process-wide singleton or the
    /// user's SQLite store: it pairs the embedded dictionary/grammar with an
    /// empty [`UserScorer`] (no learned history), while still exercising the
    /// real production pipeline (`start_conversion` → `trigger_llm_rerank` →
    /// `apply_llm_rerank`). The scorer is the only moving part, so the hermetic
    /// and live conversion-quality layers differ only in what they pass here.
    pub fn new_eval(scorer: Box<dyn crate::core::llm::LlmScorer>) -> Arc<SharedCore> {
        Arc::new(SharedCore {
            dictionary: RwLock::new(Dictionary::new()),
            grammar: GrammarEngine::new(),
            llm: Mutex::new(LlmEngine::with_scorer(scorer)),
            user_scorer: Mutex::new(UserScorer::new()),
            store: None,
            pending_llm_context: Mutex::new(Vec::new()),
        })
    }

    /// Feed a just-committed text to the LLM context — non-blocking.
    /// Tries `llm.try_lock`; on success drains any pending buffer FIFO
    /// then applies the new text; on failure appends to
    /// `pending_llm_context` so a later successful lock (a subsequent
    /// commit, or the next background worker) flushes it. Guarantees
    /// no committed text is silently dropped, which is what the plain
    /// `try_lock` path used to do while the worker held the lock
    /// through a 1800 ms rerank (Devin PR #3 #3).
    ///
    /// **Ordering** (Devin PR #4 review #3): the pending mutex is
    /// taken BEFORE the LLM try_lock so concurrent commits are
    /// serialised through it. Prior code took locks in the other
    /// order and had a window where:
    ///   T0 A: try_lock LLM → Err
    ///   T1 worker: releases LLM
    ///   T2 B: try_lock LLM → Ok, drains empty pending, applies "B"
    ///   T3 A: pushes "A" to pending
    /// producing the wrong committed-text order (B before A). With
    /// pending-first, either A applies "A" and drops both locks
    /// before B enters the guarded region, or A pushes "A" to
    /// pending before B can take the mutex — in either case B sees
    /// "A" already recorded (in context or in pending) when it
    /// reaches its own drain.
    pub fn update_llm_context_or_defer(&self, text: &str) {
        // Acquire pending FIRST — this serialises every commit through
        // one mutex, so the observable order of `update_llm_context`
        // calls matches the order commits acquired this guard.
        let mut pending = self
            .pending_llm_context
            .lock_recover();
        match self.llm.try_lock() {
            Ok(mut llm) => {
                for entry in pending.drain(..) {
                    llm.update_context(&entry);
                }
                llm.update_context(text);
            }
            Err(_) => {
                pending.push(text.to_string());
                log::debug!(
                    "LLM lock busy during commit — text queued for next opportunity"
                );
            }
        }
    }

    /// Called by holders of `llm.lock()` (chiefly the rerank worker at
    /// its start) to move any queued commit texts into the LLM's
    /// committed-text history before consuming that history for
    /// scoring. Drains FIFO.
    pub fn drain_pending_llm_context(&self, llm: &mut LlmEngine) {
        let pending: Vec<String> = std::mem::take(
            &mut *self
                .pending_llm_context
                .lock_recover(),
        );
        for entry in pending {
            llm.update_context(&entry);
        }
    }

    /// Hermetic evaluation core: [`new_eval`] wired to the deterministic
    /// [`MockScorer`]. No llama-server, reproducible across machines and CI.
    /// The `#[ignore]` live-quality tests call [`new_eval`] with an
    /// `HttpLlamaScorer` instead.
    pub fn new_hermetic() -> Arc<SharedCore> {
        Self::new_eval(Box::new(crate::core::llm::MockScorer))
    }
}

/// Result of background LLM reranking: reranked candidate lists per segment.
/// One reranked segment: the reading it was computed for, paired with its
/// reordered candidate list. The reading lets `apply_llm_rerank` reject a
/// result whose segmentation no longer matches the live conversion (a pass
/// that started before a resize / boundary change moved the bunsetsu).
type LlmRerankResult = Vec<(String, Vec<String>)>;

pub struct ConversionEngine {
    romaji: RomajiConverter,
    shared: Arc<SharedCore>,
    /// Active conversion state (None when not converting)
    conversion: Option<ConversionState>,
    /// Background LLM reranking result (populated asynchronously), tagged
    /// with the rerank generation of the pass that produced it. `apply_llm_rerank`
    /// drops the result if the tag doesn't match the current generation
    /// (a newer trigger / commit / cancel has invalidated it).
    llm_rerank_result: Arc<Mutex<Option<(u64, LlmRerankResult)>>>,
    /// Monotonically increasing "rerank epoch". Bumped on every event that
    /// invalidates an in-flight rerank pass (trigger, commit, cancel/clear).
    /// Workers capture the generation at spawn and gate their result-store /
    /// panic-recovery on it still matching, so a stale worker cannot poison
    /// the slot or clear the inflight flag for a newer pass. Frontends can
    /// snapshot it around the emit path to skip a repaint whose data no
    /// longer represents the live conversion (see the ibus refresh task).
    rerank_generation: Arc<AtomicU64>,
    /// True from when a background rerank is triggered until its result is
    /// applied. Frontends poll this to know whether to wait for a refresh.
    rerank_inflight: Arc<AtomicBool>,
}

impl ConversionEngine {
    pub fn new() -> Self {
        Self::with_shared(SharedCore::global())
    }

    /// Construct an engine bound to a specific [`SharedCore`].
    ///
    /// Production uses [`new`] (the global core). Evaluation harnesses pass a
    /// [`SharedCore::new_hermetic`] core to run the full conversion pipeline
    /// deterministically, without the global singleton, user store, or a live
    /// LLM server.
    pub fn with_shared(shared: Arc<SharedCore>) -> Self {
        Self {
            romaji: RomajiConverter::new(),
            shared,
            conversion: None,
            llm_rerank_result: Arc::new(Mutex::new(None)),
            rerank_generation: Arc::new(AtomicU64::new(0)),
            rerank_inflight: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Process a key event from the IME framework.
    /// Returns the appropriate action for the UI layer.
    pub fn process_key(&mut self, key: char) -> EngineAction {
        if let Some(_kana) = self.romaji.process_key(key) {
            EngineAction::UpdatePreedit(self.preedit())
        } else {
            EngineAction::Buffering(self.preedit())
        }
    }

    /// Append a raw string directly to the preedit (e.g., punctuation).
    ///
    /// A pending romaji buffer (single mid-syllable consonant like "m"
    /// from vim→Space→Enter) is preserved AS-LITERAL rather than
    /// silently dropped — the prior `romaji.flush()` here discarded any
    /// non-"n" pending, so typing a digit / symbol / Shift+Space after
    /// a restored Space-path buffer lost the letter (Devin PR #3 #1).
    pub fn append_raw(&mut self, s: &str) {
        self.romaji.flush_pending_as_literal();
        self.romaji.append_raw(s);
    }

    /// Get the current preedit string (kana output + pending romaji buffer).
    pub fn preedit(&self) -> String {
        let mut preedit = self.romaji.output().to_string();
        let buf = self.romaji.buffer();
        if !buf.is_empty() {
            preedit.push_str(buf);
        }
        preedit
    }

    /// Start segment-based conversion (space key pressed).
    /// Returns the conversion state if successful.
    pub fn start_conversion(&mut self) -> Option<&ConversionState> {
        // Non-destructive precheck: only flush if there is already
        // committed output OR the pending buffer is a lone "n" (the
        // sole case where flush produces kana). Without this guard,
        // a Space on a mid-syllable buffer like "k" / "ky" silently
        // dropped the buffer, returned None, and let dispatch pass
        // Space through to the app — while the client's preedit
        // still displayed "k" until the next redraw, so the next
        // 'a' produced "あ" instead of "か". Leaving the buffer
        // intact lets the caller consume Space as a no-op and the
        // user keeps building the syllable.
        let flush_would_produce_kana = self.romaji.buffer() == "n";
        if self.romaji.output().is_empty() && !flush_would_produce_kana {
            return None;
        }
        // Snapshot the pending buffer BEFORE flush drops it, so
        // cancel_conversion can restore "m" (from "vim → Space → Esc")
        // and commit_conversion can re-inject it as buffered input for
        // the user's next syllable (Mozc parity — bug [16] symmetric
        // to [15]'s F-key path). "n" flushes to "ん" so nothing
        // survives; every other non-empty buffer is a real mid-syllable
        // that would otherwise vanish.
        let pending_from_romaji = if self.romaji.buffer() == "n" {
            String::new()
        } else {
            self.romaji.buffer().to_string()
        };
        // Also snapshot raw_input BEFORE flush — flush invalidates it
        // whenever the pending buffer is non-empty (VIM leaves "m"
        // pending), and a stale None here means state.raw_input=None
        // for the single-segment case below, forcing F9/F10 to derive
        // from kana and losing case ("VIM" Space → "ゔぃ" reading →
        // F9 emitted "ＶＩ" instead of "ＶＩＭ"; F10 emitted "vi"
        // instead of "vim"). Mirrors the pre-flush snapshot in
        // `start_kana_conversion` (F-key path).
        let raw_input_snapshot = self.romaji.raw_input().map(str::to_string);
        self.romaji.flush();
        let kana = self.romaji.output().to_string();
        if kana.is_empty() {
            return None;
        }

        let dict = self.shared.dictionary.read_recover();
        let segments = {
            let user_scorer = self.shared.user_scorer.lock_recover();
            dict.segment_with_boost(&kana, |reading, entries| {
                // Don't boost single-char segments — learned single-kana scores (の, が, い...)
                // are very high and distort segmentation by encouraging excessive splitting.
                if reading.chars().count() <= 1 {
                    return 0.0;
                }
                entries
                    .iter()
                    .map(|e| user_scorer.score(reading, &e.surface))
                    .fold(0.0_f64, f64::max)
                    * LEARNED_SEGMENT_BOOST_SCALE
            })
            // user_scorer lock released here
        };
        if segments.is_empty() {
            return None;
        }

        // Apply AI segmentation filter: try alternative segmentations and pick the best.
        // Also get the heuristic-only pick so the self-clean below stays
        // deterministic across llama-server up/down states (bug [8]).
        let (segments, heuristic_only_segments) = self.filter_segmentation(segments, &kana, &dict);

        let mut segment_states = self.build_segment_states(&segments);

        // If the user has previously re-segmented this exact kana into a
        // different layout, override the DP output with their learned
        // preference. Guarded by exact-match on the whole kana (see
        // A案 in the design discussion) so a mistake on "ものがきになる"
        // doesn't leak into unrelated inputs like "ものがきになった".
        // Boundaries beyond kana length are validated defensively;
        // corrupt DB rows fall back to the DP result.
        let kana_char_len = kana.chars().count();
        let learned = {
            let scorer = self.shared.user_scorer.lock_recover();
            scorer.lookup_segmentation(&kana).map(|v| v.to_vec())
        };
        // Track whether the initial layout the user is about to see
        // came from a learned segmentation — commit_conversion needs
        // this so a re-hit that leaves the layout unchanged still
        // reinforces the count on `user_segmentations`. Without the
        // signal, `final == initial` looked identical to "no learn
        // applied" and record_segmentation never fired again after
        // the very first record → cap eviction ordered rows by an
        // effectively-FIFO key (bug [2] in Fable-5 review 2026-08-31).
        let mut initial_from_learned = false;
        if let Some(learned) = learned {
            let valid = learned
                .iter()
                .all(|&b| b > 0 && b < kana_char_len)
                && learned.windows(2).all(|w| w[0] < w[1]);
            // Track three boundary layouts (Devin PR #7 [D3]):
            //   - `chosen_boundaries`: what filter_segmentation actually
            //     picked (may be base after an LLM veto).
            //   - `heuristic_boundaries`: what the DP would output with
            //     LLM off — deterministic w.r.t. llama-server state.
            //   - `learned`: the user's saved preference.
            //
            // Override: apply learned whenever it differs from the
            // chosen layout (the layout the user is about to see). The
            // learned preference wins over both heuristic and LLM
            // veto — [8]'s "heuristic_only != learned" gate silently
            // ignored learned in the LLM-veto-agrees-with-learned
            // case, so the user's preference was neither applied nor
            // preserved (Devin [D3]).
            //
            // Self-clean: only when learned == chosen AND chosen ==
            // heuristic_only. Both conditions together keep it (a)
            // safe — learned is truly redundant, matches what would
            // be picked with or without LLM — and (b) deterministic —
            // the forget doesn't hinge on the LLM's per-session mood.
            let chosen_boundaries = boundaries_of(&segment_states);
            let heuristic_boundaries = heuristic_only_segments
                .iter()
                .skip(1)
                .map(|s| s.start)
                .collect::<Vec<_>>();
            let learned_matches_chosen = learned == chosen_boundaries;
            let learned_matches_heuristic = learned == heuristic_boundaries;
            if valid && !learned_matches_chosen {
                // Override chosen with the user's learned layout — the
                // saved preference wins over LLM veto too. Marking
                // initial_from_learned lets commit_conversion reinforce
                // the row's count on this hit (bug [2]).
                if let Some(rebuilt) = segments_from_boundaries(&kana, &learned, &dict) {
                    segment_states = self.build_segment_states(&rebuilt);
                    initial_from_learned = true;
                }
            } else if learned_matches_chosen && learned_matches_heuristic {
                // Self-cleaning (bug [23]): the learned layout now
                // matches what the DP segmenter would produce on its
                // own — the dictionary caught up, or the user resized
                // back to the default and committed. Gated on
                // heuristic-only agreement so the forget stays
                // deterministic across llama-server up/down (bug [8]),
                // AND on chosen agreement so a session where LLM
                // pushed us to learned doesn't drop the row that made
                // that outcome match (Devin [D3]).
                let mut scorer = self
                    .shared
                    .user_scorer
                    .lock_recover();
                scorer.forget_segmentation(&kana);
            } else if valid && learned_matches_chosen {
                // learned == chosen but != heuristic_only. The LLM
                // vetoed heuristic and coincidentally landed on
                // learned. The row is not overriding anything this
                // time (chosen already matches), but it IS still
                // valuable — the next session with LLM off would
                // pick heuristic_only, so learned is what keeps the
                // layout stable across llama-server state. Reinforce
                // it via initial_from_learned so commit_conversion
                // bumps the count and eviction reflects real usage
                // (Devin PR #7 [R2-7]).
                initial_from_learned = true;
            }
        }
        drop(dict);

        let initial_boundaries = boundaries_of(&segment_states);
        // Only snapshot raw_input for a single-segment conversion — that's
        // the one case where the whole raw input maps unambiguously to
        // the segment's reading. Multi-segment conversions would need
        // per-segment raw slices we don't track.
        let raw_input = if segment_states.len() == 1 {
            raw_input_snapshot
        } else {
            None
        };
        // When raw_input is populated for a single-segment conversion,
        // F9/F10's convert_focused_to bakes the FULL raw string —
        // including the trailing pending consonant — into the selected
        // candidate ("SIT" → ＳＩＴ, with the 'T' already in the
        // committed text). If commit_conversion then also restores the
        // pending buffer, the 't' surfaces twice: once inside ＳＩＴ,
        // once as the leading consonant of the next syllable (SIT →
        // Space → F9 → Enter → a produced ＳＩＴた). Set
        // `pending_consumed_in_kana=true` so `restore_buffer` skips the
        // pending injection whenever the raw snapshot covers it. Mirrors
        // the F-key path (`start_kana_conversion`) which sets the flag
        // for the same reason (bug [25] in the earlier review).
        let pending_consumed_in_kana = raw_input.is_some()
            && !pending_from_romaji.is_empty();
        self.conversion = Some(ConversionState {
            kana,
            segments: segment_states,
            focus: 0,
            raw_input,
            initial_boundaries,
            pending_from_romaji,
            pending_consumed_in_kana,
            initial_from_learned,
        });

        // Trigger LLM reranking in background — results applied on next interaction
        self.trigger_llm_rerank();

        self.conversion.as_ref()
    }

    /// Get the current conversion state.
    pub fn conversion_state(&self) -> Option<&ConversionState> {
        self.conversion.as_ref()
    }

    /// Move focus to the next/previous segment. delta: +1 = right, -1 = left.
    pub fn move_focus(&mut self, delta: i32) -> Option<&ConversionState> {
        let state = self.conversion.as_mut()?;
        let len = state.segments.len();
        if len == 0 {
            return self.conversion.as_ref();
        }
        state.focus = if delta > 0 {
            (state.focus + 1) % len
        } else if state.focus == 0 {
            len - 1
        } else {
            state.focus - 1
        };
        self.conversion.as_ref()
    }

    /// Cycle the candidate for the focused segment. delta: +1 = next, -1 = previous.
    pub fn cycle_candidate(&mut self, delta: i32) -> Option<&ConversionState> {
        let state = self.conversion.as_mut()?;
        // Devin PR #3 review #7: defensive `.get_mut` instead of `[]`
        // so a stale focus that lands past `segments.len()` cannot
        // panic — the D-Bus handler that owns this call would take
        // its whole input context down with it (Fcitx5 catches it
        // via `ffi_boundary`, but IBus does not).
        let focus = state.focus;
        let Some(seg) = state.segments.get_mut(focus) else {
            return self.conversion.as_ref();
        };
        let len = seg.candidates.len();
        if len == 0 {
            return self.conversion.as_ref();
        }
        seg.selected = if delta > 0 {
            (seg.selected + 1) % len
        } else if seg.selected == 0 {
            len - 1
        } else {
            seg.selected - 1
        };
        seg.user_selected = true;
        self.conversion.as_ref()
    }

    /// Resize the focused segment. delta: +1 = extend right, -1 = shrink right.
    /// Re-segments the affected regions and re-looks up candidates.
    pub fn resize_segment(&mut self, delta: i32) -> Option<&ConversionState> {
        let state = self.conversion.as_mut()?;
        let focus = state.focus;
        let seg_count = state.segments.len();

        if delta > 0 {
            // Extend: take one char from the next segment
            if focus + 1 >= seg_count {
                return self.conversion.as_ref();
            }
            let next_reading: Vec<char> = state.segments[focus + 1].reading.chars().collect();
            if next_reading.is_empty() {
                return self.conversion.as_ref();
            }
            // Move first char of next segment to current segment
            let ch = next_reading[0];
            state.segments[focus].reading.push(ch);
            let new_next: String = next_reading[1..].iter().collect();
            if new_next.is_empty() {
                state.segments.remove(focus + 1);
            } else {
                state.segments[focus + 1].reading = new_next;
                state.segments[focus + 1].start += 1;
            }
        } else {
            // Shrink: move last char of current segment to next segment
            let cur_reading: Vec<char> = state.segments[focus].reading.chars().collect();
            if cur_reading.len() <= 1 {
                return self.conversion.as_ref();
            }
            // Guarded above: cur_reading.len() > 1 → last() is Some.
            let Some(&last_ch) = cur_reading.last() else {
                return self.conversion.as_ref();
            };
            let new_cur: String = cur_reading[..cur_reading.len() - 1].iter().collect();
            state.segments[focus].reading = new_cur;

            if focus + 1 < state.segments.len() {
                let next = &mut state.segments[focus + 1];
                next.reading.insert(0, last_ch);
                next.start -= 1;
            } else {
                // Create a new segment after current
                let start = state.segments[focus].start
                    + state.segments[focus].reading.chars().count();
                state.segments.push(SegmentState {
                    reading: last_ch.to_string(),
                    start,
                    candidates: vec![last_ch.to_string()],
                    selected: 0,
                    user_selected: false,
                });
            }
        }

        // Re-lookup candidates for the affected segments. On a shrink, the
        // following segment passively received the pushed char and may now span
        // a particle + word (e.g. "がふる"); split it back into separate bunsetsu
        // so each piece stays independently selectable instead of collapsing
        // into one inseparable chunk. On an extend the focused segment grew by a
        // deliberate merge, so it is kept whole.
        self.relookup_segment(focus);
        let seg_len = self
            .conversion
            .as_ref()
            .map(|s| s.segments.len())
            .unwrap_or(0);
        if focus + 1 < seg_len {
            if delta < 0 {
                self.relookup_or_split_segment(focus + 1);
            } else {
                self.relookup_segment(focus + 1);
            }
        }

        // A manual boundary change is *not* a surface choice: `user_selected`
        // is reserved for segments where the user explicitly picked a candidate
        // (cycle / kana / hiragana), which `apply_llm_rerank` must not override.
        // Leaving the resized bunsetsu rerank-eligible lets the LLM order their
        // candidates by context. Re-run the background rerank so it scores the
        // new bunsetsu instead of the stale pre-resize segmentation.
        self.trigger_llm_rerank();

        // raw_input snapshots the romaji spelling of a single-segment
        // conversion so F9/F10 can restore the exact keystrokes (`shi`
        // rather than a re-derived `si`). Resize always breaks that
        // invariant — the one segment that mapped to raw_input has just
        // been split into two, and neither piece owns the whole spelling
        // any more. If we left raw_input in place, F9/F10 on either
        // piece would paste the entire pre-resize spelling into that
        // single focused segment (kyou → shift-Left → F10 yields
        // "kyouう" or "きょkyou"). Invalidate here so subsequent F9/F10
        // fall back to per-segment kana derivation.
        if let Some(state) = self.conversion.as_mut() {
            state.raw_input = None;
        }

        self.conversion.as_ref()
    }

    /// Set the focused segment's selected candidate to its hiragana reading (F6).
    pub fn convert_focused_to_hiragana(&mut self) -> Option<&ConversionState> {
        self.convert_focused_to(KanaForm::Hiragana)
    }

    /// Reset the focused segment to one of the five kana forms — hiragana
    /// (F6), full/half-width katakana (F7/F8), full/half-width romaji
    /// (F9/F10). Adds the transformed text as a new candidate when the
    /// segment doesn't already contain it, and marks the segment as
    /// user-selected so later LLM rerank passes leave it alone. Replaces
    /// five near-identical convert_focused_to_* helpers.
    pub fn convert_focused_to(&mut self, form: KanaForm) -> Option<&ConversionState> {
        let state = self.conversion.as_mut()?;
        // For F9/F10 (romaji forms), prefer the case+spelling-preserved
        // raw_input snapshot when it is available — otherwise the second
        // F9/F10 press would re-derive "し" as "ｓｉ"/"si" and add a
        // spurious candidate (the first press already put "shi" from
        // start_kana_conversion into the list). Only meaningful for
        // single-segment conversions where raw_input maps unambiguously
        // to the whole reading — start_conversion sets raw_input=None
        // on multi-segment entry and resize_segment nulls it out on any
        // subsequent split, so the invariant "raw_input is Some ⇒
        // segments.len() == 1" holds without an explicit len guard.
        // Same defensive `.get` as `cycle_candidate` (Devin PR #3 #7):
        // the invariants keep `state.focus` in bounds, but a bug that
        // ever broke them would panic in the IBus D-Bus handler.
        let focus = state.focus;
        let text = match (form, state.raw_input.as_deref()) {
            (KanaForm::Romaji, Some(raw)) if !raw.is_empty() => raw.to_string(),
            (KanaForm::FullwidthRomaji, Some(raw)) if !raw.is_empty() => raw
                .chars()
                .map(|c| crate::core::romaji::to_fullwidth_char(c).unwrap_or(c))
                .collect(),
            _ => {
                let seg = state.segments.get(focus)?;
                form.apply(&seg.reading)
            }
        };
        let seg = state.segments.get_mut(focus)?;
        seg.selected = match seg.candidates.iter().position(|c| c == &text) {
            Some(p) => p,
            None => {
                seg.candidates.push(text);
                seg.candidates.len() - 1
            }
        };
        seg.user_selected = true;
        self.conversion.as_ref()
    }

    /// Start a kana-form conversion (F6/F7/F8/F9/F10 outside conversion mode).
    /// Creates a single-segment conversion with hiragana, katakana, half-width katakana,
    /// half-width romaji, and full-width romaji as candidates, and selects the one matching the requested form.
    /// form: 0 = hiragana, 1 = katakana, 2 = half-width katakana, 3 = half-width romaji, 4 = full-width romaji
    pub fn start_kana_conversion(&mut self, form: KanaForm) -> Option<&ConversionState> {
        // Capture pending romaji buffer (e.g. lone "m" from "vim") BEFORE
        // flush drops it. `preedit()` already shows kana+buffer ("ゔぃm"),
        // so the user expects the buffer chars to survive into every
        // F-key form — most obviously F9/F10 where "vim" should round-
        // trip to "ｖｉｍ"/"vim" instead of "ｖｉ"/"vi". Each converter
        // (hiragana_to_katakana/_halfwidth_katakana/_romaji/_fullwidth_romaji)
        // already passes non-kana chars through unchanged, so appending
        // the buffer to the source string flows through cleanly.
        let pending = self.romaji.buffer().to_string();
        // Snapshot the case-preserved raw input before flush for F9/F10.
        // When available, F9/F10 uses it directly so "VIM" round-trips
        // as "ＶＩＭ"/"VIM" and "shi" as "shi" (not "si") — deriving
        // from kana would lose both case and spelling.
        let raw_input = self.romaji.raw_input().map(str::to_string);
        self.romaji.flush();
        let mut kana = self.romaji.output().to_string();
        kana.push_str(&pending);
        if kana.is_empty() {
            return None;
        }

        let katakana = crate::core::romaji::hiragana_to_katakana(&kana);
        let half_katakana = crate::core::romaji::hiragana_to_halfwidth_katakana(&kana);
        let (romaji, fullwidth_romaji) = match raw_input.as_deref() {
            Some(raw) if !raw.is_empty() => {
                let fullwidth: String = raw
                    .chars()
                    .map(|c| crate::core::romaji::to_fullwidth_char(c).unwrap_or(c))
                    .collect();
                (raw.to_string(), fullwidth)
            }
            _ => (
                crate::core::romaji::hiragana_to_romaji(&kana),
                crate::core::romaji::hiragana_to_fullwidth_romaji(&kana),
            ),
        };

        // Candidate order: hiragana, katakana, half-width katakana, romaji,
        // full-width romaji. Look up the requested form BEFORE deduping. The
        // old code deduped the vec first and then indexed by position, so on
        // strings whose renderings collide — e.g. "ー" where kana==katakana
        // == "ー" — F8 (half-width katakana, 3rd) mapped to the 3rd entry of
        // the deduped list, which was the ASCII "-", not "ｰ".
        let forms = [
            (KanaForm::Hiragana, kana.clone()),
            (KanaForm::Katakana, katakana),
            (KanaForm::HalfwidthKatakana, half_katakana),
            (KanaForm::Romaji, romaji),
            (KanaForm::FullwidthRomaji, fullwidth_romaji),
        ];
        let selected_text = forms
            .iter()
            .find(|(f, _)| *f == form)
            .map_or_else(|| kana.clone(), |(_, text)| text.clone());

        let mut candidates: Vec<String> = Vec::with_capacity(forms.len());
        let mut seen = std::collections::HashSet::new();
        for (_, text) in forms.iter() {
            if seen.insert(text.clone()) {
                candidates.push(text.clone());
            }
        }

        let selected = candidates
            .iter()
            .position(|c| c == &selected_text)
            .unwrap_or(0);

        self.conversion = Some(ConversionState {
            kana: kana.clone(),
            segments: vec![SegmentState {
                reading: kana,
                start: 0,
                candidates,
                selected,
                user_selected: form != KanaForm::Hiragana,
            }],
            focus: 0,
            // Snapshot the raw input so a subsequent F9/F10 form swap
            // via convert_focused_to picks up the case-preserved spelling
            // instead of deriving from kana (which would flatten "shi"→"si").
            raw_input,
            // Single-segment F-key conversion has no boundaries to record.
            initial_boundaries: Vec::new(),
            // Preserve the trailing consonant flush would otherwise drop
            // so cancel_conversion can restore it to the romaji buffer
            // (bug [15]: "vim → F7 → Esc" left the "m" behind).
            pending_from_romaji: pending,
            // F-key path already appended the pending buffer to `kana`
            // above, so it is part of every candidate form and will be
            // included in the committed text. commit_conversion must
            // therefore skip the restore, else the "m" would be
            // committed as part of "ヴィム" and *also* linger in the
            // romaji buffer for the next keystroke — bug [25]:
            // "vim → F7 → Enter → a" produced "ヴィムま".
            pending_consumed_in_kana: true,
            // F-key path never carries a user_segmentations row —
            // its single "segment" is the whole kana with no
            // learnable boundary layout — so re-hit reinforcement
            // does not apply here.
            initial_from_learned: false,
        });
        self.conversion.as_ref()
    }

    /// Convert the focused segment's reading to katakana and set it as the selected candidate.
    pub fn convert_focused_to_katakana(&mut self) -> Option<&ConversionState> {
        self.convert_focused_to(KanaForm::Katakana)
    }

    /// Drop everything being typed: the romaji buffer and any conversion.
    /// Used by Escape, focus loss, reset and disable in both frontends.
    pub fn discard_input(&mut self) {
        self.reset();
        self.clear_conversion();
    }

    /// Clear conversion state (on commit or global cancel — Muhenkan /
    /// toggle-off / IBus reset / disable). Drops the segments outright,
    /// which is the correct behaviour for a global cancel: the user is
    /// walking away from composition entirely. In-conversion Escape /
    /// Backspace, where the user wants to fall back to the preedit and
    /// keep editing, use [`cancel_conversion`] instead so the F-key-
    /// captured pending consonant survives.
    pub fn clear_conversion(&mut self) {
        self.conversion = None;
        // Any in-flight rerank now belongs to a conversation the user has
        // walked away from. Bump the epoch so its result / panic path can't
        // touch the slot or clear inflight for a *later* pass, and clear the
        // slot + inflight so a follow-up refresh task exits its poll loop.
        self.invalidate_rerank_state();
    }

    /// Cancel an in-flight conversion back to the raw preedit (Escape /
    /// Backspace during conversion — Mozc parity). Same rerank-state
    /// invalidation as [`clear_conversion`], but additionally restores the
    /// F-key-captured trailing romaji buffer (e.g. the "m" in "vim") to
    /// the converter so the follow-up `preedit()` reads "ゔぃm" rather
    /// than dropping the "m" as a silent loss (bug [15]).
    pub fn cancel_conversion(&mut self) {
        if let Some(state) = self.conversion.take() {
            self.romaji.restore_buffer(&state.pending_from_romaji);
        }
        self.invalidate_rerank_state();
    }

    /// Convert the focused segment's reading to half-width romaji (F10 during conversion mode).
    pub fn convert_focused_to_romaji(&mut self) -> Option<&ConversionState> {
        self.convert_focused_to(KanaForm::Romaji)
    }

    /// Convert the focused segment's reading to full-width romaji (F9 during conversion mode).
    pub fn convert_focused_to_fullwidth_romaji(&mut self) -> Option<&ConversionState> {
        self.convert_focused_to(KanaForm::FullwidthRomaji)
    }

    /// Convert the focused segment's reading to half-width katakana.
    pub fn convert_focused_to_halfwidth_katakana(&mut self) -> Option<&ConversionState> {
        self.convert_focused_to(KanaForm::HalfwidthKatakana)
    }

    /// Commit the selected candidate and update context.
    pub fn commit(&mut self, candidate: &str) -> String {
        // Non-blocking LLM context update — deferred to the next lock
        // opportunity if the rerank worker is holding the lock
        // (Devin PR #3 #3).
        self.shared.update_llm_context_or_defer(candidate);
        self.romaji.reset();
        candidate.to_string()
    }

    /// Commit the current conversion, recording user selections for learning.
    /// Returns the composed text if there was an active conversion.
    pub fn commit_conversion(&mut self) -> Option<String> {
        let state = self.conversion.take()?;
        let text = state.composed_text();

        // Opt-in: dump committed conversion to JSONL for (c) eval dataset curation.
        // Gated by BONOLITH_LOG_CONVERSIONS=1 — privacy-sensitive (logs raw text).
        log_conversion_for_eval(&state);

        // Record only segments where the user explicitly chose a candidate.
        // record() persists immediately when the scorer is store-attached,
        // so no separate save step is needed. When the final segmentation
        // differs from what the DP segmenter produced (user resized via
        // Shift+←/→), also record the layout so the same kana next time
        // starts pre-split the way the user wants — see
        // [`UserScorer::record_segmentation`].
        {
            let mut user_scorer = self.shared.user_scorer.lock_recover();
            for seg in &state.segments {
                if seg.user_selected {
                    let surface = &seg.candidates[seg.selected];
                    // Errors are already warn!-logged inside `record`;
                    // commit_conversion returns Option<String> so we can't
                    // propagate them further without cascading a signature
                    // change through every dispatch path. The store-first
                    // ordering there means a DB failure now leaves memory
                    // untouched, matching what a restart would see.
                    let _ = user_scorer.record(&seg.reading, surface);
                }
            }
            let final_boundaries = boundaries_of(&state.segments);
            if final_boundaries != state.initial_boundaries {
                let _ = user_scorer.record_segmentation(&state.kana, final_boundaries);
            } else if state.initial_from_learned {
                // Re-record so the row's count on `user_segmentations`
                // is bumped even though the user didn't change the
                // layout this time. Without this bump, count stays at
                // 1 forever for daily-use entries and the ORDER BY
                // count ASC eviction policy becomes effectively FIFO —
                // a heavily-used old entry loses to a one-off from
                // last week just because it was recorded first
                // (bug [2] in Fable-5 review 2026-08-31).
                let _ = user_scorer.record_segmentation(&state.kana, final_boundaries);
            }
        }

        // Non-blocking LLM context update — deferred to the next lock
        // opportunity if the rerank worker is holding the lock
        // (Devin PR #3 #3). No committed text is dropped.
        self.shared.update_llm_context_or_defer(&text);
        self.romaji.reset();
        // Re-inject any pending romaji buffer that was live at
        // start_conversion time (e.g. "m" from "vim → Space → Enter")
        // so the user's next keystroke continues building that syllable
        // instead of dropping the character. Mirrors cancel_conversion
        // and matches Mozc — bug [16]. Skipped for the F-key path,
        // whose kana already included the pending buffer and just got
        // committed with it — restoring here would double-count the
        // "m" (bug [25]).
        if !state.pending_consumed_in_kana {
            self.romaji.restore_buffer(&state.pending_from_romaji);
        }
        // Retire any in-flight rerank pass so a late-arriving worker cannot
        // repaint over the just-committed (hidden) preedit — a mode=1
        // ghost that would auto-commit on focus loss = duplicate insertion.
        self.invalidate_rerank_state();
        Some(text)
    }

    /// Return a reference to the shared core, for use in background threads.
    pub fn shared_core(&self) -> Arc<SharedCore> {
        self.shared.clone()
    }

    /// Delete the last character from the preedit (backspace).
    /// Returns true if something was deleted.
    pub fn delete_last(&mut self) -> bool {
        self.romaji.delete_last()
    }

    /// Reset the engine state (e.g., on focus change).
    pub fn reset(&mut self) {
        self.romaji.reset();
    }

    /// Build SegmentState list from dictionary Segments.
    /// Candidates are ordered by effective score (dictionary frequency + user learning).
    /// LLM reranking is triggered separately in the background.
    fn build_segment_states(&self, segments: &[Segment]) -> Vec<SegmentState> {
        let user_scorer = self.shared.user_scorer.lock_recover();
        segments
            .iter()
            .map(|seg| {
                // `Dictionary::segment` puts the best candidate of the POS the
                // DP chose for this span first (its connection costs picked
                // it — e.g. 補足 Noun over 細く Adjective before 説明). Keep a
                // small bonus for that POS so the raw-frequency re-sort
                // in `rank_candidates` doesn't undo the decision; user
                // learning (×2.0) still outweighs it.
                let dp_pos = seg.candidates.first().map(|e| e.pos);
                let candidates = Self::rank_candidates(
                    &user_scorer,
                    &seg.reading,
                    seg.candidates.iter().collect(),
                    |e| {
                        let base = Self::effective_score_with(&user_scorer, &seg.reading, e);
                        if Some(e.pos) == dp_pos { base + DP_POS_BONUS } else { base }
                    },
                );
                SegmentState {
                    reading: seg.reading.clone(),
                    start: seg.start,
                    candidates,
                    selected: 0,
                    user_selected: false,
                }
            })
            .collect()
    }

    /// Turn a span's dictionary entries into the candidate list shown for it:
    /// highest `score` first, one entry per surface, and the plain reading
    /// (kana) inserted where its own learned score places it. Shared by the
    /// initial conversion and by the re-lookup after a resize, so both rank
    /// the same way.
    fn rank_candidates<E: std::borrow::Borrow<DictionaryEntry>>(
        user_scorer: &UserScorer,
        reading: &str,
        mut entries: Vec<E>,
        score: impl Fn(&DictionaryEntry) -> f64,
    ) -> Vec<String> {
        entries.sort_by(|a, b| {
            score(b.borrow())
                .partial_cmp(&score(a.borrow()))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // Dedupe entries by surface — the same kanji surface can
        // reach us multiple times when IPADIC ships POS variants
        // (早く is both Noun 7500 and Adverb 3494 for はやく; 苦
        // is both Noun 3269 and Suffix 1482 for く) or when the
        // affix-merge synthesizer produces a compound already
        // present as a whole-word dict entry. Since entries is
        // already sorted highest-score-first, retaining first
        // occurrence keeps the best-scored representative. This
        // MUST run before the kana insert-position calculation
        // so `entries` and the eventual `candidates` array stay
        // index-parallel.
        let mut seen_surfaces: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        entries.retain(|e| seen_surfaces.insert(e.borrow().surface.clone()));
        let mut candidates: Vec<String> =
            entries.iter().map(|e| e.borrow().surface.clone()).collect();
        // Always include the raw reading (kana) as a candidate.
        // Insert at a position based on user learning score so that
        // frequently selected kana forms can outrank kanji entries.
        if candidates.is_empty() || !candidates.iter().any(|c| c == reading) {
            let kana_user = user_scorer.score(reading, reading);
            let kana_score = kana_user * USER_SCORE_WEIGHT + KANA_CANDIDATE_BASE_SCORE;
            let insert_pos = entries
                .iter()
                .position(|e| score(e.borrow()) < kana_score)
                .unwrap_or(candidates.len());
            candidates.insert(insert_pos, reading.to_string());
        }
        candidates
    }

    /// Trigger background LLM reranking for the current conversion state.
    /// Results are stored in `llm_rerank_result` and can be applied later.
    fn trigger_llm_rerank(&self) {
        let state = match self.conversion.as_ref() {
            Some(s) => s,
            None => return,
        };

        // Collect segment info needed for background scoring. Snapshot each
        // candidate's user-learning score here (we're on the engine thread and
        // can lock the scorer); the rerank itself runs on a background thread
        // and uses the magnitude directly, so repeated selections keep adding
        // weight instead of saturating once the surface reaches rank 0.
        let seg_info: Vec<(String, Vec<(String, f64)>)> = {
            let user_scorer = self.shared.user_scorer.lock_recover();
            state
                .segments
                .iter()
                .map(|seg| {
                    let scored_candidates = seg
                        .candidates
                        .iter()
                        .map(|s| (s.clone(), user_scorer.score(&seg.reading, s)))
                        .collect();
                    (seg.reading.clone(), scored_candidates)
                })
                .collect()
        };
        // Per segment: does the dictionary itself (raw frequency, before the
        // engine's surface adjustments) rank the kana spelling first? See
        // KANA_TOP_KEEP_BONUS.
        let dict_kana_top: Vec<bool> = {
            let dict = self.shared.dictionary.read_recover();
            state
                .segments
                .iter()
                .map(|seg| {
                    dict.lookup(&seg.reading)
                        .first()
                        .is_some_and(|e| e.surface == seg.reading)
                })
                .collect()
        };

        let shared = self.shared.clone();
        let result_slot = self.llm_rerank_result.clone();
        // Clone the inflight flag into the worker so a panic path can clear
        // it — otherwise `rerank_inflight` stays latched and the frontend
        // wastes ~2 s polling for a result that will never arrive.
        let inflight = self.rerank_inflight.clone();
        let generation = self.rerank_generation.clone();

        // Bump the rerank epoch: this is a new pass, and any earlier pass's
        // late-arriving result / panic must not touch our slot or inflight
        // flag. Capture the fresh generation into the worker so it can gate
        // its slot-store and panic path on the pass still being current.
        let my_gen = generation.fetch_add(1, Ordering::AcqRel) + 1;

        // Clear previous result and mark a pass in flight (cleared when applied).
        *result_slot.lock_recover() = None;
        inflight.store(true, Ordering::Relaxed);

        thread::spawn(move || {
            // Catch any panics to prevent crashing the IBus process
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut llm = shared.llm.lock_recover();
                // Drain any commits that hit us mid-worker and were
                // deferred by `update_llm_context_or_defer` — Devin
                // PR #3 #3. Must run before we snapshot context so
                // the deferred texts join this pass's scoring window
                // (or at least the next one, if we snapshot right
                // after).
                shared.drain_pending_llm_context(&mut llm);
                let committed_context = llm.context().to_string();
                // Skip the whole pass when the scorer is in its failure
                // cooldown: every score() call would return the neutral
                // fallback and, mixed with any successful score, would
                // reorder candidates arbitrarily. Keeping dictionary order
                // is a strictly better answer than a half-informed shuffle
                // (Devin 2026-08-30 #12).
                if !llm.is_scorer_available() {
                    log::debug!(
                        "LLM rerank skipped: scorer unavailable (cooldown active) — keeping dictionary order",
                    );
                    return seg_info
                        .iter()
                        .map(|(reading, candidates)| {
                            (
                                reading.clone(),
                                candidates.iter().map(|(s, _)| s.clone()).collect(),
                            )
                        })
                        .collect::<Vec<(String, Vec<String>)>>();
                }
                // running_context accumulates chosen candidates as we go through segments.
                // Start empty — committed_context is passed separately to score_with_context.
                let mut preceding_text = String::new();

                const LLM_RERANK_TOP_N: usize = 5;
                // Weight on the user-learning magnitude. The user score
                // saturates at 1.0 (~20 selections; ~0.23 at one), so a fully
                // learned surface adds up to this much — chosen so it can
                // overcome the LLM's max swing (0.6 * 0.6 = 0.36) when the user
                // has deliberately reinforced a reading, while a single
                // selection only nudges near-ties.
                const USER_LEARNING_WEIGHT: f64 = 0.5;
                // When the dictionary's own top entry for a segment is the
                // kana spelling itself (なる Verb 7405 over 鳴る 2888, ない
                // over 無い …), that is the function-word / 補助動詞 use.
                // With little context (input starting にな…) the LLM tends
                // to flip it to a kanji homograph (に鳴る), so the kana top
                // keeps a small edge; user learning still overrides it.
                const KANA_TOP_KEEP_BONUS: f64 = 0.15;
                // Wall-clock cap on the whole rerank pass. Per-request
                // timeouts already bound each HTTP call at 1.5 s, but a
                // multi-segment conversion (say 5 segments × 5 candidates)
                // would amplify that to 37.5 s of a bg thread holding
                // the LLM lock — long enough that the *next* keystroke's
                // rerank waits behind it. Match the frontend's own poll
                // budget (~2 s in IBus spawn_rerank_refresh / Fcitx5
                // scheduleRerankRefresh) so we never linger past what
                // the UI is willing to wait for. When the deadline
                // passes we keep remaining segments in original
                // candidate order (partial rerank) rather than dropping
                // them — dictionary-derived candidates are still valid.
                const RERANK_TOTAL_BUDGET: Duration = Duration::from_millis(1800);
                let deadline = Instant::now() + RERANK_TOTAL_BUDGET;
                let mut reranked_segments: Vec<(String, Vec<String>)> = Vec::new();

                for (seg_idx, (reading, candidates)) in seg_info.iter().enumerate() {
                    let kana_is_dict_top = dict_kana_top.get(seg_idx).copied().unwrap_or(false);
                    // A per-segment score() failure inside score_by_logprob
                    // arms the cooldown; from that point the scorer would
                    // hand back the neutral fallback for every remaining
                    // segment. Stop reranking once that happens so the
                    // subsequent segments stay in their dictionary order
                    // instead of getting silently shuffled by a mix of real
                    // and fallback scores.
                    if !llm.is_scorer_available() {
                        log::debug!(
                            "LLM rerank halted mid-pass at segment '{}' — scorer unavailable, keeping dictionary order for remaining",
                            reading,
                        );
                        preceding_text.push_str(&candidates[0].0);
                        reranked_segments.push((
                            reading.clone(),
                            candidates.iter().map(|(s, _)| s.clone()).collect(),
                        ));
                        continue;
                    }
                    if Instant::now() >= deadline {
                        log::debug!(
                            "LLM rerank budget spent ({}ms) — segment '{}' and remaining kept in original order",
                            RERANK_TOTAL_BUDGET.as_millis(),
                            reading,
                        );
                        preceding_text.push_str(&candidates[0].0);
                        reranked_segments.push((
                            reading.clone(),
                            candidates.iter().map(|(s, _)| s.clone()).collect(),
                        ));
                        continue;
                    }
                    if candidates.len() > 1 && reading.chars().count() >= 2 {
                        let rerank_count = candidates.len().min(LLM_RERANK_TOP_N);
                        // Context = committed text + preceding segments' chosen candidates
                        let context = format!("{}{}", committed_context, preceding_text);
                        // Score each candidate imperatively so we can break on
                        // the wall-clock deadline. Without an inner check, a
                        // hung llama-server let one segment run all 5
                        // top-N HTTP calls (each up to 1.5 s per-request
                        // timeout) — ~7.5 s while holding shared.llm.
                        // The top-of-loop deadline only fires at segment
                        // boundaries, so it was useless for a single-segment
                        // conversion. Check between candidates so the pass
                        // exits at most one 1.5 s HTTP hang past the deadline.
                        let mut top_with_scores: Vec<(usize, f64)> =
                            Vec::with_capacity(rerank_count);
                        let mut budget_hit = false;
                        let mut scorer_lost = false;
                        for i in 0..rerank_count {
                            if Instant::now() >= deadline {
                                budget_hit = true;
                                break;
                            }
                            let (surface, user) = &candidates[i];
                            let llm_score = Self::rerank_llm_score(reading, surface, || {
                                llm.score_with_context(&context, surface)
                            });
                            // A mid-loop score() that armed the cooldown
                            // means every remaining candidate for this
                            // segment would return the neutral fallback,
                            // ranking real scores against a placeholder.
                            // Discard the partial and let the segment fall
                            // through to dictionary order.
                            if !llm.is_scorer_available() {
                                scorer_lost = true;
                                break;
                            }
                            let rank_base =
                                1.0 - (i as f64 / rerank_count as f64) * RERANK_RANK_DECAY;
                            let kana_keep = if i == 0 && kana_is_dict_top && surface == reading {
                                KANA_TOP_KEEP_BONUS
                            } else {
                                0.0
                            };
                            let combined = rank_base * RERANK_RANK_WEIGHT
                                + llm_score * RERANK_LLM_WEIGHT
                                + user * USER_LEARNING_WEIGHT
                                + kana_keep;
                            top_with_scores.push((i, combined));
                        }
                        if scorer_lost {
                            log::debug!(
                                "LLM rerank aborted mid-segment '{}' — scorer entered cooldown, keeping dictionary order",
                                reading,
                            );
                            preceding_text.push_str(&candidates[0].0);
                            reranked_segments.push((
                                reading.clone(),
                                candidates.iter().map(|(s, _)| s.clone()).collect(),
                            ));
                            continue;
                        }
                        if budget_hit {
                            // Partial scores would order this segment
                            // against candidates that were never scored.
                            // Keep the original dictionary order and let
                            // subsequent segments fall through the
                            // top-of-loop deadline check.
                            log::debug!(
                                "LLM rerank budget spent mid-segment '{}' — keeping original order",
                                reading,
                            );
                            preceding_text.push_str(&candidates[0].0);
                            reranked_segments.push((
                                reading.clone(),
                                candidates.iter().map(|(s, _)| s.clone()).collect(),
                            ));
                            continue;
                        }
                        top_with_scores.sort_by(|a, b| {
                            b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
                        });

                        let mut reranked: Vec<String> = top_with_scores
                            .iter()
                            .map(|(idx, _)| candidates[*idx].0.clone())
                            .collect();
                        reranked
                            .extend(candidates[rerank_count..].iter().map(|(s, _)| s.clone()));

                        log::debug!(
                            "LLM rerank segment '{}': top='{}'",
                            reading,
                            reranked[0],
                        );

                        preceding_text.push_str(&reranked[0]);
                        reranked_segments.push((reading.clone(), reranked));
                    } else {
                        preceding_text.push_str(&candidates[0].0);
                        reranked_segments.push((
                            reading.clone(),
                            candidates.iter().map(|(s, _)| s.clone()).collect(),
                        ));
                    }
                }

                reranked_segments
            }));

            // Gate slot-store and panic-recovery on the pass still being
            // current. Without this check, an old worker that outlived its
            // trigger could either (a) overwrite a newer pass's result in
            // the slot (later discarded by the alignment guard, leaving
            // `rerank_inflight` latched at true), or (b) clear
            // `rerank_inflight` on panic while a newer pass is still
            // running — the frontend then stops polling and misses the
            // valid result.
            let current_gen = generation.load(Ordering::Acquire);
            if current_gen != my_gen {
                log::debug!(
                    "LLM rerank pass {} superseded by {} — dropping result",
                    my_gen,
                    current_gen,
                );
                return;
            }
            match result {
                Ok(reranked) => {
                    let mut slot = result_slot.lock_recover();
                    // Re-check under the slot lock: a trigger could have fired
                    // between the load above and here. Tagging the result with
                    // `my_gen` lets `apply_llm_rerank` drop it silently if it
                    // has been superseded before the frontend picks it up.
                    if generation.load(Ordering::Acquire) == my_gen {
                        *slot = Some((my_gen, reranked));
                        log::info!("LLM background reranking complete");
                    } else {
                        log::debug!(
                            "LLM rerank pass {} superseded before store — dropping result",
                            my_gen,
                        );
                    }
                }
                Err(_) => {
                    log::warn!("LLM background reranking panicked, discarding results");
                    // Without this, `rerank_inflight` stays true until the
                    // next conversion overwrites it, so the current pass's
                    // poll-refresh loop burns ~2 s waiting for a result the
                    // panicked thread will never produce.
                    //
                    // Generation guard: only clear the inflight flag while
                    // we are still the current pass. Without the re-check
                    // under the (implicit) generation ordering, an older
                    // panicked worker could clear a newer pass's flag —
                    // the current-gen check at line 1387 gates the whole
                    // arm, but a `trigger_llm_rerank` firing between that
                    // load and this store can still race. Re-load under
                    // the slot lock (mirror of the Ok arm) so a newer
                    // pass's inflight stays true (Fable-5 review D-group
                    // #14 residue).
                    let slot = result_slot.lock_recover();
                    if generation.load(Ordering::Acquire) == my_gen {
                        inflight.store(false, Ordering::Relaxed);
                    } else {
                        log::debug!(
                            "LLM rerank pass {} panicked but superseded before clear — leaving inflight alone",
                            my_gen,
                        );
                    }
                    drop(slot);
                }
            }
        });
    }

    /// Apply LLM reranking results if available.
    /// Returns true if candidates were updated.
    pub fn apply_llm_rerank(&mut self) -> bool {
        let reranked = {
            let mut slot = self.llm_rerank_result.lock_recover();
            slot.take()
        };

        let (result_gen, reranked) = match reranked {
            // No result yet — leave `rerank_inflight` set so the frontend keeps
            // polling for the pass that is still running.
            Some(pair) => pair,
            None => return false,
        };

        // Drop a result whose pass has been superseded by a newer trigger /
        // commit / cancel. `rerank_inflight` here belongs to whichever pass is
        // current — leave it alone so the frontend keeps polling for that one
        // (or the invalidation already cleared it).
        let current_gen = self.rerank_generation.load(Ordering::Acquire);
        if result_gen != current_gen {
            log::debug!(
                "Discarding superseded LLM rerank result (gen {} vs current {})",
                result_gen,
                current_gen,
            );
            return false;
        }

        let state = match self.conversion.as_mut() {
            Some(s) => s,
            None => {
                // No active conversion to apply to; the pass is moot.
                self.rerank_inflight.store(false, Ordering::Relaxed);
                return false;
            }
        };

        // Defensive: with the generation gate above, a mismatched segmentation
        // shouldn't reach here (any state change that alters bunsetsu
        // boundaries bumps the generation). Keep the alignment check as a
        // safety net; a mismatch now means an assumption above is wrong, not
        // that the pass merely predates a resize.
        let aligned = reranked.len() == state.segments.len()
            && reranked
                .iter()
                .zip(state.segments.iter())
                .all(|((reading, _), seg)| *reading == seg.reading);
        if !aligned {
            log::debug!("Discarding LLM rerank result with mismatched segmentation");
            return false;
        }

        // We consumed a matching background result; the pass is no longer in flight.
        self.rerank_inflight.store(false, Ordering::Relaxed);

        let mut updated = false;
        for (seg, (_, new_candidates)) in state.segments.iter_mut().zip(reranked.into_iter()) {
            // Don't override if user already manually selected a candidate
            if seg.user_selected {
                continue;
            }
            if seg.candidates != new_candidates {
                seg.candidates = new_candidates;
                seg.selected = 0;
                updated = true;
            }
        }
        if updated {
            log::info!("LLM reranking applied to conversion state");
        }
        updated
    }

    /// Check if LLM reranking results are ready (non-blocking).
    pub fn has_llm_rerank_result(&self) -> bool {
        self.llm_rerank_result.lock_recover().is_some()
    }

    /// True while a background rerank pass is outstanding (triggered but its
    /// result not yet applied). Frontends poll this to decide whether to keep
    /// waiting for a display refresh.
    pub fn rerank_inflight(&self) -> bool {
        self.rerank_inflight.load(Ordering::Relaxed)
    }

    /// Current rerank epoch. Frontends can snapshot this before scheduling a
    /// refresh emit and re-check it right before repainting — a bump between
    /// the two (from a commit / cancel that fired while the refresh was
    /// polling) means the conversion is gone and the pending emit would leave
    /// a mode=1 ghost preedit on screen.
    pub fn rerank_generation(&self) -> u64 {
        self.rerank_generation.load(Ordering::Acquire)
    }

    /// Bump the rerank epoch and clear the pending-result slot / inflight
    /// flag. Called from commit / cancel paths so any late-arriving worker
    /// result is dropped and the frontend stops polling for a pass that is
    /// no longer meaningful. `trigger_llm_rerank` does the equivalent inline
    /// (bump + clear slot) but leaves `inflight=true` for the new pass.
    fn invalidate_rerank_state(&self) {
        self.rerank_generation.fetch_add(1, Ordering::AcqRel);
        *self.llm_rerank_result.lock_recover() = None;
        self.rerank_inflight.store(false, Ordering::Relaxed);
    }

    /// LLM score to use for a candidate during reranking.
    ///
    /// Plain-kana candidates (surface == reading) are the explicit fallback,
    /// not an LLM-preferred conversion. The model systematically over-rates a
    /// bare-kana continuation (it's always a plausible next token), which would
    /// let きょう/はし beat 今日/橋. Neutralize the LLM term for the kana form so
    /// it can only win on frequency/position or deliberate user learning (the
    /// user-magnitude term in the combine is untouched).
    fn rerank_llm_score(reading: &str, surface: &str, score: impl FnOnce() -> f64) -> f64 {
        if surface == reading {
            crate::core::llm::NEUTRAL_SCORE
        } else {
            score()
        }
    }

    /// Compute effective score combining dictionary frequency, user learning,
    /// and surface-form adjustments.
    fn effective_score_with(user_scorer: &UserScorer, reading: &str, entry: &DictionaryEntry) -> f64 {
        let freq_norm = (entry.frequency as f64) / FREQUENCY_SCALE;
        let user = user_scorer.score(reading, &entry.surface);

        // Surface-form adjustments to correct IPADIC frequency biases
        let surface_adj = Self::surface_adjustment(reading, &entry.surface, entry.pos);

        freq_norm + user * USER_SCORE_WEIGHT + surface_adj
    }

    /// Adjustment based on surface form characteristics.
    /// Returns a bonus (positive) or penalty (negative) added to the effective score.
    fn surface_adjustment(reading: &str, surface: &str, pos: PartOfSpeech) -> f64 {
        // Katakana-only surfaces are rarely the desired conversion in normal text.
        // e.g. イイ(いい), テキ(てき), タイ(たい) — demote significantly.
        let all_katakana = !surface.is_empty()
            && surface.chars().all(|c| is_katakana(c) || c == 'ー');
        if all_katakana && surface != reading {
            return KATAKANA_ONLY_PENALTY;
        }

        // If surface exactly matches reading (kana-only), give a small boost
        // for functional words — they are often the correct choice.
        // e.g. これ, それ, いる, する, いい
        if surface == reading {
            return match pos {
                PartOfSpeech::Particle | PartOfSpeech::Auxiliary => {
                    // Bonus only for lone functional words (は, の, から,
                    // まで, です …). Synthetic Noun+Particle compounds
                    // inherit Particle POS via merge_affix_compounds, and
                    // their kana Cartesian entry (そら+に=そらに 4288)
                    // would otherwise outrank the kanji version (空+に=
                    // 空に 5000) by +0.2, sending 「そらに」→「そらに」
                    // instead of 「空に」. 3+ char readings are almost
                    // always compound merges, never lone particles.
                    if reading.chars().count() <= LONE_FUNCTION_WORD_MAX_CHARS {
                        KANA_FUNCTION_WORD_BONUS
                    } else {
                        0.0
                    }
                }
                PartOfSpeech::Verb | PartOfSpeech::Adjective | PartOfSpeech::Adverb => {
                    KANA_PREDICATE_BONUS
                }
                PartOfSpeech::Noun => KANA_NOUN_BONUS, // pronouns are Noun
                _ => 0.0,
            };
        }

        0.0
    }

    /// AI segmentation filter: generate alternative segmentations and pick the best.
    ///
    /// Uses a two-stage scoring approach:
    /// 1. Heuristic score based on dictionary frequency and segment quality (always available)
    /// 2. LLM score for naturalness check (when available, used as tiebreaker)
    ///
    /// Returns `(chosen, heuristic_only)`:
    /// - `chosen` is the segmentation actually used downstream.
    /// - `heuristic_only` is what the DP would output *without* LLM
    ///   tiebreak. It equals `chosen` unless the LLM vetoed the top
    ///   heuristic pick and reverted to base. `start_conversion` uses
    ///   it for the learned-layout self-clean comparison so the
    ///   forget decision doesn't flip with llama-server state
    ///   (bug [8] in Fable-5 review 2026-08-31).
    fn filter_segmentation(
        &self,
        base_segments: Vec<Segment>,
        kana: &str,
        dict: &Dictionary,
    ) -> (Vec<Segment>, Vec<Segment>) {
        // Skip if too few segments to have meaningful alternatives
        if base_segments.len() <= 1 {
            let clone = base_segments.clone();
            return (base_segments, clone);
        }

        let alternatives = self.generate_alternative_segmentations(&base_segments, kana, dict);
        if alternatives.len() <= 1 {
            let clone = base_segments.clone();
            return (base_segments, clone);
        }

        // Score each alternative with heuristic
        let mut scored: Vec<(usize, f64)> = alternatives
            .iter()
            .enumerate()
            .map(|(i, alt)| (i, Self::score_segmentation_heuristic(alt)))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // The heuristic-only pick — what DP would output with LLM off.
        // Kept as a separate return so self-clean stays deterministic
        // regardless of llama-server state (bug [8]).
        let heuristic_only_idx = scored[0].0;

        // If the top heuristic candidate differs from base, try LLM as tiebreaker
        let heuristic_best = scored[0].0;
        let mut chosen_idx = heuristic_best;
        if heuristic_best != 0 {
            // Try LLM scoring on the top 2 candidates for final decision.
            // Both calls must produce a real signal — the LlmScorer
            // is_available contract flips false the moment a request
            // fails, and comparing a real score against the neutral 0.5
            // fallback would let one transient HTTP error tip the
            // segmentation choice arbitrarily (Devin PR #6 7th round #2).
            if let Ok(llm) = self.shared.llm.try_lock() {
                // Total wall-clock budget for the two blocking HTTP
                // scoring calls. `http_scorer::SCORE_GLOBAL_TIMEOUT`
                // caps each individual request at 1.5 s, so before
                // this deadline the tiebreak could stack up to ~3 s on
                // Space when llama-server was warm-but-slow (cold KV,
                // GPU driver swap) — Space blocks the frontend main
                // loop (bug [3] in Fable-5 review 2026-08-31). 250 ms
                // keeps the happy path (~50–100 ms per call) intact
                // while dropping the pathological case to at most one
                // stalled call plus a skip, not two stalled calls.
                //
                // This is a soft cap (Devin PR #7 [D4]): the per-call
                // 1.5 s HTTP ceiling still applies to any request
                // already in flight when the budget elapses, so the
                // absolute worst case is ~1.5 s in the frontend key
                // path (one stalled call, then skip). A hard cap
                // requires plumbing the deadline into HttpLlamaScorer,
                // which needs a trait signature change we defer here.
                let deadline = Instant::now() + SEGMENTATION_TIEBREAK_BUDGET;
                // Acquire two real scores or nothing — a partial reading
                // would compare a real logprob against the neutral 0.5
                // fallback and pick the wrong segmentation from a
                // transient HTTP hiccup. Collapsed into a single closure
                // so the acquire-score-check-score-check flow reads as
                // a linear pipeline (Fable-5 bug_005).
                let scores = (|| {
                    // Guard against a caller that entered the tiebreak
                    // late (e.g. a slow lock acquisition), so we skip
                    // before ever sending the first request when there
                    // is already no budget left (Devin PR #7 [D4]).
                    if !llm.is_scorer_available() || Instant::now() >= deadline {
                        return None;
                    }
                    let base = Self::score_segmentation_llm(&alternatives[0], &llm);
                    if !llm.is_scorer_available() {
                        return None;
                    }
                    // If the first call already blew the budget, fall
                    // back to heuristic instead of stacking a second
                    // blocking call on top (bug [3]).
                    if Instant::now() >= deadline {
                        log::debug!(
                            "Segmentation filter: tiebreak budget exhausted after first call; \
                             using heuristic best"
                        );
                        return None;
                    }
                    let best =
                        Self::score_segmentation_llm(&alternatives[heuristic_best], &llm);
                    if !llm.is_scorer_available() {
                        return None;
                    }
                    Some((base, best))
                })();
                if let Some((base_llm, best_llm)) = scores {
                    log::debug!(
                        "Segmentation filter LLM: base={:.3} '{}' vs best={:.3} '{}'",
                        base_llm,
                        Self::compose_top_candidates(&alternatives[0]),
                        best_llm,
                        Self::compose_top_candidates(&alternatives[heuristic_best]),
                    );
                    // Use LLM result only if it strongly disagrees
                    // (base scores much higher)
                    if base_llm > best_llm + SEGMENTATION_LLM_OVERRIDE_MARGIN {
                        log::info!(
                            "Segmentation filter: LLM overrode heuristic, keeping base"
                        );
                        chosen_idx = 0;
                    }
                } else {
                    log::debug!(
                        "Segmentation filter: scorer unavailable at some step; \
                         dropping LLM tiebreak"
                    );
                }
            }
            if chosen_idx != 0 {
                log::info!(
                    "Segmentation filter: changed from '{}' to '{}'",
                    Self::compose_top_candidates(&alternatives[0]),
                    Self::compose_top_candidates(&alternatives[heuristic_best]),
                );
            }
        }

        for (i, score) in &scored {
            log::debug!(
                "Segmentation filter: alt[{}] h_score={:.3} text='{}'",
                i,
                score,
                Self::compose_top_candidates(&alternatives[*i]),
            );
        }

        // chosen_idx / heuristic_only_idx are both indices into
        // alternatives (built above from the enumeration), so cloning
        // by index is always valid.
        let heuristic_only = alternatives[heuristic_only_idx].clone();
        let chosen = alternatives
            .into_iter()
            .nth(chosen_idx)
            .expect("chosen_idx is always a valid alternatives position");
        (chosen, heuristic_only)
    }

    /// Generate alternative segmentations by merging adjacent segment pairs.
    /// Returns a list where the first entry is always the original segmentation.
    fn generate_alternative_segmentations(
        &self,
        base: &[Segment],
        _kana: &str,
        dict: &Dictionary,
    ) -> Vec<Vec<Segment>> {
        let mut alternatives: Vec<Vec<Segment>> = vec![base.to_vec()];

        const MAX_ALTERNATIVES: usize = 8;

        // Find all valid merge positions (where merging produces a dictionary word)
        let mut valid_merges: Vec<usize> = Vec::new();
        for i in 0..base.len().saturating_sub(1) {
            let merged_reading = format!("{}{}", base[i].reading, base[i + 1].reading);
            if !dict.lookup(&merged_reading).is_empty() {
                valid_merges.push(i);
            }
        }

        // Try each single merge
        for &i in &valid_merges {
            if alternatives.len() >= MAX_ALTERNATIVES {
                break;
            }
            if let Some(alt) = Self::build_merged_segmentation(base, &[i], dict) {
                alternatives.push(alt);
            }
        }

        // Try greedy multi-merge: apply all non-overlapping merges left-to-right.
        // Two merges at positions i and j overlap if j == i+1 (both consume segment i+1).
        if valid_merges.len() >= 2 {
            let mut multi_merges: Vec<usize> = Vec::new();
            for &i in &valid_merges {
                // Skip if this position overlaps with the previous merge
                if let Some(&last) = multi_merges.last() {
                    if i <= last + 1 {
                        continue;
                    }
                }
                multi_merges.push(i);
            }
            if multi_merges.len() >= 2 && alternatives.len() < MAX_ALTERNATIVES {
                if let Some(alt) = Self::build_merged_segmentation(base, &multi_merges, dict) {
                    alternatives.push(alt);
                }
            }
        }

        // Try splitting segments that are 4+ chars (may contain two words)
        for i in 0..base.len() {
            if alternatives.len() >= MAX_ALTERNATIVES {
                break;
            }
            let reading_chars: Vec<char> = base[i].reading.chars().collect();
            if reading_chars.len() < 4 {
                continue;
            }

            // Try splitting at each internal position (prefer middle splits)
            let mid = reading_chars.len() / 2;
            let mut split_positions: Vec<usize> = (2..reading_chars.len() - 1).collect();
            split_positions.sort_by_key(|&p| (p as i32 - mid as i32).unsigned_abs());

            for p in split_positions {
                if alternatives.len() >= MAX_ALTERNATIVES {
                    break;
                }
                let left_reading: String = reading_chars[..p].iter().collect();
                let right_reading: String = reading_chars[p..].iter().collect();

                let left_entries = dict.lookup(&left_reading);
                let right_entries = dict.lookup(&right_reading);
                if left_entries.is_empty() || right_entries.is_empty() {
                    continue;
                }

                let mut alt: Vec<Segment> = Vec::with_capacity(base.len() + 1);
                alt.extend_from_slice(&base[..i]);
                alt.push(Segment {
                    reading: left_reading,
                    start: base[i].start,
                    len: p,
                    candidates: left_entries.into_iter().cloned().collect(),
                });
                alt.push(Segment {
                    reading: right_reading,
                    start: base[i].start + p,
                    len: reading_chars.len() - p,
                    candidates: right_entries.into_iter().cloned().collect(),
                });
                if i + 1 < base.len() {
                    alt.extend_from_slice(&base[i + 1..]);
                }
                alternatives.push(alt);
            }
        }

        alternatives
    }

    /// Build a segmentation by applying merges at the given positions.
    /// Positions must be sorted and non-overlapping.
    fn build_merged_segmentation(
        base: &[Segment],
        merge_positions: &[usize],
        dict: &Dictionary,
    ) -> Option<Vec<Segment>> {
        let merge_set: std::collections::HashSet<usize> = merge_positions.iter().copied().collect();
        let mut alt: Vec<Segment> = Vec::new();
        let mut i = 0;
        while i < base.len() {
            if merge_set.contains(&i) && i + 1 < base.len() {
                let merged_reading = format!("{}{}", base[i].reading, base[i + 1].reading);
                let entries = dict.lookup(&merged_reading);
                if entries.is_empty() {
                    return None;
                }
                alt.push(Segment {
                    reading: merged_reading,
                    start: base[i].start,
                    len: base[i].len + base[i + 1].len,
                    candidates: entries.into_iter().cloned().collect(),
                });
                i += 2; // skip merged pair
            } else {
                alt.push(base[i].clone());
                i += 1;
            }
        }
        Some(alt)
    }

    /// Heuristic score for segmentation quality.
    /// Prefers: fewer segments, higher word frequencies, longer matched words,
    /// and natural POS bigram transitions (via the dictionary's CONN table —
    /// same one the segmentation DP uses, so the filter and the DP agree on
    /// what "natural" means).
    fn score_segmentation_heuristic(segments: &[Segment]) -> f64 {
        if segments.is_empty() {
            return 0.0;
        }

        let mut score = 0.0;
        let total_chars: usize = segments.iter().map(|s| s.len).sum();
        let mut prev_pos: Option<PartOfSpeech> = None;

        for seg in segments {
            let top = seg.candidates.first();
            let top_freq = top.map(|c| c.frequency as f64).unwrap_or(UNKNOWN_SEGMENT_FREQUENCY);

            // Weighted frequency: longer segments contribute more (reward compound recognition)
            let weight = seg.len as f64 / total_chars as f64;
            score += weight * top_freq.ln();

            // Penalty for single-char non-particle segments (likely fragmented)
            if seg.len == 1 {
                let is_particle = top
                    .map(|c| matches!(c.pos, PartOfSpeech::Particle | PartOfSpeech::Auxiliary))
                    .unwrap_or(false);
                if !is_particle {
                    score -= FRAGMENT_PENALTY;
                }
            }

            // POS-bigram penalty using the dictionary CONN table.
            if let Some(top) = top {
                let conn = connection_cost(prev_pos, top.pos);
                score -= conn * CONNECTION_COST_WEIGHT;
                prev_pos = Some(top.pos);
            }
        }

        // Bonus for fewer segments (prefer cohesive segmentation)
        score -= segments.len() as f64 * PER_SEGMENT_PENALTY;

        score
    }

    /// Score a segmentation using LLM (naturalness check).
    fn score_segmentation_llm(segments: &[Segment], llm: &LlmEngine) -> f64 {
        let text = Self::compose_top_candidates(segments);
        llm.score_with_context(llm.context(), &text)
    }

    /// Compose text from the top candidate of each segment.
    fn compose_top_candidates(segments: &[Segment]) -> String {
        segments
            .iter()
            .map(|seg| {
                seg.candidates
                    .first()
                    .map(|c| c.surface.as_str())
                    .unwrap_or(&seg.reading)
            })
            .collect()
    }

    /// Re-lookup candidates for a segment after its reading changed.
    fn relookup_segment(&mut self, idx: usize) {
        let reading = match self.conversion.as_ref() {
            Some(state) => state.segments[idx].reading.clone(),
            None => return,
        };
        let dict = self.shared.dictionary.read_recover();
        // Use candidates_for_unit (not a flat lookup) so a manually resized
        // boundary that glues a particle onto an adjacent word still yields real
        // word candidates instead of collapsing to bare kana.
        let entries = dict.candidates_for_unit(&reading);
        let user_scorer = self.shared.user_scorer.lock_recover();
        let candidates = Self::rank_candidates(&user_scorer, &reading, entries, |e| {
            Self::effective_score_with(&user_scorer, &reading, e)
        });
        drop(user_scorer);
        if let Some(state) = self.conversion.as_mut() {
            state.segments[idx].candidates = candidates;
            state.segments[idx].selected = 0;
            // Clear user_selected so a candidate the user cycled to BEFORE
            // resize does not travel with the boundary change into the new
            // reading. Without this, commit_conversion records a phantom
            // learn against a surface the user never picked for the new
            // reading (bug [1] in Fable-5 review 2026-08-31), and
            // apply_llm_rerank would skip the resized bunsetsu because
            // it still looks user-locked despite the reset comment on
            // resize_segment saying otherwise.
            state.segments[idx].user_selected = false;
        }
    }

    /// Re-lookup the segment at `idx`, splitting it into separate bunsetsu when
    /// a resize has glued a particle onto an adjacent word so its reading now
    /// spans more than one bunsetsu (e.g. "がふる" = が + 降る). Splitting keeps
    /// each piece independently selectable instead of fusing them into one
    /// inseparable chunk. Falls back to a plain in-place relookup when the
    /// reading is a single bunsetsu (incl. genuine Noun+Particle units like
    /// "はしを", which the segmenter keeps merged).
    fn relookup_or_split_segment(&mut self, idx: usize) {
        let reading = match self.conversion.as_ref() {
            Some(state) => state.segments[idx].reading.clone(),
            None => return,
        };
        let subs = {
            let dict = self.shared.dictionary.read_recover();
            dict.segment(&reading)
        };
        if subs.len() < 2 {
            self.relookup_segment(idx);
            return;
        }
        let base_start = match self.conversion.as_ref() {
            Some(state) => state.segments[idx].start,
            None => return,
        };
        // Build a SegmentState per sub-bunsetsu (mirrors the auto path) and
        // shift each to the glued segment's absolute kana offset. Leave
        // user_selected = false (build_segment_states default) so the freshly
        // split bunsetsu remain eligible for LLM context reranking.
        let mut new_states = self.build_segment_states(&subs);
        for st in &mut new_states {
            st.start += base_start;
        }
        if let Some(state) = self.conversion.as_mut() {
            state.segments.splice(idx..=idx, new_states);
        }
    }

}

/// Return value from `ConversionEngine::process_key`. The dispatcher
/// discards it — `preedit()` provides the same information — but the
/// two variants stay for the `process_key_buffering`/`_produces_kana`
/// tests which pattern-match on them as a state-machine smoke check.
#[derive(Debug, Clone)]
pub enum EngineAction {
    /// Key was buffered (incomplete romaji). Contains current preedit.
    Buffering(String),
    /// Preedit text was updated (kana produced). Contains current preedit.
    UpdatePreedit(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::chars::contains_kanji;

    /// Regression (hermetic): resizing a segment boundary so a particle is
    /// pushed onto an adjacent word must split the pair back into separate
    /// bunsetsu, each independently selectable — not fuse them into one
    /// inseparable chunk. Earlier, `relookup_segment` did a flat `dict.lookup`
    /// on the multi-token reading (e.g. "がふる"), which collapsed to bare kana
    /// (fixed in bf15e50 by composing a "が降る" candidate); but that left the
    /// particle glued onto the verb as a single segment. Now the receiving
    /// segment is re-segmented into bunsetsu (あめ | が | 降る). Drives the real
    /// engine through the resize → relookup → split path.
    #[test]
    fn resize_splits_particle_off_adjacent_word() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        // Default bunsetsu: seg0="あめが", seg1="ふる". Shrink seg0 so its last
        // char (the particle が) is pushed onto the following verb. The glued
        // reading "がふる" must be split into が | ふる, not kept as one chunk.
        engine.resize_segment(-1);
        let segs = engine.conversion_state().unwrap().segments.clone();

        // No segment should carry the fused multi-token reading.
        assert!(
            segs.iter().all(|s| s.reading != "がふる"),
            "particle stayed glued onto the verb as one chunk: {:?}",
            segs.iter().map(|s| &s.reading).collect::<Vec<_>>(),
        );
        let readings: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
        assert_eq!(
            readings,
            vec!["あめ", "が", "ふる"],
            "resize should split into independent bunsetsu",
        );
        // The verb bunsetsu still offers its kanji candidate (降る), and the
        // particle is its own selectable segment.
        let verb = segs.last().unwrap();
        assert!(
            verb.candidates.iter().any(|c| contains_kanji(c)),
            "verb segment '{}' offered no word candidate: {:?}",
            verb.reading,
            verb.candidates,
        );
    }

    /// Regression (hermetic): the bare verb する must default to hiragana, not the
    /// slangy katakana スる. スる (ス + hiragana る) is mixed-kana so it dodged the
    /// all-katakana demotion in surface_adjustment; PRIORITY_OVERRIDES demotes スる
    /// and lifts する so build_segment_states ranks する first.
    #[test]
    fn suru_defaults_to_hiragana_not_katakana() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "suru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let seg = &engine.conversion_state().unwrap().segments[0];
        assert_eq!(seg.reading, "する");
        assert_eq!(
            seg.candidates.first().map(String::as_str),
            Some("する"),
            "する should default to hiragana, got {:?}",
            seg.candidates.iter().take(4).collect::<Vec<_>>(),
        );
        assert_ne!(seg.candidates.first().map(String::as_str), Some("スる"));
    }

    /// Regression (hermetic): a manual resize must re-trigger the background LLM
    /// rerank and must NOT lock the touched bunsetsu as `user_selected` — a
    /// boundary change is not a surface choice, so the LLM may still reorder
    /// their candidates by context. (Previously resize set user_selected=true,
    /// which `apply_llm_rerank` skips, so context reranking never reached a
    /// resized segment.)
    #[test]
    fn resize_retriggers_rerank_and_leaves_segments_rerankable() {
        use std::time::{Duration, Instant};

        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        assert!(engine.rerank_inflight(), "start_conversion should trigger a rerank");

        // Drain the initial pass so we can observe the resize re-trigger cleanly.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.has_llm_rerank_result() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        engine.apply_llm_rerank();
        assert!(!engine.rerank_inflight(), "applying the result clears the inflight flag");

        engine.resize_segment(-1);
        assert!(engine.rerank_inflight(), "resize should re-trigger the rerank");
        let segs = &engine.conversion_state().unwrap().segments;
        assert!(
            segs.iter().all(|s| !s.user_selected),
            "resized/split bunsetsu must stay rerank-eligible (user_selected=false)",
        );
    }

    /// Regression (bug [1] in Fable-5 review 2026-08-31): cycling a
    /// candidate on a segment and THEN resizing the boundary must not
    /// carry the `user_selected` flag onto the new (resized) reading.
    /// If it did, `commit_conversion` would fire `user_scorer.record()`
    /// against a surface the user never picked for the new reading —
    /// silently planting a permanent learning entry that would then
    /// bias future conversions of an unrelated word.
    #[test]
    fn resize_after_cycle_does_not_learn_stale_surface() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();

        // Default: seg0="あめが", seg1="ふる". Cycle a candidate on seg0
        // so it gets marked user_selected=true, then shrink to change
        // the reading to "あめ". The user_selected flag must be cleared
        // (it applied to the OLD reading's surface, not the new one).
        engine.cycle_candidate(1);
        assert!(
            engine.conversion_state().unwrap().segments[0].user_selected,
            "sanity: cycle_candidate should mark the segment user_selected",
        );
        engine.resize_segment(-1);

        let segs = &engine.conversion_state().unwrap().segments;
        assert_eq!(segs[0].reading, "あめ");
        assert!(
            !segs[0].user_selected,
            "resize into a new reading must clear the pre-resize user_selected flag; \
             leaving it set makes commit_conversion learn the stale surface",
        );
    }

    /// Regression (bug [2] in Fable-5 review 2026-08-31): committing a
    /// conversion whose initial layout came from a learned
    /// user_segmentations row (final==initial → user didn't re-adjust
    /// the layout this session) must still reinforce the row.
    /// Without the reinforcement, count stays at 1 forever and the
    /// MAX_USER_SEGMENTATIONS eviction (ORDER BY count ASC) becomes
    /// effectively FIFO, evicting daily-use entries before one-off
    /// recent ones.
    #[test]
    fn commit_reinforces_learned_layout_on_rehit() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        // Prime a learned layout: resize once and commit so the row
        // lands in the (memory-only, hermetic) user_scorer segmentation
        // map with the shrunk boundaries.
        engine.resize_segment(-1);
        let learned_kana = engine.conversion_state().unwrap().kana.clone();
        let learned_boundaries = boundaries_of(&engine.conversion_state().unwrap().segments);
        engine.commit_conversion();
        {
            let scorer = engine
                .shared
                .user_scorer
                .lock_recover();
            assert_eq!(
                scorer.lookup_segmentation(&learned_kana),
                Some(learned_boundaries.as_slice()),
                "sanity: first commit should have persisted the learned layout",
            );
        }

        // Re-type the same kana. The learned layout is applied at
        // start_conversion, so initial==final on commit. The commit
        // path must still call record_segmentation to bump the count.
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        assert!(
            engine.conversion_state().unwrap().initial_from_learned,
            "start_conversion should mark the state as learned-derived so \
             commit_conversion can reinforce it",
        );
        engine.commit_conversion();
        // The learned row is still present in memory (record_segmentation
        // replaces on conflict, so no eviction happens here). The bump
        // itself is only observable through the store's count column,
        // which is a real SQLite integration test; the invariant this
        // hermetic case pins is the trigger — that
        // `initial_from_learned` reaches commit_conversion truthfully.
        let scorer = engine
            .shared
            .user_scorer
            .lock_recover();
        assert_eq!(
            scorer.lookup_segmentation(&learned_kana),
            Some(learned_boundaries.as_slice()),
            "re-hit must leave the learned layout in place, not forget it",
        );
    }

    /// Regression (Devin PR #7 [R2-8]): the re-hit reinforcement must
    /// actually bump `user_segmentations.count` in SQLite, not just
    /// flip an in-memory flag. Runs the full conversion pipeline
    /// through a store-attached SharedCore, resizes to learn a
    /// segmentation, commits (count=1), then re-hits the same kana
    /// and commits again. `count` must reach ≥2 — with the pre-fix
    /// code it stayed at 1, so heavy-use entries would evict before
    /// one-off recent ones under MAX_USER_SEGMENTATIONS pressure
    /// (bug [2] in Fable-5 review 2026-08-31).
    #[test]
    fn commit_bumps_segmentation_count_on_rehit_store_backed() {
        use crate::core::store::DictStore;
        use std::sync::RwLock;
        use std::time::{SystemTime, UNIX_EPOCH};

        // Per-invocation temp dir so parallel `cargo test` processes
        // don't stomp on each other's SQLite (Devin PR #7 [R3-11]).
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "bonolith_test_segcount_rehit_{}_{}",
            std::process::id(),
            stamp
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dict.sqlite");
        let store = Arc::new(DictStore::open(&db_path).unwrap());

        // Build a store-attached SharedCore. Dictionary attaches the
        // store so its segmenter sees the same rows the scorer writes.
        let mut dict = Dictionary::new();
        dict.attach_store(store.clone());
        let user_scorer = crate::core::user_scorer::UserScorer::from_store(store.clone()).unwrap();
        let shared = Arc::new(SharedCore {
            dictionary: RwLock::new(dict),
            grammar: GrammarEngine::new(),
            llm: Mutex::new(LlmEngine::with_scorer(Box::new(
                crate::core::llm::MockScorer,
            ))),
            user_scorer: Mutex::new(user_scorer),
            store: Some(store.clone()),
            pending_llm_context: Mutex::new(Vec::new()),
        });
        let mut engine = ConversionEngine::with_shared(shared);

        // Prime a learned layout by resizing once and committing.
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        engine.resize_segment(-1);
        let learned_kana = engine.conversion_state().unwrap().kana.clone();
        engine.commit_conversion();
        let count_after_learn = store.segmentation_count(&learned_kana).unwrap();
        assert_eq!(
            count_after_learn,
            Some(1),
            "sanity: first commit persists count=1",
        );

        // Re-hit the same kana; commit again without changing the layout.
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        engine.commit_conversion();
        let count_after_rehit = store.segmentation_count(&learned_kana).unwrap();
        assert_eq!(
            count_after_rehit,
            Some(2),
            "re-hit commit must bump user_segmentations.count from 1 to 2 \
             so LRU eviction reflects real usage",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a background rerank from a superseded segmentation (e.g. one
    /// triggered before a resize / left-commit changed the bunsetsu boundaries)
    /// can finish late and be grabbed by a still-polling refresh task. Applying
    /// its candidate lists positionally onto the *current* layout corrupted the
    /// display (dropped / duplicated segments — 再現性→再性, …のですがですが).
    /// `apply_llm_rerank` must reject any result whose readings don't line up
    /// segment-for-segment, leave the conversion untouched, and keep the pass
    /// marked in flight so the matching result is still awaited.
    #[test]
    fn apply_rerank_rejects_stale_segmentation() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();

        // Drain the initial pass so the slot is empty and state is settled.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.has_llm_rerank_result() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        engine.apply_llm_rerank();

        let before: Vec<Vec<String>> = engine
            .conversion_state()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.candidates.clone())
            .collect();

        // Inject a stale result whose readings don't match the live layout.
        // Tag it with the current generation so the epoch gate lets it
        // through — the alignment guard is what's under test here.
        let cur_gen = engine.rerank_generation();
        *engine.llm_rerank_result.lock_recover() = Some((
            cur_gen,
            vec![(
                "ZZ-bogus-reading".to_string(),
                vec!["☃".to_string(), "☔".to_string()],
            )],
        ));
        engine.rerank_inflight.store(true, Ordering::Relaxed);

        assert!(
            !engine.apply_llm_rerank(),
            "a result from a different segmentation must not be applied",
        );
        assert!(
            engine.rerank_inflight(),
            "a discarded stale result leaves the pass in flight for the matching one",
        );

        let after: Vec<Vec<String>> = engine
            .conversion_state()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.candidates.clone())
            .collect();
        assert_eq!(
            before, after,
            "candidates must be untouched by a stale rerank result",
        );
    }

    /// Regression [23]: a learned segmentation whose boundaries now
    /// coincide with what the DP segmenter would produce on its own
    /// must be forgotten on the next start_conversion, so long-lived
    /// rows don't pile up and slow every engine start.
    ///
    /// "DP default" here means whatever `start_conversion` computes
    /// before the learned override runs — that's `segment_with_boost`
    /// piped through `filter_segmentation`, NOT a bare `dict.segment`.
    /// An earlier version of this test called `dict.segment` directly
    /// and matched only by coincidence; a future filter-side change
    /// would silently break the coupling. Drive one round of
    /// `start_conversion` with an empty scorer to snapshot the *real*
    /// DP boundaries, then seed them and re-enter to verify
    /// self-cleaning fires.
    #[test]
    fn learned_segmentation_matching_dp_is_forgotten() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());

        // Phase 1: run start_conversion with no learned row and
        // capture the real DP-default boundaries the engine uses.
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let dp_default = boundaries_of(&engine.conversion_state().unwrap().segments);
        engine.commit_conversion();
        // commit_conversion is safe on an all-DP layout —
        // record_segmentation only fires when final != initial.

        // Phase 2: seed that same layout as a learned segmentation.
        {
            let mut scorer = engine.shared.user_scorer.lock().unwrap();
            scorer.record_segmentation("あめがふる", dp_default.clone()).unwrap();
            assert!(
                scorer.lookup_segmentation("あめがふる").is_some(),
                "seed row must be present before the self-cleaning start_conversion",
            );
        }

        // Phase 3: trigger start_conversion again — the learned row
        // matches the DP default, so the self-cleaning arm retires it.
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let scorer = engine.shared.user_scorer.lock().unwrap();
        assert!(
            scorer.lookup_segmentation("あめがふる").is_none(),
            "learned == DP default row must be forgotten by start_conversion",
        );
    }

    /// Regression: a worker whose pass has been superseded (by a newer trigger
    /// or by commit / cancel) must not have its result applied. Without the
    /// generation gate, a late worker could overwrite a newer pass's slot; the
    /// alignment guard would then discard it silently but leave `rerank_inflight`
    /// latched at true, and the frontend would poll for a result that will
    /// never arrive.
    #[test]
    fn apply_rerank_drops_result_from_superseded_pass() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();

        // Snapshot the current generation, then simulate a follow-up trigger
        // that bumps it (as commit / cancel / resize would). A worker still
        // holding the earlier `stale_gen` must not be applied.
        let stale_gen = engine.rerank_generation();
        let live_segs: Vec<String> = engine
            .conversion_state()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.reading.clone())
            .collect();
        engine.rerank_generation.fetch_add(1, Ordering::AcqRel);

        // Inject the stale worker's result: readings match the live layout so
        // only the generation gate can catch it.
        let fake_result: LlmRerankResult = live_segs
            .iter()
            .map(|r| (r.clone(), vec![r.clone()]))
            .collect();
        *engine.llm_rerank_result.lock_recover() =
            Some((stale_gen, fake_result));
        engine.rerank_inflight.store(true, Ordering::Relaxed);

        assert!(
            !engine.apply_llm_rerank(),
            "a result tagged with a superseded generation must be dropped",
        );
        assert!(
            engine.rerank_inflight(),
            "dropping a superseded result must not clear inflight for the newer pass",
        );
    }

    /// Regression: commit_conversion must invalidate any in-flight rerank so a
    /// late worker's result cannot be applied to the (now-hidden) conversion.
    /// Without this, the IBus rerank-refresh task would see a fresh result,
    /// call `apply_llm_rerank`, and re-emit a mode=1 preedit — a ghost that
    /// auto-commits on focus loss (duplicate insertion).
    #[test]
    fn commit_conversion_invalidates_inflight_rerank() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        assert!(engine.rerank_inflight(), "start_conversion arms inflight");
        let pre_commit_gen = engine.rerank_generation();

        // Freeze a snapshot of the segment readings so we can inject a result
        // that would pass the alignment guard — only the generation gate (via
        // commit_conversion's invalidate) should keep it out.
        let live_segs: Vec<String> = engine
            .conversion_state()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.reading.clone())
            .collect();

        engine.commit_conversion().expect("commit succeeds");

        assert!(
            !engine.rerank_inflight(),
            "commit must clear inflight so refresh tasks stop polling",
        );
        assert!(
            engine.rerank_generation() > pre_commit_gen,
            "commit must bump the rerank epoch",
        );

        // A worker for the pre-commit pass finishes late and drops its result
        // into the slot. Apply must not touch anything.
        let stale: LlmRerankResult = live_segs
            .iter()
            .map(|r| (r.clone(), vec![r.clone()]))
            .collect();
        *engine.llm_rerank_result.lock_recover() =
            Some((pre_commit_gen, stale));

        assert!(
            !engine.apply_llm_rerank(),
            "a late pre-commit result must not be applied post-commit",
        );
    }

    /// Learning regression (hermetic): recording user selections must be able
    /// to promote a non-default but valid surface to top-1 through the *full*
    /// pipeline (build_segment_states ordering + background rerank), and must
    /// never demote it once learned. Deterministic under MockScorer, so it
    /// guards the user-learning weight in the rerank combine without a server.
    /// Replaces the old `learning_curve` probe, which hand-rolled the combine
    /// (a partial pipeline) instead of driving the real engine.
    #[test]
    fn learning_promotes_surface_to_top1() {
        // (reading, target) where `target` is a valid homophone that is *not*
        // the cold-start default (e.g. 飴 sits below 雨) — so any flip to it can
        // only come from the recorded user selections.
        let cases = [("はし", "橋"), ("きしゃ", "汽車"), ("あめ", "飴")];
        const MAX_N: u32 = 20;

        for (reading, target) in cases {
            let top1_after = |n: u32| -> String {
                let shared = SharedCore::new_hermetic();
                {
                    let mut user = shared.user_scorer.lock_recover();
                    for _ in 0..n {
                        user.record(reading, target).unwrap();
                    }
                }
                let mut engine = ConversionEngine::with_shared(shared);
                engine.append_raw(reading);
                if engine.start_conversion().is_none() {
                    return String::new();
                }
                // Drain the deterministic background rerank.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while !engine.has_llm_rerank_result() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                engine.apply_llm_rerank();
                engine
                    .conversion_state()
                    .map(|s| s.composed_text())
                    .unwrap_or_default()
            };

            let flip = (0..=MAX_N).find(|&n| top1_after(n) == target);
            assert!(
                flip.is_some(),
                "{reading} -> {target}: learning never promotes it to top-1 within N={MAX_N} (got {:?})",
                top1_after(MAX_N),
            );
            // Once learned, it must stay on top at higher N (no demotion).
            assert_eq!(
                top1_after(MAX_N),
                target,
                "{reading} -> {target}: not stable at N={MAX_N}",
            );
            eprintln!(
                "learning: {reading} -> {target} reaches top-1 at N={}",
                flip.unwrap(),
            );
        }
    }

    /// Hermetic guard for ひらがな固着: the plain-kana form (surface == reading)
    /// must get the neutral LLM score so a model that over-rates bare kana can't
    /// promote it, while kanji forms keep the model's real score. Deliberate
    /// user learning is applied separately in the combine and stays unaffected.
    #[test]
    fn rerank_neutralizes_plain_kana_llm_score() {
        // A scorer that loves bare kana (the real failure mode).
        let kana_loving = |_surface: &str| 0.9_f64;

        // Plain kana → neutral, regardless of what the model would say.
        let kana = ConversionEngine::rerank_llm_score("はし", "はし", || kana_loving("はし"));
        assert_eq!(kana, crate::core::llm::NEUTRAL_SCORE);

        // Kanji form → the model's real score is used.
        let kanji = ConversionEngine::rerank_llm_score("はし", "橋", || kana_loving("橋"));
        assert_eq!(kanji, 0.9);
    }

    #[test]
    fn process_key_buffering() {
        let mut engine = ConversionEngine::new();
        match engine.process_key('k') {
            EngineAction::Buffering(preedit) => assert_eq!(preedit, "k"),
            _ => panic!("expected Buffering"),
        }
    }

    #[test]
    fn process_key_produces_kana() {
        let mut engine = ConversionEngine::new();
        engine.process_key('k');
        match engine.process_key('a') {
            EngineAction::UpdatePreedit(preedit) => assert_eq!(preedit, "か"),
            _ => panic!("expected UpdatePreedit"),
        }
    }

    #[test]
    fn preedit_shows_buffer() {
        let mut engine = ConversionEngine::new();
        engine.process_key('k');
        assert_eq!(engine.preedit(), "k");
        engine.process_key('a');
        assert_eq!(engine.preedit(), "か");
        engine.process_key('n');
        assert_eq!(engine.preedit(), "かn");
    }

    /// Regression (bug_list_fable_5_review_2026-08-28 #4): Space on a
    /// mid-syllable buffer like "k" must not destroy the buffer. Before
    /// the fix, start_conversion flushed unconditionally, dropped "k",
    /// returned None, and the next 'a' produced "あ" instead of "か".
    /// The fix makes start_conversion a no-op precheck when output is
    /// empty and buffer isn't a lone "n".
    #[test]
    fn start_conversion_preserves_partial_buffer() {
        let mut engine = ConversionEngine::new();
        engine.process_key('k');
        assert_eq!(engine.preedit(), "k");
        assert!(
            engine.start_conversion().is_none(),
            "start_conversion should decline on empty output + partial buffer",
        );
        assert_eq!(
            engine.preedit(),
            "k",
            "start_conversion must not destroy the pending buffer",
        );
        // Next keystroke should still complete the syllable.
        engine.process_key('a');
        assert_eq!(engine.preedit(), "か");
    }

    /// Space + F9 must preserve typed case even when a pending buffer
    /// forces flush to invalidate raw_input. SIT (→ し + t pending)
    /// + Space + F9 must surface ＳＩＴ (fullwidth, case preserved) —
    /// not ＳＩ (case-lost, t-lost). Prior bug: `start_conversion`
    /// snapshotted raw_input AFTER flush, so the single-segment
    /// ConversionState always got None and F9 fell back to
    /// `form.apply(seg.reading)` which loses both case and pending
    /// spelling.
    #[test]
    fn start_conversion_preserves_raw_input_case() {
        let mut engine = ConversionEngine::new();
        for c in "SIT".chars() {
            engine.process_key(c);
        }
        // "SI" → し (exact), "T" left pending.
        assert_eq!(engine.preedit(), "しt");
        let state = engine
            .start_conversion()
            .expect("SIT should convert (し output + t pending)");
        assert_eq!(state.segments.len(), 1, "single-segment expected for し");
        assert_eq!(
            state.raw_input.as_deref(),
            Some("SIT"),
            "raw_input snapshot must survive flush of pending 't'",
        );
        // F9 (fullwidth romaji) picks up raw_input directly.
        let state = engine
            .convert_focused_to(KanaForm::FullwidthRomaji)
            .expect("F9 form swap should succeed");
        let seg = &state.segments[0];
        assert_eq!(
            seg.candidates[seg.selected], "ＳＩＴ",
            "F9 must produce fullwidth ＳＩＴ (case + pending preserved)",
        );
        // F10 (half-width romaji) mirrors the case-preserved path.
        let state = engine
            .convert_focused_to(KanaForm::Romaji)
            .expect("F10 form swap should succeed");
        let seg = &state.segments[0];
        assert_eq!(
            seg.candidates[seg.selected], "SIT",
            "F10 must produce case-preserved SIT",
        );
    }

    /// Fable-5 bug_002: SIT + Space + F9 + Enter + a used to produce
    /// ＳＩＴた (4 chars for one physical 'T' press) — the F9 candidate
    /// baked "T" into ＳＩＴ via raw_input, and then commit_conversion's
    /// `restore_buffer` re-injected the pending 't', so the next 'a'
    /// consumed it as "ta" = "た". Fix flags the pending buffer as
    /// already-consumed whenever raw_input carries it.
    #[test]
    fn sit_space_f9_enter_letter_does_not_double_pending() {
        let mut engine = ConversionEngine::new();
        for c in "SIT".chars() {
            engine.process_key(c);
        }
        assert_eq!(engine.preedit(), "しt");
        let state = engine.start_conversion().expect("SIT should convert");
        // Snapshot has 't' baked in, so flag must fire.
        assert_eq!(state.pending_from_romaji, "t");
        assert!(
            state.pending_consumed_in_kana,
            "raw_input snapshot covers pending 't' → flag must be true",
        );
        engine
            .convert_focused_to(KanaForm::FullwidthRomaji)
            .expect("F9 form swap");
        let commit = engine.commit_conversion().expect("commit");
        assert_eq!(commit, "ＳＩＴ", "F9 candidate commits");
        // The critical check: 'a' after commit must NOT combine with a
        // restored 't' into 'た'. It should produce 'あ' standalone.
        engine.process_key('a');
        assert_eq!(
            engine.preedit(),
            "あ",
            "next letter must not resurrect the pending consonant",
        );
    }

    /// A lone "n" in the buffer is the one case where flush produces
    /// kana — start_conversion still runs its full pipeline.
    #[test]
    fn start_conversion_flushes_lone_n() {
        let mut engine = ConversionEngine::new();
        engine.process_key('n');
        assert_eq!(engine.preedit(), "n");
        let state = engine.start_conversion().expect("lone n should convert to ん");
        assert!(!state.segments.is_empty());
    }

    /// "kyou" (きょう) — the single segment's top candidate should be
    /// the kanji "今日" (highest dictionary frequency + kanji preference).
    #[test]
    fn convert_basic() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().expect("start_conversion returned None");
        let seg = &state.segments[0];
        assert!(!seg.candidates.is_empty());
        assert_eq!(seg.candidates[0], "今日");
    }

    /// A multi-segment sentence produces at least one segment whose top
    /// candidate contains a kanji — the dictionary layer must find kanji
    /// candidates for the common words in "きょうはいいてんき".
    #[test]
    fn convert_sentence() {
        let mut engine = ConversionEngine::new();
        for ch in "kyouhaiitenki".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().expect("start_conversion returned None");
        let has_kanji = state.segments.iter().any(|s| {
            s.candidates.iter().any(|c| contains_kanji(c))
        });
        assert!(
            has_kanji,
            "expected kanji in some segment's candidates: {:?}",
            state.segments.iter().map(|s| &s.candidates).collect::<Vec<_>>()
        );
    }

    /// start_conversion returns None when there is nothing to convert.
    #[test]
    fn convert_empty() {
        let mut engine = ConversionEngine::new();
        assert!(engine.start_conversion().is_none());
    }

    /// Candidate lists must not contain duplicate surface strings.
    /// はやく carries IPADIC's 早く as both Noun 7500 (supplement) and Adverb 3494,
    /// and く carries 苦 as both Noun 3269 and Suffix 1482. Without the dedup pass
    /// in build_segment_states/relookup_segment the user sees the same kanji
    /// twice in the candidate window.
    #[test]
    fn candidates_are_deduped_by_surface() {
        let mut engine = ConversionEngine::new();
        for ch in "hayaku".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().expect("start_conversion returned None");
        for seg in &state.segments {
            let mut seen = std::collections::HashSet::new();
            for c in &seg.candidates {
                assert!(
                    seen.insert(c.clone()),
                    "duplicate candidate {c:?} in segment {:?}: {:?}",
                    seg.reading,
                    seg.candidates
                );
            }
        }
    }

    /// commit_conversion clears the composing state — preedit is empty
    /// afterwards.
    #[test]
    fn commit_resets_state() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        let committed_text = {
            let state = engine.start_conversion().expect("start_conversion returned None");
            state.segments[0].candidates[state.segments[0].selected].clone()
        };
        let committed = engine.commit_conversion().expect("commit_conversion returned None");
        assert_eq!(committed, committed_text);
        assert_eq!(engine.preedit(), "");
    }

    /// The raw kana "きょう" must not outrank the kanji "今日" in the
    /// candidate list — the dictionary + rerank layers preserve the
    /// standard "kanji first" ordering.
    #[test]
    fn kanji_ranked_above_kana() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().expect("start_conversion returned None");
        let candidates = &state.segments[0].candidates;
        let kana_pos = candidates.iter().position(|c| c == "きょう");
        let kanji_pos = candidates.iter().position(|c| c == "今日");
        if let (Some(kp), Some(kap)) = (kana_pos, kanji_pos) {
            assert!(kap < kp, "kanji should rank above kana");
        }
    }

    #[test]
    fn segment_conversion_basic() {
        let mut engine = ConversionEngine::new();
        for ch in "kyouhaiitenki".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().unwrap();
        assert!(state.segments.len() >= 3);
        let text = state.composed_text();
        assert!(!text.is_empty());
    }

    #[test]
    fn segment_move_focus() {
        let mut engine = ConversionEngine::new();
        for ch in "kyouhaiitenki".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let state = engine.move_focus(1).unwrap();
        assert_eq!(state.focus, 1);
        let state = engine.move_focus(-1).unwrap();
        assert_eq!(state.focus, 0);
    }

    #[test]
    fn segment_cycle_candidate() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let state = engine.conversion_state().unwrap();
        let first = state.segments[0].candidates[0].clone();
        let state = engine.cycle_candidate(1).unwrap();
        let second = state.segments[0].candidates[state.segments[0].selected].clone();
        assert_ne!(first, second);
    }

    #[test]
    fn segment_resize() {
        let mut engine = ConversionEngine::new();
        for ch in "kyouhaiitenki".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let orig_reading = engine.conversion_state().unwrap().segments[0].reading.clone();
        engine.resize_segment(1); // extend first segment by one char
        let new_reading = engine.conversion_state().unwrap().segments[0].reading.clone();
        assert_eq!(new_reading.chars().count(), orig_reading.chars().count() + 1);
    }

    #[test]
    fn segment_composed_text_and_ranges() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        let state = engine.conversion_state().unwrap();
        let ranges = state.segment_char_ranges();
        assert_eq!(ranges[0].0, 0);
        assert!(ranges.last().unwrap().1 > 0);
    }

    #[test]
    fn segmentation_filter_ryoukai_shimashita() {
        let mut engine = ConversionEngine::new();
        // Type "ryoukaisimashita" → りょうかいしました
        for ch in "ryoukaisimashita".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().unwrap();
        let readings: Vec<&str> = state.segments.iter().map(|s| s.reading.as_str()).collect();
        // The filter (even with MockScorer) should keep りょうかい as one segment
        assert!(
            readings.contains(&"りょうかい"),
            "Expected 'りょうかい' as a segment, got: {:?}",
            readings,
        );
    }

    #[test]
    fn segmentation_filter_multi_merge() {
        // Verify that the filter generates multi-merge alternatives
        // (merging non-overlapping segment pairs simultaneously)
        let engine = ConversionEngine::new();
        let dict = engine.shared.dictionary.read_recover();

        let base = vec![
            Segment {
                reading: "りょ".to_string(),
                start: 0,
                len: 2,
                candidates: dict.lookup("りょ").into_iter().cloned().collect(),
            },
            Segment {
                reading: "うかい".to_string(),
                start: 2,
                len: 3,
                candidates: dict.lookup("うかい").into_iter().cloned().collect(),
            },
            Segment {
                reading: "しま".to_string(),
                start: 5,
                len: 2,
                candidates: dict.lookup("しま").into_iter().cloned().collect(),
            },
            Segment {
                reading: "した".to_string(),
                start: 7,
                len: 2,
                candidates: dict.lookup("した").into_iter().cloned().collect(),
            },
        ];

        let alts = engine.generate_alternative_segmentations(&base, "りょうかいしました", &dict);
        let has_correct = alts.iter().any(|alt| {
            let readings: Vec<&str> = alt.iter().map(|s| s.reading.as_str()).collect();
            readings == vec!["りょうかい", "しました"]
        });
        assert!(has_correct, "Expected multi-merge alternative りょうかい+しました");
    }

    #[test]
    fn segmentation_filter_single_segment_passthrough() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().unwrap();
        // Single word — filter should pass through without change
        assert_eq!(state.segments.len(), 1);
        assert_eq!(state.segments[0].reading, "きょう");
    }

    #[test]
    fn f9_kana_conversion_fullwidth_romaji() {
        let mut engine = ConversionEngine::new();
        for ch in "tesuto".chars() {
            engine.process_key(ch);
        }
        assert_eq!(engine.preedit(), "てすと");

        // F9 = full-width romaji
        let state = engine.start_kana_conversion(KanaForm::FullwidthRomaji);
        assert!(state.is_some(), "start_kana_conversion(FullwidthRomaji) returned None");
        let state = state.unwrap();
        let composed = state.composed_text();
        assert_eq!(composed, "ｔｅｓｕｔｏ", "F9 should produce full-width romaji, got: {}", composed);
    }

    #[test]
    fn f10_kana_conversion_halfwidth_romaji() {
        let mut engine = ConversionEngine::new();
        for ch in "tesuto".chars() {
            engine.process_key(ch);
        }
        assert_eq!(engine.preedit(), "てすと");

        // F10 = half-width romaji
        let state = engine.start_kana_conversion(KanaForm::Romaji);
        assert!(state.is_some(), "start_kana_conversion(Romaji) returned None");
        let state = state.unwrap();
        let composed = state.composed_text();
        assert_eq!(composed, "tesuto", "F10 should produce half-width romaji, got: {}", composed);
    }

    /// F9/F10 must preserve a lone trailing consonant sitting in the
    /// romaji buffer (e.g. the "m" in "vim") — flush drops it, so the
    /// F-key path used to lose it and turn "vim" (preedit "ゔぃm") into
    /// "ｖｉ"/"vi" instead of "ｖｉｍ"/"vim".
    #[test]
    fn f_key_preserves_pending_romaji_buffer() {
        for (form, expected) in [(KanaForm::Romaji, "vim"), (KanaForm::FullwidthRomaji, "ｖｉｍ")] {
            let mut engine = ConversionEngine::new();
            for ch in "vim".chars() {
                engine.process_key(ch);
            }
            assert_eq!(engine.preedit(), "ゔぃm", "preedit should show kana+buffer");
            let state = engine.start_kana_conversion(form)
                .expect("start_kana_conversion returned None");
            assert_eq!(
                state.composed_text(),
                expected,
                "F-key form {form:?} lost pending 'm'",
            );
        }
    }

    /// Regression for bug [25]: F-key commit must NOT restore the
    /// pending buffer into the romaji converter — the pending was
    /// already appended to `kana` in start_kana_conversion and just got
    /// committed as part of the F-key text. Restoring here would double-
    /// count the "m": committed once inside "ヴィム" and then also
    /// lingering as buffered input so the next 'a' produces "ま".
    /// Space path's pending is NOT in kana, so restore is correct there
    /// and covered by `space_commit_restores_pending_for_next_syllable`.
    #[test]
    fn f_key_commit_does_not_leave_pending_in_buffer() {
        let mut engine = ConversionEngine::new();
        for ch in "vim".chars() {
            engine.process_key(ch);
        }
        engine
            .start_kana_conversion(KanaForm::Katakana)
            .expect("start_kana_conversion returned None");
        engine
            .commit_conversion()
            .expect("commit_conversion returned None");
        assert_eq!(
            engine.preedit(),
            "",
            "F-key commit left \"{}\" behind — pending 'm' double-counted",
            engine.preedit(),
        );
        engine.process_key('a');
        assert_eq!(
            engine.preedit(),
            "あ",
            "next keystroke after F-key commit should build a fresh syllable, not a ghost 'ま'",
        );
    }

    /// Space path's pending buffer IS restored on commit so "vim → Space
    /// → Enter → a" builds "ま" (Mozc parity, bug [16]). Complements the
    /// F-key test above.
    #[test]
    fn space_commit_restores_pending_for_next_syllable() {
        let mut engine = ConversionEngine::new();
        for ch in "vim".chars() {
            engine.process_key(ch);
        }
        engine
            .start_conversion()
            .expect("start_conversion returned None");
        engine
            .commit_conversion()
            .expect("commit_conversion returned None");
        assert_eq!(engine.preedit(), "m", "Space commit must restore pending 'm'");
        engine.process_key('a');
        assert_eq!(engine.preedit(), "ま", "restored 'm' + 'a' must build 'ま'");
    }

    /// Regression for bug [26]: after Space→Enter restores "m" to the
    /// buffer, raw_input must also carry "m" so F9/F10 on the next
    /// syllable renders "ma", not "a". commit_conversion's romaji.reset()
    /// leaves raw_input=Some("") and without the parallel restore inside
    /// restore_buffer the two silently diverge.
    #[test]
    fn space_commit_restore_keeps_raw_input_in_parity() {
        let mut engine = ConversionEngine::new();
        for ch in "vim".chars() {
            engine.process_key(ch);
        }
        engine
            .start_conversion()
            .expect("start_conversion returned None");
        engine
            .commit_conversion()
            .expect("commit_conversion returned None");
        engine.process_key('a');
        let state = engine
            .start_kana_conversion(KanaForm::Romaji)
            .expect("start_kana_conversion returned None");
        assert_eq!(
            state.composed_text(),
            "ma",
            "F10 after restored 'm' + 'a' must emit \"ma\" (raw_input parity), got \"{}\"",
            state.composed_text(),
        );
    }

    /// Non-romaji forms (F6 hiragana, F7 katakana, F8 halfwidth katakana)
    /// also carry the pending buffer through as-is — the converters pass
    /// non-kana chars through unchanged, so "vim" → "ゔぃm"/"ヴィm"/"ｳﾞィm".
    #[test]
    fn f_key_pending_buffer_flows_through_kana_forms() {
        for (form, expected) in [
            (KanaForm::Hiragana, "ゔぃm"),
            (KanaForm::Katakana, "ヴィm"),
            (KanaForm::HalfwidthKatakana, "ｳﾞｨm"),
        ] {
            let mut engine = ConversionEngine::new();
            for ch in "vim".chars() {
                engine.process_key(ch);
            }
            let state = engine.start_kana_conversion(form)
                .expect("start_kana_conversion returned None");
            assert_eq!(
                state.composed_text(),
                expected,
                "F-key form {form:?} composition wrong",
            );
        }
    }

    /// F9/F10 round-trip preserves original case ("VIM" → "ＶＩＭ"/"VIM")
    /// via raw_input tracking. Without it the dispatcher-side lowercase
    /// or the kana→romaji derivation would flatten the case.
    #[test]
    fn f_key_preserves_uppercase() {
        for (form, expected) in [(KanaForm::Romaji, "VIM"), (KanaForm::FullwidthRomaji, "ＶＩＭ")] {
            let mut engine = ConversionEngine::new();
            for ch in "VIM".chars() {
                engine.process_key(ch);
            }
            let state = engine.start_kana_conversion(form)
                .expect("start_kana_conversion returned None");
            assert_eq!(
                state.composed_text(),
                expected,
                "F-key form {form:?} did not preserve uppercase",
            );
        }
    }

    /// F9/F10 preserves the original spelling — "shi" stays "shi" rather
    /// than being normalised to "si" via the reverse kana→romaji table.
    #[test]
    fn f_key_preserves_spelling() {
        let mut engine = ConversionEngine::new();
        for ch in "shi".chars() {
            engine.process_key(ch);
        }
        assert_eq!(engine.preedit(), "し");
        let state = engine.start_kana_conversion(KanaForm::Romaji)
            .expect("start_kana_conversion returned None");
        assert_eq!(
            state.composed_text(),
            "shi",
            "F10 lost original spelling (would have returned 'si' via kana derivation)",
        );
    }

    /// Mixed case ("Vim") preserves per-char case in F9/F10.
    #[test]
    fn f_key_preserves_mixed_case() {
        let mut engine = ConversionEngine::new();
        for ch in "Vim".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_kana_conversion(KanaForm::Romaji)
            .expect("start_kana_conversion returned None");
        assert_eq!(state.composed_text(), "Vim");
    }

    /// Pressing F9/F10 a second time in a row (which routes through
    /// `convert_focused_to` instead of `start_kana_conversion`) must
    /// keep the raw-input-based romaji, not derive a fresh "si"/"ｓｉ"
    /// from the kana reading and append it as a new candidate.
    #[test]
    fn f_key_repeat_keeps_raw_input_romaji() {
        for form in [KanaForm::Romaji, KanaForm::FullwidthRomaji] {
            let mut engine = ConversionEngine::new();
            for ch in "shi".chars() {
                engine.process_key(ch);
            }
            // First press: start_kana_conversion path.
            let first = engine.start_kana_conversion(form)
                .expect("start_kana_conversion returned None")
                .clone();
            let first_text = first.composed_text();
            let first_candidates = first.segments[0].candidates.clone();
            // Second press: convert_focused_to path.
            let second = engine.convert_focused_to(form)
                .expect("convert_focused_to returned None");
            assert_eq!(
                second.composed_text(), first_text,
                "second F{} press changed the composed text",
                if form == KanaForm::Romaji { 10 } else { 9 },
            );
            assert_eq!(
                second.segments[0].candidates, first_candidates,
                "second F{} press appended a spurious kana-derived candidate",
                if form == KanaForm::Romaji { 10 } else { 9 },
            );
        }
    }

    /// When raw_input is invalidated (e.g. Backspace popped from the
    /// committed output), F9/F10 falls back to the kana-derived romaji.
    /// Case/spelling can no longer be recovered — best-effort only.
    #[test]
    fn f_key_falls_back_when_raw_input_invalidated() {
        let mut engine = ConversionEngine::new();
        for ch in "VIM".chars() {
            engine.process_key(ch);
        }
        // Delete the pending "m", then also delete a kana from output —
        // this invalidates raw_input tracking.
        assert!(engine.delete_last(), "delete pending m");
        assert!(engine.delete_last(), "delete kana from output");
        // Retype 'i' — buffer has 'i', but raw_input stays None.
        engine.process_key('i');
        // Now F10 should fall back to kana-derived romaji (lowercase).
        let state = engine.start_kana_conversion(KanaForm::Romaji)
            .expect("start_kana_conversion returned None");
        // The fallback path uses the kana + lowercase pending buffer.
        // Just verify it doesn't panic and returns something non-empty.
        assert!(!state.composed_text().is_empty());
    }

    /// Regression (bug_list_fable_5_review_2026-08-28 #2): a resize
    /// that turns a single-segment conversion into multiple segments
    /// must invalidate raw_input. Otherwise F9/F10 on any of the
    /// resulting segments would paste the whole pre-resize romaji
    /// spelling into that single focused segment (kyou → Shift+Left
    /// → F10 used to yield "kyouう" or "きょkyou").
    #[test]
    fn resize_invalidates_raw_input_for_f_key_fallback() {
        let mut engine = ConversionEngine::new();
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        let state = engine.start_conversion().expect("start_conversion");
        assert_eq!(state.segments.len(), 1, "test setup: expected 1 segment");
        assert!(state.raw_input.is_some(), "raw_input should snapshot the single-segment romaji");
        engine.resize_segment(-1).expect("resize_segment shrink");
        let after = engine.conversion_state().expect("conversion cleared");
        assert!(
            after.segments.len() >= 2,
            "resize should have produced multiple segments, got {}",
            after.segments.len(),
        );
        assert!(
            after.raw_input.is_none(),
            "resize must null raw_input once it invalidates the single-segment invariant",
        );
        let focused = engine
            .convert_focused_to(KanaForm::Romaji)
            .expect("convert_focused_to Romaji");
        let focused_seg = &focused.segments[focused.focus];
        let selected = &focused_seg.candidates[focused_seg.selected];
        assert!(
            !selected.eq_ignore_ascii_case("kyou"),
            "F10 on a resized segment must derive romaji from its own reading, \
             not paste the whole pre-resize spelling; got {selected:?}",
        );
    }

    /// A user resize that changes segmentation is recorded, and the
    /// same kana next time comes back pre-split the way the user last
    /// left it. Uses the hermetic core so learning + start_conversion
    /// go through the full pipeline without a live LLM.
    #[test]
    fn resegmentation_is_learned_and_reapplied() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        // First conversion: capture whatever DP gave us.
        let dp_boundaries = {
            let state = engine.start_conversion().expect("start_conversion returned None");
            boundaries_of(&state.segments)
        };
        // Force a resize so the final layout differs from the DP one.
        // Extending the focused (leftmost) segment by one char is enough
        // to shift every downstream boundary.
        engine.resize_segment(1).expect("resize_segment returned None");
        let resized_boundaries = boundaries_of(
            &engine.conversion_state().expect("conversion cleared").segments,
        );
        assert_ne!(
            dp_boundaries, resized_boundaries,
            "resize should have changed boundaries; test setup broken",
        );
        engine.commit_conversion().expect("commit_conversion returned None");

        // Re-type the same kana. The learned segmentation should now
        // come back before the user needs to resize again.
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        let replayed = {
            let state = engine.start_conversion().expect("start_conversion returned None");
            boundaries_of(&state.segments)
        };
        assert_eq!(
            replayed, resized_boundaries,
            "learned segmentation should be re-applied on the same kana",
        );
        // initial_boundaries snapshot is the learned layout, so a subsequent
        // commit without further resizing does NOT re-record (idempotent).
        let state = engine.conversion_state().unwrap();
        assert_eq!(state.initial_boundaries, replayed);
    }

    /// Learning is exact-match by design (A案): a slightly different
    /// kana ("amegafutta" vs the learned "amegafuru") must fall back to
    /// the DP segmenter, not inherit the learned boundaries.
    #[test]
    fn resegmentation_learning_is_exact_match_only() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion();
        engine.resize_segment(1);
        let resized = boundaries_of(&engine.conversion_state().unwrap().segments);
        engine.commit_conversion();

        // Different kana — the DP result stands.
        for ch in "amegafutta".chars() {
            engine.process_key(ch);
        }
        let other = engine.start_conversion().expect("start_conversion returned None");
        assert_ne!(
            boundaries_of(&other.segments),
            resized,
            "learning must not bleed across kanas — only exact matches",
        );
    }

    /// Background rerank must honour the wall-clock budget so a slow LLM
    /// server can't amplify per-request timeouts across N segments into
    /// a multi-second bg thread holding the LLM lock. With a mock scorer
    /// that sleeps 400 ms per call, a multi-segment reading of
    /// "amegafuru" would (5 candidates × 3 segments × 400 ms = 6 s)
    /// blow past the 1800 ms budget; the pass must finish by ~2 s and
    /// still deliver a usable (possibly partial) result.
    #[test]
    fn rerank_respects_wall_clock_budget() {
        use crate::core::llm::LlmScorer;
        use std::time::{Duration, Instant};

        struct SlowScorer;
        impl LlmScorer for SlowScorer {
            fn score(&self, _context: &str, _candidate: &str) -> f64 {
                std::thread::sleep(Duration::from_millis(400));
                0.5
            }
            fn warm_cache(&self, _context: &str) {}
        }

        let mut engine =
            ConversionEngine::with_shared(SharedCore::new_eval(Box::new(SlowScorer)));
        for ch in "amegafuru".chars() {
            engine.process_key(ch);
        }
        let start = Instant::now();
        engine.start_conversion();

        // Poll for the rerank to land. Budget is 1800 ms + one in-flight
        // segment's slop (up to ~5 * 400 ms = 2 s). Give the poll loop
        // 5 s of headroom before we call it a hang.
        let deadline = start + Duration::from_secs(5);
        while !engine.has_llm_rerank_result() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let elapsed = start.elapsed();
        assert!(
            engine.has_llm_rerank_result(),
            "rerank never completed within 5 s (elapsed {}ms)",
            elapsed.as_millis(),
        );
        // Wall-clock cap is 1800 ms + one segment slop; 4 s is a very
        // loose upper bound that still catches the "amplification with
        // no budget at all" regression (would be ~6 s here).
        assert!(
            elapsed < Duration::from_millis(4000),
            "rerank exceeded budget: {}ms",
            elapsed.as_millis(),
        );

        // Partial result is still fully-shaped (every segment present,
        // in the same order) so `apply_llm_rerank` will accept it.
        let live_segs: Vec<String> = engine
            .conversion_state()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.reading.clone())
            .collect();
        let result = engine
            .llm_rerank_result
            .lock_recover();
        let result = result.as_ref().expect("result should be populated");
        let segments = &result.1;
        assert_eq!(
            segments.len(),
            live_segs.len(),
            "partial result must still cover every segment",
        );
        for (i, (reading, _)) in segments.iter().enumerate() {
            assert_eq!(reading, &live_segs[i]);
        }
    }

    /// Regression [9]: the wall-clock budget must fire mid-segment, not only
    /// between segments. Without an in-candidate deadline check, a slow
    /// llama-server let a 1-segment (or first-segment) conversion burn its
    /// per-request timeout (up to 1.5 s) across all 5 top-N candidates —
    /// ~7.5 s while holding `shared.llm`, defeating the budget entirely for
    /// the pathological single-segment case.
    #[test]
    fn rerank_budget_fires_between_candidates() {
        use crate::core::llm::LlmScorer;
        use std::time::{Duration, Instant};

        struct VerySlowScorer;
        impl LlmScorer for VerySlowScorer {
            fn score(&self, _context: &str, _candidate: &str) -> f64 {
                std::thread::sleep(Duration::from_millis(700));
                0.5
            }
            fn warm_cache(&self, _context: &str) {}
        }

        let mut engine =
            ConversionEngine::with_shared(SharedCore::new_eval(Box::new(VerySlowScorer)));
        // A short reading likely to segment as a single bunsetsu with many
        // homophone candidates (橋 / 端 / 箸 …). Even if it splits, the
        // FIRST segment will still exercise the inner-loop deadline path
        // the same way — the bug is about not checking between candidates.
        for ch in "hashi".chars() {
            engine.process_key(ch);
        }
        let start = Instant::now();
        engine.start_conversion();

        let poll_deadline = start + Duration::from_secs(6);
        while !engine.has_llm_rerank_result() && Instant::now() < poll_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let elapsed = start.elapsed();
        assert!(
            engine.has_llm_rerank_result(),
            "rerank never completed within 6 s (elapsed {}ms)",
            elapsed.as_millis(),
        );
        // Without the inner-loop check, 5 candidates × 700 ms = 3500 ms of
        // sequential score() calls per segment. With it, we break as soon
        // as the 1800 ms budget passes, so worst case is one in-flight
        // slop past the deadline (~2500 ms).
        assert!(
            elapsed < Duration::from_millis(3300),
            "single-segment rerank blew inner-loop budget: {}ms",
            elapsed.as_millis(),
        );
    }

    /// Devin PR #3 #3 regression: while the rerank worker holds
    /// `shared.llm.lock()`, `update_llm_context_or_defer` must defer
    /// the commit into `pending_llm_context` and NOT drop it — a later
    /// successful lock (from another commit or the worker's next
    /// pass) then drains the queue in FIFO order before applying its
    /// own text.
    #[test]
    fn commit_context_deferred_when_worker_holds_llm_lock() {
        let shared = SharedCore::new_hermetic();

        // Take the LLM lock to simulate the rerank worker's ~1800 ms
        // hold.
        let guard = shared.llm.lock().unwrap();

        // Commit twice while the lock is held — both must land in the
        // pending queue, in order.
        shared.update_llm_context_or_defer("A");
        shared.update_llm_context_or_defer("B");
        {
            let pending = shared.pending_llm_context.lock().unwrap();
            assert_eq!(pending.as_slice(), &["A".to_string(), "B".to_string()]);
        }
        // LLM's context is still whatever it started with (empty) —
        // nothing was applied yet.
        assert_eq!(guard.context(), "");

        // Release the lock. The next commit takes the lock, drains
        // the pending FIFO, then applies its own text.
        drop(guard);
        shared.update_llm_context_or_defer("C");

        let llm = shared.llm.lock().unwrap();
        assert_eq!(llm.context(), "ABC");
        assert!(shared.pending_llm_context.lock().unwrap().is_empty());
    }

    /// Same contract for the worker path: when the worker acquires
    /// `llm.lock()` at start of a rerank pass, it must call
    /// `drain_pending_llm_context` so any deferred commits from the
    /// previous pass join the LLM's committed-text history before
    /// scoring uses it.
    #[test]
    fn worker_drain_absorbs_deferred_commits() {
        let shared = SharedCore::new_hermetic();

        // Simulate a busy worker holding the lock while two commits
        // land in the pending queue.
        {
            let _guard = shared.llm.lock().unwrap();
            shared.update_llm_context_or_defer("X");
            shared.update_llm_context_or_defer("Y");
        }
        // After the "worker" releases, pending still holds X and Y —
        // no one drained yet.
        assert_eq!(
            shared.pending_llm_context.lock().unwrap().as_slice(),
            &["X".to_string(), "Y".to_string()]
        );

        // Simulate the next worker pass: acquire llm, drain pending.
        let mut llm = shared.llm.lock().unwrap();
        shared.drain_pending_llm_context(&mut llm);
        assert_eq!(llm.context(), "XY");
        assert!(shared.pending_llm_context.lock().unwrap().is_empty());
    }

    /// Devin PR #4 review #3: concurrent commits racing while the
    /// worker holds and releases the LLM lock must ALL land in
    /// `llm.context()` — none may be silently dropped by a
    /// try_lock/push race between two threads.
    ///
    /// The prior implementation locked pending only inside the Err
    /// arm, so between commit A's `try_lock -> Err` and its
    /// `pending.push`, another commit could acquire the LLM lock,
    /// drain (empty) pending, apply itself, and leave A stranded in
    /// pending unaccounted for. The fix takes pending FIRST so the
    /// whole check-and-apply-or-defer runs under that guard.
    ///
    /// This test drives ~10 concurrent commits through a
    /// "worker releases mid-race" window and checks every text
    /// eventually shows up in context.
    #[test]
    fn concurrent_commits_never_lose_text() {
        use std::sync::Arc;
        use std::time::Duration;
        let shared = SharedCore::new_hermetic();
        // Hold llm so all commit threads land in the defer branch.
        let guard = shared.llm.lock().unwrap();

        let mut handles = Vec::with_capacity(10);
        for i in 0..10 {
            let s = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                s.update_llm_context_or_defer(&format!("{}", i));
            }));
        }
        // Let the threads race for pending.
        std::thread::sleep(Duration::from_millis(30));
        drop(guard); // now try_lock inside a subsequent call can succeed
        for h in handles {
            h.join().expect("commit thread panicked");
        }

        // Trigger a flush from main; the pending queue drains FIFO
        // and the sentinel lands last.
        shared.update_llm_context_or_defer("!");

        let llm = shared.llm.lock().unwrap();
        let ctx = llm.context();
        assert_eq!(
            ctx.chars().count(),
            11,
            "expected 10 digits + '!' in context, got {ctx:?}"
        );
        for i in 0..10 {
            assert!(
                ctx.contains(char::from_digit(i, 10).unwrap()),
                "digit '{}' missing from context {:?}",
                i,
                ctx,
            );
        }
        assert!(
            ctx.ends_with('!'),
            "sentinel must be last (called after joins), got {ctx:?}",
        );
        assert!(shared.pending_llm_context.lock().unwrap().is_empty());
    }

    /// Devin PR #3 review #7: cycle_candidate must never panic on a
    /// stale focus. The invariants keep focus in bounds in normal
    /// flow, but defensive `.get_mut` returns None (a no-op) if a
    /// bug ever broke them — instead of panicking inside the IBus
    /// zbus handler and taking the input context down.
    #[test]
    fn cycle_candidate_no_panic_on_stale_focus() {
        let mut engine = ConversionEngine::with_shared(SharedCore::new_hermetic());
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion().expect("start_conversion");
        // Corrupt focus to point past segments.
        if let Some(state) = engine.conversion.as_mut() {
            state.focus = 999;
        }
        // Must not panic; returns state without modification.
        let _ = engine.cycle_candidate(1);
    }

    /// Devin PR #3 review #11: after apply_llm_rerank consumes a
    /// matching result (whether it reordered candidates or not),
    /// rerank_inflight MUST be false so the Fcitx5 poll loop stops.
    /// Prior code left the flag latched when the return was "false"
    /// (no reorder), burning the whole 2s poll budget.
    #[test]
    fn apply_llm_rerank_clears_inflight_even_when_no_change() {
        use crate::core::llm::LlmScorer;
        // Scorer that returns a constant score → no candidate reorder.
        struct FlatScorer;
        impl LlmScorer for FlatScorer {
            fn score(&self, _c: &str, _cand: &str) -> f64 { 0.5 }
            fn warm_cache(&self, _c: &str) {}
        }
        let mut engine = ConversionEngine::with_shared(SharedCore::new_eval(Box::new(FlatScorer)));
        for ch in "kyou".chars() {
            engine.process_key(ch);
        }
        engine.start_conversion().expect("start_conversion");
        assert!(engine.rerank_inflight(), "trigger arms inflight");
        // Drain the background worker.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !engine.has_llm_rerank_result() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(engine.has_llm_rerank_result(), "result must arrive");
        // Apply — with FlatScorer the returned bool is false (no reorder).
        engine.apply_llm_rerank();
        // Contract: inflight false regardless of applied-change bool.
        assert!(
            !engine.rerank_inflight(),
            "apply must clear inflight so the Fcitx5 poll loop can stop",
        );
    }
}
