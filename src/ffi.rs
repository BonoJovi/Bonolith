//! C FFI layer for Bonolith engine.
//!
//! Provides a C-compatible API so that Fcitx5 (or other C/C++ frameworks)
//! can use Bonolith's conversion engine without Rust-specific dependencies.
//!
//! The FFI handles all key dispatch logic (Space→convert, Enter→commit, etc.)
//! so the C++ side only needs to forward key events and read back UI state.

use std::ffi::CString;
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::core::dictionary::{DictionaryEntry, PartOfSpeech};
use crate::engine::dispatch::{
    self, dispatch_key, KeyEvent, ReleaseTracker,
};
use crate::engine::{ConversionEngine, SharedCore};

/// Acquire a write lock, unpoisoning on the fly. Poisoning happens when a
/// previous holder panicked; the shared engine data is our own and cannot
/// leave the process in a state that we cannot recover from — returning
/// `into_inner()` gives us the guard back so the extern "C" caller keeps
/// working instead of the whole IME dying on the next FFI call.
fn write_lock_recover<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

fn read_lock_recover<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn mutex_lock_recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wrap an extern "C" function body so a panic can never unwind past the
/// FFI boundary. Any panic (which would otherwise be undefined behavior
/// when it escapes into C/C++) is caught, logged with a source-location
/// hint, and turned into the caller-provided default return value.
fn ffi_boundary<R, F>(default: R, body: F) -> R
where
    F: FnOnce() -> R,
{
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(v) => v,
        Err(_) => {
            log::error!("bonolith FFI: panic caught at boundary; returning default");
            default
        }
    }
}

/// Read a nul-terminated C string as an owned `String`, or `None` on
/// null pointer / non-UTF-8. Callers get NULL-safety for free: the
/// prior `CStr::from_ptr(p)` was UB on a NULL argument and would
/// SEGV before `ffi_boundary` could catch anything (Devin PR #3 #6).
unsafe fn cstr_to_string(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    unsafe { std::ffi::CStr::from_ptr(p) }
        .to_str()
        .ok()
        .map(String::from)
}

/// Maximum number of segments in a conversion.
const MAX_SEGMENTS: usize = 32;
/// Maximum number of candidates per segment.
const MAX_CANDIDATES: usize = 64;

/// Segment info for batch UI state.
#[repr(C)]
pub struct BonolithSegmentInfo {
    /// Character start position in composed text.
    pub start_chars: i32,
    /// Character length in composed text.
    pub char_len: i32,
}

/// Batch UI state returned by bonolith_get_ui_state().
/// All string pointers are valid until the next call to bonolith_handle_key() or bonolith_get_ui_state().
#[repr(C)]
pub struct BonolithUiState {
    /// Committed text (null if none).
    pub committed: *const c_char,
    /// Whether the engine is in conversion mode.
    pub converting: bool,
    /// Whether there is preedit text (only meaningful when not converting).
    pub has_preedit: bool,
    /// Preedit string (when not converting) or composed text (when converting).
    /// Null if empty.
    pub preedit: *const c_char,
    /// Number of segments (0 when not converting).
    pub segment_count: i32,
    /// Focused segment index.
    pub focus_index: i32,
    /// Segment info array (up to MAX_SEGMENTS).
    pub segments: [BonolithSegmentInfo; MAX_SEGMENTS],
    /// Number of candidates for the focused segment.
    pub candidate_count: i32,
    /// Selected candidate index.
    pub selected_index: i32,
    /// Candidate text pointers (up to MAX_CANDIDATES).
    pub candidates: [*const c_char; MAX_CANDIDATES],
}

/// Opaque handle to the Bonolith engine context.
pub struct BonolithContext {
    engine: ConversionEngine,
    converting: bool,
    /// Keys whose press we consumed; only their releases are consumed.
    releases: ReleaseTracker,
    /// Pending committed text, polled by the framework after handle_key.
    pending_commit: Option<String>,
    /// Cached strings for FFI return values (kept alive between calls).
    cache_preedit: CString,
    cache_commit: CString,
    cache_composed: CString,
    cache_candidate: CString,
    /// Cached candidate strings for batch API.
    cache_candidates: Vec<CString>,
}

