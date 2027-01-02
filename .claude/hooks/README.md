# Hooks

Checks that run by themselves while Claude Code works, so they do not depend on
Claude remembering them.

| File | Event | Does | Generic? |
|------|-------|------|----------|
| `../settings.json` | - | Connects the scripts to the events | yes |
| `guard-branch.sh` | PreToolUse | Blocks the Edit/Write tools and `git commit` on a protected branch; shell edits (`sed -i`) are only stopped at the commit | yes |
| `guard-rules.sh` | PreToolUse | Blocks shell commands matching a `deny_command` and edits to `generated` files, with the reason | yes |
| `check-edit.sh` | PostToolUse | Quick check of the edited file | yes |
| `run-checks.sh` | Stop, SessionStart | Runs the tests for whatever changed | yes |
| `lib.sh` | - | Loads the config | yes |
| `../checks.conf` | - | Branches, test commands, watched paths, denied commands, generated files | **no, per project** |

## How the end-of-turn check behaves

- Nothing relevant changed since the last pass: runs nothing.
- Something changed: runs the matching suites in parallel. On failure Claude gets
  the end of the output and continues working.
- A suite that exits 77 counts as skipped, not passed, so it runs again next turn
  (used for a build that is not configured on this machine).
- Same files still failing: does not run or block again, only shows a warning, so
  Claude can stop and explain. The next change runs the checks again.

Results are in `.git/claude-checks/`. Run by hand with `.claude/hooks/run-checks.sh`.

## Using it in another repository

1. Copy `.claude/settings.json` (merge it if one exists) and `.claude/hooks/`.
2. Write a `.claude/checks.conf` for that project: protected branches, one `suite`
   per test command, `on_edit` for quick checks, and optionally `deny_command`
   and `generated` for commands and files Claude must leave alone.
3. Run `.claude/hooks/run-checks.sh` once and see that every suite passes.

Requires bash 4+, git, jq and `sha256sum`. macOS ships an older bash.
