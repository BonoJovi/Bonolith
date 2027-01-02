---
name: fix-misconversion
description: Fix a Bonolith misconversion (誤変換) such as a wrong kanji, a wrong bunsetsu split or a wrong inflection. Use when the user reports that typing some reading converts badly, when adding conversion regression cases, and when changing dictionary ranking, POS connection costs, the segmenter or the LLM rerank.
---

# fix-misconversion

A misconversion is fixed only when a case proves it: the case goes into the dataset first, fails, then passes, and nothing else gets worse. The hermetic conversion suite is the CI gate, so a fix measured only by typing in one app can silently break other readings.

## 1. Record the case first

Append one line to `tests/conversion_cases/cases.jsonl` (format: `tests/conversion_cases/README.md`, `tests/conversion_cases/schema.json`):

- `id`: the next `case_NNNN` after the last line
- `input_hiragana`: what was typed, as hiragana
- `expected`: the correct surface per bunsetsu; `expected_readings`: the same split as hiragana. Joined, the readings must equal `input_hiragana`
- `category`: `segmentation` / `word_choice` / `inflection` / `both`
- `pos_solvable`: `yes` if POS connection and dictionary data can solve it in principle, `partial` if it needs co-occurrence or left context, `no` if only meaning decides (the LLM's job). Only `yes` cases count toward the CI gate, so do not mark a case `yes` unless it really is
- `actual`: what Bonolith produced, if known; `source`: `user_reported` for a user report, `regression` for a guard after a fix; `date_collected`: today; `bonolith_version`: from `Cargo.toml`

Saving the file runs `scripts/check_conversion_cases.py` automatically. Fix anything it reports.

## 2. Measure before changing anything

```bash
cargo test --release --test conversion_quality -- --nocapture 2>&1 | tee /tmp/before.txt
```

Write down the new case's lines (` case_NNNN ... REFINE` for the split, ` case_NNNN ... MISS want=... got=...` for the Top-1 surface), the overall hermetic Top-1, and the `Gate: pos_solvable=yes` line. Do not read `src/core/dictionary/builtin_dict.rs`; look up a reading with `grep -n '("<reading>",' src/core/dictionary/builtin_dict.rs` to see the surfaces, POS and frequencies the segmenter starts from.

## 3. Pick the layer that is actually wrong

Fix the cause in the narrowest place that explains it. From narrowest to widest:

| Symptom | Where | Notes |
|---------|-------|-------|
| An everyday word loses to a rare homophone with no context | `PRIORITY_OVERRIDES` in `src/core/dictionary/mod.rs` | Raise the everyday surface just above its group, with a `// was N, below X` comment. Never for pairs that only context decides (雨/飴, 箸/橋): those are the LLM's |
| An inflected form is missing or split wrongly | the generated-forms code in `src/core/dictionary/mod.rs` | Check every verb class the change touches (五段, 一段, カ変, サ変) |
| Wrong split between two POS | connection-cost adjustments in `src/core/dictionary/mod.rs` / `connection_cost()` | `src/core/dictionary/connection_cost.rs` itself is generated; adjust on top of it |
| Right candidates, wrong order after the pipeline | `src/engine/mod.rs` (segmentation filter, candidate composition) or `src/core/grammar/mod.rs` | Affects every reading; expect to rerun the whole suite |
| Only the live LLM gets it wrong | `src/core/llm/` rerank | Measure with the live layer (step 5); the hermetic suite uses `MockScorer` |

Never edit `builtin_dict.rs` or `connection_cost.rs` by hand (a hook blocks it): regenerating them from IPADIC would undo the fix.

Add a unit test next to the change (for example an assertion in `priority_overrides_promote_everyday_words`) so the reason is kept with the code.

## 4. Measure again

```bash
cargo test --release --test conversion_quality -- --nocapture 2>&1 | tee /tmp/after.txt
diff <(grep -E '^ case_|^Gate' /tmp/before.txt) <(grep -E '^ case_|^Gate' /tmp/after.txt)
```

- The new case passes, or you can say why it cannot yet (then keep it, it documents the gap)
- No other case turned from pass to fail. If one did, the fix is too broad: narrow it, do not drop or edit the other case
- If the `yes` bucket improved, raise `YES_GATE_PCT` in `tests/conversion_quality.rs` to just below the new value, with the date and the new baseline in its comment. Never lower it

## 5. Live layer (optional, needs llama-server)

```bash
cargo test --release --test conversion_quality -- --ignored --nocapture live
```

Only when the change touches the rerank or the case is `partial` / `no`. It reports rather than gates, because the score depends on the served model.

## 6. Report and commit

- Commit message `fix(dictionary): ...` / `fix(conversion): ...` with the readings that changed (`になることを → に鳴子とを` style) and the Top-1 before and after (`Hermetic Top-1 64.8% → 70.4% (yes-gate 74.2% → 83.9%)`)
- To see it in a real app: `cargo build --release`, then `./scripts/install.sh`, then ask the user to type the reading. The LLM rerank and the user's own learning can still reorder candidates there; the hermetic suite is the reference