// ── Lifecycle ────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_context_new() -> *mut BonolithContext {
    // Wrapped like every other extern-"C" entry point: dictionary /
    // scorer construction can panic on OOM or corrupted state, and
    // letting the unwind cross the C boundary aborts Fcitx5. Returning
    // null on failure is what the frontend already handles for OOM in
    // `bonolith_context_new` and keeps the daemon alive.
    ffi_boundary(ptr::null_mut(), || {
        let ctx = Box::new(BonolithContext {
            engine: ConversionEngine::new(),
            converting: false,
            releases: ReleaseTracker::default(),
            pending_commit: None,
            cache_preedit: CString::default(),
            cache_commit: CString::default(),
            cache_composed: CString::default(),
            cache_candidate: CString::default(),
            cache_candidates: Vec::new(),
        });
        Box::into_raw(ctx)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_context_free(ctx: *mut BonolithContext) {
    // Drop can panic (a poisoned Mutex holding a payload with a
    // panicking Drop, e.g.) — same policy as every other boundary here.
    ffi_boundary((), || {
        if !ctx.is_null() {
            unsafe { drop(Box::from_raw(ctx)) }
        }
    })
}

// ── Key handling ─────────────────────────────────────────────────────────────

/// Process a key event. Returns true if the key was consumed.
///
/// All key ladder logic (Tab, F6-F10, Space, arrows, printables, etc.)
/// lives in [`crate::engine::dispatch::dispatch_key`] and is shared with
/// the IBus frontend. This function handles only the Fcitx5-specific
/// release policy (consume a release only if its press was consumed)
/// then delegates.
///
/// After calling this, use bonolith_poll_commit() / bonolith_get_ui_state()
/// to read the fresh state — the dispatcher already mutated the engine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_handle_key(
    ctx: *mut BonolithContext,
    keyval: u32,
    state: u32,
) -> bool {
    ffi_boundary(false, || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return false; };

        // Consume a release only when we consumed its press. The old
        // "eat every release while composing" gate swallowed the release
        // of a passed-through Backspace whenever the user typed the next
        // letter before letting go; on Wayland (input-method-v2) the app
        // never saw the release and auto-repeated Backspace, deleting
        // text on its own. F6–F10 presses are consumed, so their
        // releases are still eaten (GTK menubar guard) via the tracker.
        if state & dispatch::RELEASE_MASK != 0 {
            return ctx.releases.take_release(keyval);
        }

        let event = KeyEvent { keyval, state };
        let outcome = dispatch_key(&mut ctx.engine, &mut ctx.converting, event);
        ctx.releases.record_press(keyval, outcome.consumed);
        if let Some(text) = outcome.commit {
            ctx.pending_commit = Some(text);
        }
        // DisplayUpdate / schedule_rerank_refresh are consumed by IBus only;
        // the Fcitx5 client polls bonolith_get_ui_state / _poll_apply_rerank.
        outcome.consumed
    })
}

// ── State queries ────────────────────────────────────────────────────────────

/// Get the current preedit string. Returns empty string if no preedit.
/// The returned pointer is valid until the next call to any bonolith_* function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_get_preedit(ctx: *mut BonolithContext) -> *const c_char {
    ffi_boundary(ptr::null(), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return ptr::null(); };
        let preedit = ctx.engine.preedit();
        ctx.cache_preedit = CString::new(preedit).unwrap_or_default();
        ctx.cache_preedit.as_ptr()
    })
}

/// Poll for committed text. Returns null if nothing to commit.
/// Clears the pending commit after returning.
/// The returned pointer is valid until the next call to any bonolith_* function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_poll_commit(ctx: *mut BonolithContext) -> *const c_char {
    ffi_boundary(ptr::null(), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return ptr::null(); };
        match ctx.pending_commit.take() {
            Some(text) => {
                ctx.cache_commit = CString::new(text).unwrap_or_default();
                ctx.cache_commit.as_ptr()
            }
            None => ptr::null(),
        }
    })
}

/// Returns true if the engine is in conversion mode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_is_converting(ctx: *mut BonolithContext) -> bool {
    ffi_boundary(false, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return false; };
        ctx.converting
    })
}

/// Returns true while a background LLM rerank pass is outstanding (triggered by
/// the last conversion start or resize but not yet applied). The frontend uses
/// this to decide whether to poll `bonolith_poll_apply_rerank`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_rerank_pending(ctx: *mut BonolithContext) -> bool {
    ffi_boundary(false, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return false; };
        ctx.engine.rerank_inflight()
    })
}

/// Apply the background LLM rerank result if it is ready. Returns true if the
/// conversion candidates changed (the caller should refresh its UI). Non-
/// blocking: returns false when no result is ready yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_poll_apply_rerank(ctx: *mut BonolithContext) -> bool {
    ffi_boundary(false, || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return false; };
        ctx.engine.apply_llm_rerank()
    })
}

