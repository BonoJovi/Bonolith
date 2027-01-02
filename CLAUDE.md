# Bonolith Project Context

## Project

- **Type**: Japanese AI Input Method for Linux (IBus + Fcitx5)
- **Purpose**: LLM-based intelligent Japanese input method
- **Version**: v3.1.18
- **Branch**: `dev` for development, `main` for releases
- **Stack**: Rust 2024 core (`rlib` + `cdylib`); IBus engine in pure Rust over D-Bus (zbus); Fcitx5 addon in C++ calling the Rust core through C FFI; optional LLM rerank over HTTP to a local llama-server; SQLite (rusqlite) for the user dictionary and learning; Python GTK dialog for word registration
- **Size**: search for the symbol first. Do not read the large files whole: `src/core/dictionary/builtin_dict.rs` (340k generated lines), `src/core/dictionary/mod.rs`, `src/engine/mod.rs`, `src/core/store.rs`, `src/ibus/engine_impl.rs`

## Essential Rules

1. **All code changes on `dev` branch** — merge to `main` for releases only
2. **Version files**: Update all 6 files simultaneously — `Cargo.toml`, `README.md`, `data/bonolith.xml`, `fcitx5/bonolith-addon.conf`, `fcitx5/CMakeLists.txt`, `CLAUDE.md` (the `**Version**` line above). `cargo build --release` regenerates `Cargo.lock` — commit it too.
3. **No `unwrap()` in production Rust** — always use `Result<T, E>`. Allowed in `#[cfg(test)]` modules and `tests/`. Poison recovery on a lock is fine: use `lock_recover()` / `read_recover()` / `write_recover()` from `src/sync.rs` rather than writing `.unwrap_or_else(|e| e.into_inner())` again
4. **Commit messages**: English, conventional format `type(scope): description`
5. **Release**: Use `/release`. **Never merge dev → main directly** — the release ships through a `gh pr create -B main -H dev` PR so CodeRabbit reviews the whole batch before tagging (Devin is not used). While the repo has fewer than 10 stars, auto-review is skipped: comment `@coderabbitai review` on the PR (see `/release` step 4), and don't push to dev while that review is running.
6. **Generated files**: never edit `src/core/dictionary/builtin_dict.rs` or `src/core/dictionary/connection_cost.rs` by hand. Regenerate them (README "辞書の再生成"). Ranking corrections go in `PRIORITY_OVERRIDES` in `src/core/dictionary/mod.rs`, so they survive regeneration
7. **FFI**: a change to an `extern "C" fn` in `src/ffi.rs` changes `fcitx5/bonolith_ffi.h` in the same commit. Nothing may panic across the FFI boundary: keep new functions inside the existing panic guard in `src/ffi.rs`

## Automatic Checks

Hooks in `.claude/settings.json` enforce these automatically:

| When | What |
|------|------|
| Before an edit or `git commit` | Blocked while `main` is checked out (rule 1). Files changed through the shell are only stopped at the commit |
| Before a shell command | Blocked: `sudo`, restarting or killing IBus/Fcitx5, copying into `/usr` (use `./scripts/install.sh`), `git push` to `main` (rule 5) |
| Before an edit | Blocked on the generated files (rule 6) |
| After an edit | JSON / shell / Python / XML syntax; `tests/conversion_cases/cases.jsonl` against its schema; FFI header agreement (rule 7) |
| End of a turn | If related files changed: clippy `unwrap_used` and Rust naming style (rule 3), `cargo test --release` (includes the conversion-quality gate), FFI header agreement, the Fcitx5 addon build (only where `fcitx5/build` is configured), and docs-sync (links, paths, and the rule 2 version sextet) |

- When a check fails, fix the cause. Never skip, delete, `#[ignore]` or loosen a test, or lower `YES_GATE_PCT` in `tests/conversion_quality.rs`, to get past it. Raise the gate when accuracy improves
- Run them by hand: `.claude/hooks/run-checks.sh [rust|ffi|fcitx5|docs]`
- What runs is set in `.claude/checks.conf`; how the hooks work: `.claude/hooks/README.md`

