---
name: docs-sync
description: Keep the repository's documentation in sync with the code, and write new documents. Use after changing code that documents describe (commands, tables, files, screens, tests), when asked to update, check or write documentation, before a release, and when setting up the docs check in another repository.
---

# docs-sync

Documents drift because nobody notices when the code they describe changes. This skill makes the drift visible with a checker, then gives a fixed procedure for fixing it.

Everything here is generic. What is specific to a repository lives in its config file (`docs/docs-sync.json` by default): which documents to check, which code holds the facts, which documents are pairs of translations, which are history. The format is in [references/config.md](references/config.md).

## The checker

```bash
python3 .claude/skills/docs-sync/scripts/docs_check.py            # check; exit 1 on problems
python3 .claude/skills/docs-sync/scripts/docs_check.py impact --since origin/dev   # which docs the changed code touches
python3 .claude/skills/docs-sync/scripts/docs_check.py facts commands               # what the checker reads from the code
```

It needs Python 3.9+ and git, nothing else. It checks:

| Check | Finds |
|-------|-------|
| links | Links to missing files or headings |
| paths | Paths in backticks or links that no longer exist |
| symbols | Code items (commands, tables) with no section in the docs, sections for items that are gone, members (arguments, columns) not mentioned |
| entries | Names listed in table rows (tests, files) that are gone or moved |
| values | Values copied from the code (a version, a count) that differ |
| pairs | A translation that is missing or has a different heading structure |
| index | Documents the index page does not link to |
| mentions | Files a structure page does not name |
| history | Records of past work without the history banner |

Projects usually run it at the end of every Claude Code turn and in CI, so a code change that leaves a document behind fails right away.

## When the check fails, or after changing code

1. Run the check. If you changed code, also run `impact --since <base branch>` to see which documents describe it, even where the check has no rule.
2. Read the code before writing. The code is the truth; old documents, comments and memory are not. Look up each argument, return type, error, limit and default you are about to write.
3. Fix the document, not the rule. Change the config only when the rule itself is wrong, such as an example path that is meant not to exist (`paths.ignore`, with the reason as the value).
4. Update every language in the same change, with the same headings in the same order. The pairs check compares heading structure.
5. Run the check again until it prints `OK`.

## Writing or rewriting a document

- **Decide the reader first**: user, developer, or AI assistant. Write only what that reader needs, and link to the other documents instead of repeating them.
- **Prefer generating to copying** when a document lists code facts (every command, every table). Write a small script that reads the code and produces the skeleton, and write the explanations by hand. Then the structure cannot drift.
- **Do not copy values that change**: versions, test counts, highest ids, line numbers. Say where the value lives (`Cargo.toml`, `cargo test -- --list`) or add a `values` rule so the check catches it.
- **Plain words, short sentences**. Explain domain terms (for example accounting terms) the first time they appear.
- **One fact, one place**. If two documents must say the same thing, one says it and the other links.
- **New document**: add it to the index page and its translation, and to `pairs` or `index` in the config if a rule should cover it.
- **Record of past work** (a design note, a test report): keep it, but put the history banner from the config right under the title, and add it to `history.files`. History is not updated afterwards.
- Update the "last updated" line of each document you change.

## Setting it up in another repository

1. Copy `.claude/skills/docs-sync/` as is.
2. Write the config (`docs/docs-sync.json`). Start with only `docs`, `exclude` and `paths`, run the check, and add rules one at a time: `symbols` for the code items the docs list, `pairs` for translations, `index` for the index page, `history` for old notes. [references/config.md](references/config.md) has the format and examples.
3. Bring the check to `OK`: fix the documents, mark history, ignore intentional examples.
4. Run it automatically: as a suite in the project's end-of-turn hook (for example a `suite docs '<command>' <paths>` line in `.claude/checks.conf`), and as a CI job on pull requests.
5. Mention the skill in the project's CLAUDE.md or documentation policy, so people know where the procedure is.