/// Returns true if there is preedit text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_has_preedit(ctx: *mut BonolithContext) -> bool {
    ffi_boundary(false, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return false; };
        !ctx.engine.preedit().is_empty()
    })
}

/// Get the composed text during conversion mode.
/// The returned pointer is valid until the next call to any bonolith_* function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_composed_text(ctx: *mut BonolithContext) -> *const c_char {
    ffi_boundary(ptr::null(), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return ptr::null(); };
        let text = ctx.engine.conversion_state()
            .map(|s| s.composed_text())
            .unwrap_or_default();
        ctx.cache_composed = CString::new(text).unwrap_or_default();
        ctx.cache_composed.as_ptr()
    })
}

/// Get the number of segments in the current conversion.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_segment_count(ctx: *mut BonolithContext) -> i32 {
    ffi_boundary(0, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return 0; };
        ctx.engine.conversion_state()
            .map(|s| s.segments.len() as i32)
            .unwrap_or(0)
    })
}

/// Get the currently focused segment index.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_focus_index(ctx: *mut BonolithContext) -> i32 {
    ffi_boundary(0, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return 0; };
        ctx.engine.conversion_state()
            .map(|s| s.focus as i32)
            .unwrap_or(0)
    })
}

/// Get the character start position of a segment in the composed text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_segment_start_chars(ctx: *mut BonolithContext, seg: i32) -> i32 {
    ffi_boundary(0, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return 0; };
        ctx.engine.conversion_state()
            .and_then(|s| {
                let ranges = s.segment_char_ranges();
                ranges.get(seg as usize).map(|(start, _)| *start as i32)
            })
            .unwrap_or(0)
    })
}

/// Get the character length of a segment in the composed text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_segment_char_len(ctx: *mut BonolithContext, seg: i32) -> i32 {
    ffi_boundary(0, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return 0; };
        ctx.engine.conversion_state()
            .and_then(|s| {
                let ranges = s.segment_char_ranges();
                ranges.get(seg as usize).map(|(start, end)| (end - start) as i32)
            })
            .unwrap_or(0)
    })
}

/// Get the number of candidates for the focused segment.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_candidate_count(ctx: *mut BonolithContext) -> i32 {
    ffi_boundary(0, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return 0; };
        ctx.engine.conversion_state()
            .map(|s| s.segments[s.focus].candidates.len() as i32)
            .unwrap_or(0)
    })
}

/// Get a candidate text by index (for the focused segment).
/// The returned pointer is valid until the next call to any bonolith_* function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_candidate_text(ctx: *mut BonolithContext, index: i32) -> *const c_char {
    ffi_boundary(ptr::null(), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return ptr::null(); };
        let text = ctx.engine.conversion_state()
            .and_then(|s| {
                let seg = &s.segments[s.focus];
                seg.candidates.get(index as usize).map(|c| c.as_str())
            })
            .unwrap_or("");
        ctx.cache_candidate = CString::new(text).unwrap_or_default();
        ctx.cache_candidate.as_ptr()
    })
}

/// Get the selected candidate index for the focused segment.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_selected_index(ctx: *mut BonolithContext) -> i32 {
    ffi_boundary(0, || {
        let Some(ctx) = (unsafe { ctx.as_ref() }) else { return 0; };
        ctx.engine.conversion_state()
            .map(|s| s.segments[s.focus].selected as i32)
            .unwrap_or(0)
    })
}

/// Reset the engine state (called on focus change, deactivation, etc.)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_reset(ctx: *mut BonolithContext) {
    ffi_boundary((), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return; };
        ctx.engine.reset();
        ctx.engine.clear_conversion();
        ctx.converting = false;
        ctx.pending_commit = None;
    })
}

/// Commit any in-progress composition (conversion candidate or raw preedit)
/// into pending_commit, then clear composing state. Called on focus loss so
/// typed text is preserved instead of discarded — matches standard JP IMEs.
/// The committed text is delivered via the next bonolith_get_ui_state() /
/// bonolith_poll_commit(). No-op when nothing is composing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_commit_input(ctx: *mut BonolithContext) {
    ffi_boundary((), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return; };
        if ctx.converting {
            if let Some(text) = ctx.engine.commit_conversion() {
                ctx.pending_commit = Some(text);
            }
            ctx.converting = false;
        } else {
            let preedit = ctx.engine.preedit();
            if !preedit.is_empty() {
                ctx.engine.commit(&preedit);
                ctx.pending_commit = Some(preedit);
            }
        }
    })
}

