---
description: Release checklist for Bonolith. Use when bumping the version, preparing a release commit or creating a release tag.
---

# Release Workflow

Release checklist for Bonolith. Run this before creating a release tag.

## Steps

### 1. Version Update

Update version in ALL 6 files simultaneously:
- `Cargo.toml` → `version = "X.Y.Z"`
- `README.md` → Version badge
- `data/bonolith.xml` → `<version>X.Y.Z</version>`
- `fcitx5/bonolith-addon.conf` → `Version=X.Y.Z`
- `fcitx5/CMakeLists.txt` → `project(fcitx5-bonolith VERSION X.Y.Z)`
- `CLAUDE.md` → `- **Version**: vX.Y.Z`

Verify all updated (the docs check compares all six, and `Cargo.lock` once
step 2 has rebuilt it, against `Cargo.toml`; it also runs at the end of every
Claude Code turn):
```bash
grep -n "X.Y.Z" Cargo.toml README.md data/bonolith.xml fcitx5/bonolith-addon.conf fcitx5/CMakeLists.txt CLAUDE.md
python3 .claude/skills/docs-sync/scripts/docs_check.py
```

### 2. Build & Test

```bash
cargo build --release
cargo test --release
.claude/hooks/run-checks.sh   # clippy, tests, FFI header, Fcitx5 addon, docs and versions
```

`cargo build` regenerates `Cargo.lock` with the new version — it must be
committed alongside the other bumps in step 3, otherwise `git status`
after the release commit shows a stale lockfile and a follow-up commit
is needed (v3.1.2 shipped without the lock bump and required a
force-push to recover). All tests must pass before proceeding.

### 3. Commit release bump on dev

```bash
git add Cargo.toml Cargo.lock README.md data/bonolith.xml fcitx5/bonolith-addon.conf fcitx5/CMakeLists.txt CLAUDE.md
git commit -m "release: vX.Y.Z"
git pull origin dev
git push origin dev
```

### 4. Open PR dev → main (CodeRabbit review gate)

**Never merge dev → main directly.** CodeRabbit's review
(`.coderabbit.yaml`) runs on PRs targeting `main` / `dev` (automatically
once the repo has 10+ stars, otherwise by manual request — see below); a
fast-forward merge from the terminal skips the review entirely, and
every fix in the release ships unreviewed (v3.1.10 hit this — 22 bug
fixes were reviewed only after release). Keep `[wip]` /
`[skip review]` out of the PR title — either one disables auto-review.

```bash
gh pr create -B main -H dev \
  --title "release: vX.Y.Z" \
  --body "$(git log --oneline main..dev)"
```

**Auto-review is skipped while the repo has fewer than 10 stars**
(CodeRabbit posts "This repository does not receive automatic reviews
because it has fewer than 10 stars"). Until then, request the review
manually right after opening the PR:

```bash
gh pr comment <PR#> --body "@coderabbitai review"
```

Don't push to dev while that review is running: a new head commit
aborts it ("Head commit changed") and it has to be requested again.

Wait for CodeRabbit to complete its review before merging. Address
findings on dev with follow-up commits (the PR updates in place);
comment `@coderabbitai review` on the PR to re-request review if needed.

### 5. Merge PR and tag

Once CodeRabbit's review is clean:

```bash
gh pr merge --merge   # or --squash if the release is one logical unit
git checkout main && git pull origin main
git tag vX.Y.Z
git push origin vX.Y.Z
```

### 6. Return to dev

```bash
git checkout dev && git merge main
git push origin dev
```