## Architecture Invariants

- **Never block the input loop**: IBus and Fcitx5 call into the engine on their main thread. Anything slow (LLM, disk, subprocess) runs in the background with a wall-clock bound; the rerank deadline (`RERANK_TOTAL_BUDGET` in `src/engine/mod.rs`) is the pattern to copy. With no llama-server, conversion must still work (dictionary-only ranking)
- **`ConversionState`**: every `ConversionState { ... }` literal fills in `initial_from_learned`
- **SQLite**: writes that must hold an invariant across statements run in one transaction (`src/core/store.rs`)
- **Word-register IPC** (`src/ibus/`): the `reading|surface` line splits on the first `|`. `|` is rejected in the reading, allowed in the surface. A third field means moving to a tab or NUL separator, never a second `|`
- **Fcitx5 addon** (`fcitx5/bonolith_engine.cpp`): spawn processes with `posix_spawn` and `pipe2(O_CLOEXEC)`, no shell. Never `popen("sh -c …")` or `system()` with user text; text from zenity or the GTK dialog is untrusted
- **Tests are hermetic**: `SharedCore::new_hermetic` uses the built-in dictionary, no learned history and the deterministic `MockScorer`. Tests that need a live llama-server are `#[ignore]`, and CI never runs them

## Working Practices

- **Misconversion**: use the `fix-misconversion` skill. Add the case to `tests/conversion_cases/cases.jsonl` first, then fix, and report the hermetic Top-1 before and after
- **Bug fix**: write a failing test first, then fix. Unit tests live in the `#[cfg(test)] mod tests` at the bottom of the file; pipeline-level quality lives in `tests/conversion_quality.rs`
- **Key handling**: both frontends go through the shared dispatch in `src/engine/dispatch.rs`. Change behaviour there, not in one frontend, so IBus and Fcitx5 stay the same
- **Docs**: after changing what README or other docs describe, follow the `docs-sync` skill
- **Trying a change for real**: `cargo build --release`, then `./scripts/install.sh` (restarts both daemons), then ask the user to type in a real app. Tests do not show the candidate window or preedit
- **User data**: `~/.local/share/bonolith/` (`dict.sqlite`, and `conversions.jsonl` when `BONOLITH_LOG_CONVERSIONS=1`). Never delete or overwrite it; it holds the user's learning. `conversions.jsonl` holds raw typed text, so do not paste it anywhere
- **Dependencies**: CI has no `cargo audit`; check RustSec advisories by hand when bumping crates (zbus, tokio, ureq, rusqlite)

## Install & Restart

Install is done via `scripts/install.sh`, which handles both IBus and
Fcitx5, restarts daemons, and internally escalates for `/usr/bin` writes.
**Do not** prefix `sudo` and **do not** invoke `cp`/`pkill`/`ibus-daemon`
directly — the script is the only supported path.

```bash
# Rust build (always required after src/ changes)
cargo build --release

# Fcitx5 addon rebuild (only when fcitx5/*.cpp or CMakeLists changed)
(cd fcitx5/build && cmake .. -DCMAKE_INSTALL_PREFIX=/usr && make)

# Install both frontends + restart daemons
./scripts/install.sh
```

## Commands

```bash
cargo build --release  # Build
cargo test --release   # Tests, as CI runs them (the debug build of the dictionary is slow)
cargo test --release --test conversion_quality -- --nocapture  # Per-case conversion report and Top-1
cargo test --release --test conversion_quality -- --ignored --nocapture live  # Live LLM layer (needs llama-server)
.claude/hooks/run-checks.sh  # Every automatic check
python3 .claude/skills/docs-sync/scripts/docs_check.py  # Docs and version sextet
```

## On-Demand Context

Load with `@` when needed:
- Developer Profile: `@.ai-context/shared/developer/YOSHIHIRO_NAKAHARA_PROFILE.md`
- Methodology: `@.ai-context/shared/methodology/AI_COLLABORATION.md`
- Insights: `@.ai-context/shared/insights/INSIGHTS_OVERVIEW.md`
- Conversion cases: `tests/conversion_cases/README.md`