// ── Batch UI state query ────────────────────────────────────────────────────

/// Get the complete UI state in a single FFI call.
/// The returned struct's string pointers are valid until the next call to
/// bonolith_handle_key() or bonolith_get_ui_state().
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_get_ui_state(ctx: *mut BonolithContext, out: *mut BonolithUiState) {
    ffi_boundary((), || {
        let Some(ctx) = (unsafe { ctx.as_mut() }) else { return; };
        let Some(out) = (unsafe { out.as_mut() }) else { return; };

        // Zero-init segments and candidates
        for i in 0..MAX_SEGMENTS {
            out.segments[i] = BonolithSegmentInfo { start_chars: 0, char_len: 0 };
        }
        for i in 0..MAX_CANDIDATES {
            out.candidates[i] = ptr::null();
        }

        // 1) Committed text
        match ctx.pending_commit.take() {
            Some(text) => {
                ctx.cache_commit = CString::new(text).unwrap_or_default();
                out.committed = ctx.cache_commit.as_ptr();
            }
            None => {
                out.committed = ptr::null();
            }
        }

        // 2) Conversion state
        out.converting = ctx.converting;

        if ctx.converting {
            if let Some(state) = ctx.engine.conversion_state() {
                let composed = state.composed_text();
                let ranges = state.segment_char_ranges();
                let (visible_ranges, clamped_focus) =
                    compress_segments_for_display(&ranges, state.focus);
                let seg_count = visible_ranges.len();

                out.segment_count = seg_count as i32;
                out.focus_index = clamped_focus as i32;

                for (i, (start, end)) in visible_ranges.iter().enumerate() {
                    out.segments[i] = BonolithSegmentInfo {
                        start_chars: *start as i32,
                        char_len: (end - start) as i32,
                    };
                }

                // Candidates for focused segment — always the real
                // focus, even when the rendered focus_index above was
                // clamped for display: candidate cycling / commit
                // operates on the true segment index. Defensive
                // `.get` guards against a stale focus that outran
                // resize (Devin PR #3 #7); an out-of-bounds panic
                // here would be caught by ffi_boundary but degrade
                // to an empty candidate window anyway.
                let Some(seg) = state.segments.get(state.focus) else {
                    out.candidate_count = 0;
                    out.selected_index = 0;
                    ctx.cache_composed = CString::new(composed).unwrap_or_default();
                    out.preedit = ctx.cache_composed.as_ptr();
                    out.has_preedit = true;
                    return;
                };
                let total = seg.candidates.len();
                let cand_count = total.min(MAX_CANDIDATES);
                out.candidate_count = cand_count as i32;
                // Sliding window into a homophone segment with > MAX_CANDIDATES
                // (Fable-5 D-group #20 residue). When the real selection
                // outruns the visible slot count, shift the window so the
                // selected candidate stays visible — otherwise Fcitx5 shows
                // stale candidates 0-63 while preedit / commit use the
                // out-of-view selected entry, and cycling past #63 leaves
                // the cursor pinned at the last slot regardless of the true
                // index.
                //
                // Window strategy: keep the selected candidate at the LAST
                // visible slot when scrolling forward past MAX_CANDIDATES.
                // For selected in [0, MAX_CANDIDATES) the window starts at
                // 0 (unchanged). Backward cycling below the window start
                // shifts the window back symmetrically.
                let window_start = if cand_count == 0 {
                    0
                } else if seg.selected < cand_count {
                    0
                } else {
                    (seg.selected + 1).saturating_sub(cand_count)
                };
                let window_end = (window_start + cand_count).min(total);
                out.selected_index = if cand_count == 0 {
                    0
                } else {
                    (seg.selected.saturating_sub(window_start)).min(cand_count - 1) as i32
                };

                ctx.cache_candidates.clear();
                for j in window_start..window_end {
                    ctx.cache_candidates.push(
                        CString::new(seg.candidates[j].as_str()).unwrap_or_default()
                    );
                }
                for (j, cs) in ctx.cache_candidates.iter().enumerate() {
                    out.candidates[j] = cs.as_ptr();
                }

                ctx.cache_composed = CString::new(composed).unwrap_or_default();
                out.preedit = ctx.cache_composed.as_ptr();
                out.has_preedit = true;
            } else {
                out.preedit = ptr::null();
                out.has_preedit = false;
                out.segment_count = 0;
                out.focus_index = 0;
                out.candidate_count = 0;
                out.selected_index = 0;
            }
        } else {
            out.segment_count = 0;
            out.focus_index = 0;
            out.candidate_count = 0;
            out.selected_index = 0;

            let preedit = ctx.engine.preedit();
            out.has_preedit = !preedit.is_empty();
            if out.has_preedit {
                ctx.cache_preedit = CString::new(preedit).unwrap_or_default();
                out.preedit = ctx.cache_preedit.as_ptr();
            } else {
                out.preedit = ptr::null();
            }
        }
    })
}

// ── Dictionary operations (global, not per-context) ─────────────────────────

/// Entry info returned by bonolith_dict_get_user_entries().
#[repr(C)]
pub struct BonolithDictEntry {
    pub reading: *const c_char,
    pub surface: *const c_char,
}

/// Result of bonolith_dict_get_user_entries().
/// Caller must free with bonolith_dict_free_entries().
#[repr(C)]
pub struct BonolithDictEntries {
    pub entries: *mut BonolithDictEntry,
    pub count: i32,
}

/// Add a word to the user dictionary and save to disk.
/// Returns true on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_add_entry(
    reading: *const c_char,
    surface: *const c_char,
) -> bool {
    ffi_boundary(false, || {
        let Some(reading) = (unsafe { cstr_to_string(reading) }) else { return false; };
        let Some(surface) = (unsafe { cstr_to_string(surface) }) else { return false; };
        if reading.is_empty() || surface.is_empty() {
            return false;
        }

        let entry = DictionaryEntry {
            reading,
            surface,
            pos: PartOfSpeech::Noun,
            frequency: 8000,
        };

        let shared = SharedCore::global();
        let mut dict = write_lock_recover(&shared.dictionary);
        // Per-row upsert (Devin PR #3 #2) — the prior whole-table
        // replace_all wiped rows the other frontend added since this
        // process started.
        dict.add_user_entry_and_persist(entry).is_ok()
    })
}

/// Delete a user dictionary entry by (reading, surface) identity. Returns
/// true if a matching row was found and removed. The frontends capture
/// the pair from the row the user picks and pass it here at apply time
/// — the intervening `bonolith_dict_get_user_entries` snapshot is used
/// only for display, so a concurrent register between "show list" and
/// "confirm delete" doesn't clobber the newly-added row (bug [17]:
/// the old index-based delete + replace_all rebuilt the store from a
/// stale snapshot and lost the concurrent add).
///
/// **Scope**: guards the *same-process* race (two dialogs in one
/// frontend). The final apply still goes through
/// `sync_user_entries_to_store` (whole `user_entries` table
/// replaced from this process's in-memory cache), so a row inserted
/// by the *other* frontend (Fcitx5 vs IBus) since our engine started
/// isn't in our cache and would still be dropped. That's the
/// existing `DictStore` multi-process contract (memory loaded once
/// at startup, restart to refresh — see `store.rs`); this fix
/// tightens the intra-process case, which is where the bug actually
/// bit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_delete_entry_by_identity(
    reading: *const c_char,
    surface: *const c_char,
) -> bool {
    ffi_boundary(false, || {
        let Some(reading) = (unsafe { cstr_to_string(reading) }) else { return false; };
        let Some(surface) = (unsafe { cstr_to_string(surface) }) else { return false; };

        let shared = SharedCore::global();
        let mut dict = write_lock_recover(&shared.dictionary);
        // Per-row DELETE (Devin PR #3 #2) — the prior replace_all
        // wiped rows the other frontend added since this process
        // started. Callers treat `false` as "nothing to do".
        dict.remove_user_entry_and_persist(&reading, &surface)
            .unwrap_or(false)
    })
}

/// Update a user dictionary entry identified by (old_reading, old_surface)
/// to a new (reading, surface) pair. Returns true on success. Same
/// snapshot-safety story as `bonolith_dict_delete_entry_by_identity`:
/// re-fetches live entries under the write lock so a concurrent register
/// between dialog open and apply survives (bug [17]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_update_entry_by_identity(
    old_reading: *const c_char,
    old_surface: *const c_char,
    new_reading: *const c_char,
    new_surface: *const c_char,
) -> bool {
    ffi_boundary(false, || {
        let Some(old_reading) = (unsafe { cstr_to_string(old_reading) }) else { return false; };
        let Some(old_surface) = (unsafe { cstr_to_string(old_surface) }) else { return false; };
        let Some(new_reading) = (unsafe { cstr_to_string(new_reading) }) else { return false; };
        let Some(new_surface) = (unsafe { cstr_to_string(new_surface) }) else { return false; };
        if new_reading.is_empty() || new_surface.is_empty() {
            return false;
        }

        let shared = SharedCore::global();
        let mut dict = write_lock_recover(&shared.dictionary);
        // Per-row DELETE-then-UPSERT (Devin PR #3 #2) — the prior
        // replace_all wiped concurrent additions from the other
        // frontend. POS/frequency are preserved from the old row.
        dict.update_user_entry_and_persist(
            &old_reading,
            &old_surface,
            &new_reading,
            &new_surface,
        )
        .unwrap_or(false)
    })
}

/// Get all user dictionary entries. Caller must free with bonolith_dict_free_entries().
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_get_user_entries() -> BonolithDictEntries {
    let empty = BonolithDictEntries {
        entries: ptr::null_mut(),
        count: 0,
    };
    ffi_boundary(empty, || {
        let shared = SharedCore::global();
        let dict = read_lock_recover(&shared.dictionary);
        let user = dict.user_entries();

        if user.is_empty() {
            return BonolithDictEntries {
                entries: ptr::null_mut(),
                count: 0,
            };
        }

        let count = user.len();
        let layout = match std::alloc::Layout::array::<BonolithDictEntry>(count) {
            Ok(l) => l,
            Err(e) => {
                log::error!("bonolith_dict_get_user_entries: layout overflow count={count}: {e}");
                return BonolithDictEntries {
                    entries: ptr::null_mut(),
                    count: 0,
                };
            }
        };
        let entries = unsafe { std::alloc::alloc(layout) as *mut BonolithDictEntry };
        if entries.is_null() {
            log::error!(
                "bonolith_dict_get_user_entries: allocation failed count={count}"
            );
            return BonolithDictEntries {
                entries: ptr::null_mut(),
                count: 0,
            };
        }

        for (i, e) in user.iter().enumerate() {
            let reading = CString::new(e.reading.as_str()).unwrap_or_default();
            let surface = CString::new(e.surface.as_str()).unwrap_or_default();
            unsafe {
                (*entries.add(i)).reading = reading.into_raw();
                (*entries.add(i)).surface = surface.into_raw();
            }
        }

        BonolithDictEntries {
            entries,
            count: count as i32,
        }
    })
}

/// Free entries returned by bonolith_dict_get_user_entries().
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_free_entries(result: BonolithDictEntries) {
    ffi_boundary((), || {
        if result.entries.is_null() {
            return;
        }
        for i in 0..result.count as usize {
            unsafe {
                let entry = &*result.entries.add(i);
                if !entry.reading.is_null() {
                    drop(CString::from_raw(entry.reading as *mut c_char));
                }
                if !entry.surface.is_null() {
                    drop(CString::from_raw(entry.surface as *mut c_char));
                }
            }
        }
        // Layout must match the one used to allocate. If array::<T>(count)
        // failed at allocation time, the caller received a null pointer
        // and returned above — so if we got this far, count is valid.
        match std::alloc::Layout::array::<BonolithDictEntry>(result.count as usize) {
            Ok(layout) => unsafe {
                std::alloc::dealloc(result.entries as *mut u8, layout);
            },
            Err(e) => log::error!(
                "bonolith_dict_free_entries: layout mismatch count={} err={e}",
                result.count,
            ),
        }
    })
}

/// Export dictionary to a file path. Returns true on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_export(path: *const c_char) -> bool {
    ffi_boundary(false, || {
        let Some(path) = (unsafe { cstr_to_string(path) }) else { return false; };
        let path = std::path::PathBuf::from(path);
        let shared = SharedCore::global();
        let dict = read_lock_recover(&shared.dictionary);
        dict.export(&path).is_ok()
    })
}

/// Import dictionary from a file path. Returns number of entries imported, or -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_dict_import(path: *const c_char) -> i32 {
    ffi_boundary(-1, || {
        let Some(path) = (unsafe { cstr_to_string(path) }) else { return -1; };
        let path = std::path::PathBuf::from(path);
        let shared = SharedCore::global();
        let mut dict = write_lock_recover(&shared.dictionary);
        // Per-entry upsert (Devin PR #3 #2) — the prior `import` +
        // whole-table `sync_user_entries_to_store` overwrote rows the
        // other frontend added since this process started.
        match dict.import_and_persist(&path) {
            Ok(count) => count as i32,
            Err(_) => -1,
        }
    })
}

/// Clear all user learning history (in-memory counts and persistent store).
/// Returns the number of rows deleted, or -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bonolith_clear_learning() -> i32 {
    ffi_boundary(-1, || {
        let shared = SharedCore::global();
        let mut user_scorer = mutex_lock_recover(&shared.user_scorer);
        match user_scorer.clear_scores() {
            Ok(n) => n as i32,
            Err(_) => -1,
        }
    })
}

/// Truncate a segment-range list to the FFI's fixed MAX_SEGMENTS slot
/// count, and clamp `focus` into the visible window.
///
/// When the real segment count exceeds MAX_SEGMENTS, the last visible
/// slot absorbs all remaining segments' char range. The Fcitx5 preedit
/// renderer only iterates up to `segment_count`, so without this merge
/// segments 33+ would be in `composed_text()` (and would land in the
/// commit) but never appear in the panel — panel and commit disagree
/// (Devin PR #3 #5). Segment boundaries past 32 stop being
/// individually navigable in the panel, but nothing goes invisible.
///
/// Focus clamping ensures Fcitx5's `i == focus_index` comparison
/// always matches some slot; otherwise the panel shows every visible
/// segment as an underline and the cursor position vanishes.
fn compress_segments_for_display(
    ranges: &[(usize, usize)],
    focus: usize,
) -> (Vec<(usize, usize)>, usize) {
    let real = ranges.len();
    let visible = real.min(MAX_SEGMENTS);
    let out: Vec<(usize, usize)> = (0..visible)
        .map(|i| {
            let (start, end) = ranges[i];
            if i == visible - 1 && real > MAX_SEGMENTS {
                (start, ranges[real - 1].1)
            } else {
                (start, end)
            }
        })
        .collect();
    let clamped_focus = if visible == 0 { 0 } else { focus.min(visible - 1) };
    (out, clamped_focus)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: Backspace pressed with an empty preedit (passed
    /// through to the app), a letter typed before Backspace is let go,
    /// then the Backspace release. The release must reach the app, or
    /// Wayland clients auto-repeat Backspace and delete text by
    /// themselves. The letter's own release is still consumed.
    #[test]
    fn passthrough_backspace_release_not_eaten_while_composing() {
        let rel = dispatch::RELEASE_MASK;
        let bs = dispatch::KEY_BACKSPACE;
        unsafe {
            let ctx = bonolith_context_new();
            assert!(!ctx.is_null());
            assert!(!bonolith_handle_key(ctx, bs, 0), "idle Backspace passes through");
            assert!(bonolith_handle_key(ctx, b'k' as u32, 0), "letter starts preedit");
            assert!(!bonolith_handle_key(ctx, bs, rel), "Backspace release must pass through");
            assert!(bonolith_handle_key(ctx, b'k' as u32, rel), "letter release consumed");
            bonolith_context_free(ctx);
        }
    }

    /// Under the MAX_SEGMENTS cap: every segment passes through
    /// unchanged and focus is preserved.
    #[test]
    fn compress_under_max_passthrough() {
        let ranges: Vec<(usize, usize)> = (0..10).map(|i| (i * 2, i * 2 + 2)).collect();
        let (out, focus) = compress_segments_for_display(&ranges, 3);
        assert_eq!(out, ranges);
        assert_eq!(focus, 3);
    }

    /// Exactly at the cap: also unchanged.
    #[test]
    fn compress_at_max_passthrough() {
        let ranges: Vec<(usize, usize)> = (0..MAX_SEGMENTS).map(|i| (i, i + 1)).collect();
        let (out, focus) = compress_segments_for_display(&ranges, MAX_SEGMENTS - 1);
        assert_eq!(out.len(), MAX_SEGMENTS);
        assert_eq!(out, ranges);
        assert_eq!(focus, MAX_SEGMENTS - 1);
    }

    /// Past the cap: the last visible slot absorbs every remaining
    /// segment's char range so `sum(char_len)` equals the full preedit
    /// length. Devin PR #3 #5.
    #[test]
    fn compress_over_max_merges_tail_no_text_loss() {
        // 40 segments, each 1 char → total 40 chars.
        let ranges: Vec<(usize, usize)> = (0..40).map(|i| (i, i + 1)).collect();
        let (out, _focus) = compress_segments_for_display(&ranges, 0);
        assert_eq!(out.len(), MAX_SEGMENTS);
        // Slots 0..31 pass through; slot 31 absorbs chars 31..40.
        assert_eq!(out[0], (0, 1));
        assert_eq!(out[MAX_SEGMENTS - 2], (30, 31));
        assert_eq!(out[MAX_SEGMENTS - 1], (31, 40));
        // Sum of char_len across visible slots covers the full preedit
        // (0..40) — nothing goes invisible.
        let total: usize = out.iter().map(|(s, e)| e - s).sum();
        assert_eq!(total, 40);
    }

    /// Focus past the cap is clamped to the last visible slot so
    /// Fcitx5's `i == focus_index` still matches something.
    #[test]
    fn compress_clamps_focus_past_max() {
        let ranges: Vec<(usize, usize)> = (0..40).map(|i| (i, i + 1)).collect();
        let (_, focus) = compress_segments_for_display(&ranges, 35);
        assert_eq!(focus, MAX_SEGMENTS - 1);
    }

    /// Focus inside the visible window stays put even when the total
    /// exceeds the cap.
    #[test]
    fn compress_preserves_focus_when_visible() {
        let ranges: Vec<(usize, usize)> = (0..40).map(|i| (i, i + 1)).collect();
        let (_, focus) = compress_segments_for_display(&ranges, 7);
        assert_eq!(focus, 7);
    }

    /// Empty input degrades gracefully — no panic, focus stays at 0.
    #[test]
    fn compress_empty_input() {
        let (out, focus) = compress_segments_for_display(&[], 0);
        assert!(out.is_empty());
        assert_eq!(focus, 0);
    }

    // ── NULL-safety regressions (Devin PR #3 #6) ────────────────────
    //
    // Every extern "C" entry point on this file used to blindly
    // dereference its `*mut BonolithContext` / `*const c_char`
    // arguments. `ffi_boundary` only catches panics, not the UB
    // triggered by dereferencing NULL — the process would SEGV before
    // it could recover. Each entry point now guards its pointer
    // arguments with a null check; these tests call every wrapper
    // directly from Rust to lock the contract in place.

    #[test]
    fn null_ctx_handle_key_returns_false() {
        let ok = unsafe { bonolith_handle_key(ptr::null_mut(), b'a' as u32, 0) };
        assert!(!ok);
    }

    #[test]
    fn null_ctx_state_queries_return_defaults() {
        assert!(unsafe { bonolith_get_preedit(ptr::null_mut()) }.is_null());
        assert!(unsafe { bonolith_poll_commit(ptr::null_mut()) }.is_null());
        assert!(!unsafe { bonolith_is_converting(ptr::null_mut()) });
        assert!(!unsafe { bonolith_rerank_pending(ptr::null_mut()) });
        assert!(!unsafe { bonolith_poll_apply_rerank(ptr::null_mut()) });
        assert!(!unsafe { bonolith_has_preedit(ptr::null_mut()) });
        assert!(unsafe { bonolith_composed_text(ptr::null_mut()) }.is_null());
        assert_eq!(unsafe { bonolith_segment_count(ptr::null_mut()) }, 0);
        assert_eq!(unsafe { bonolith_focus_index(ptr::null_mut()) }, 0);
        assert_eq!(unsafe { bonolith_segment_start_chars(ptr::null_mut(), 0) }, 0);
        assert_eq!(unsafe { bonolith_segment_char_len(ptr::null_mut(), 0) }, 0);
        assert_eq!(unsafe { bonolith_candidate_count(ptr::null_mut()) }, 0);
        assert!(unsafe { bonolith_candidate_text(ptr::null_mut(), 0) }.is_null());
        assert_eq!(unsafe { bonolith_selected_index(ptr::null_mut()) }, 0);
    }

    #[test]
    fn null_ctx_mutating_ops_are_noops() {
        // No return values to inspect; the contract is "does not
        // dereference NULL". The test passes when the calls simply
        // return instead of aborting the test binary with a SEGV.
        unsafe {
            bonolith_reset(ptr::null_mut());
            bonolith_commit_input(ptr::null_mut());
            bonolith_context_free(ptr::null_mut());
        }
    }

    #[test]
    fn null_ui_state_out_pointer_is_ignored() {
        // Both null: neither ctx nor out gets touched — no crash.
        unsafe {
            bonolith_get_ui_state(ptr::null_mut(), ptr::null_mut());
        }
    }

    #[test]
    fn null_dict_paths_return_error_sentinels() {
        assert!(!unsafe { bonolith_dict_add_entry(ptr::null(), ptr::null()) });
        assert!(!unsafe {
            bonolith_dict_delete_entry_by_identity(ptr::null(), ptr::null())
        });
        assert!(!unsafe {
            bonolith_dict_update_entry_by_identity(
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        });
        assert!(!unsafe { bonolith_dict_export(ptr::null()) });
        assert_eq!(unsafe { bonolith_dict_import(ptr::null()) }, -1);
    }
}
