# docs-sync config format

The config is one JSON file, `docs/docs-sync.json` unless `--config` says otherwise. Every key is optional except where noted. Paths are relative to the repository root.

**Globs**: `*` matches within one folder, `**/` any number of folders. A key that takes globs accepts one string or a list.

**ignore maps**: wherever a rule has `ignore`, it is an object whose keys are the things to skip and whose values say why, so the reason stays next to the exception:

```json
"ignore": { "src/new-feature.rs": "example name in the conventions" }
```

Only files tracked by git (or new and not ignored) count as existing.

---

## Which documents are checked

```json
"docs": ["**/*.md"],
"exclude": ["CHANGELOG*.md", "docs/etc/**"],
"history": {
  "banner": "Historical record",
  "files": ["docs/design/old/*.md"]
}
```

| Key | Meaning |
|-----|---------|
| `docs` | Documents to check. Default `**/*.md` |
| `exclude` | Documents never checked (changelogs, drafts, vendored files) |
| `history.files` | Records of past work. Skipped by every check except `history`, and by `pairs` |
| `history.banner` | Regex that must match within the first 15 lines of each history file |

---

## links

Checks relative links and their `#anchors` (GitHub heading slugs). Web links are not fetched.

```json
"links": { "ignore": { "../wiki/Home.md": "lives in the wiki" } }
```

## paths

Finds file paths written in the text and reports those that do not exist.

```json
"paths": {
  "prefixes": ["src/", "res/", "docs/", "scripts/"],
  "extensions": ["rs", "js", "sql", "md", "sh"],
  "ignore": { "src/new_service.rs": "example of a new file" }
}
```

A path is a word that starts with one of `prefixes` and ends with one of `extensions`.

---

## symbols

Items in the code that the docs must describe one by one: commands, tables, endpoints. Each item needs a heading in the docs, and each member of the item (argument, column) must appear in its section.

```json
"symbols": [{
  "name": "commands",
  "source": [{
    "files": "src/lib.rs",
    "block": "generate_handler!\\[([\\s\\S]*?)\\]",
    "strip": "//.*$",
    "item": "(?:\\w+::)*(?P<name>\\w+)\\s*(?:,|\\Z)"
  }, {
    "files": "src/commands/*.rs",
    "members_only": true,
    "strip": "//.*$",
    "item": "fn\\s+(?P<name>\\w+)\\s*\\((?P<members>[^)]*)\\)",
    "member": "(?P<name>\\w+)\\s*:(?!:)"
  }],
  "ignore_members": ["state", "_.*"],
  "heading": "`?(?P<name>[a-z][a-z0-9_]+)`?",
  "documented_member": "^- `(?P<name>\\w+)`",
  "docs": { "ja": "docs/ja/api/*.md", "en": "docs/en/api/*.md" },
  "ignore": { "internal_command": "not called by the screens" }
}]
```

| Key | Meaning |
|-----|---------|
| `source` | One or more places to read items from. Items found in several sources are merged, and so are their members |
| `source.files` | Glob of code files |
| `source.strip` | Regex removed from the text first (comments) |
| `source.block` | Regex whose group 1 limits the search to part of the file |
| `source.item` | Regex with a `name` group, and optionally a `members` group |
| `source.member` | Regex with a `name` group, run over the `members` text |
| `source.members_only` | `true`: this source only adds members to items other sources found, and defines no item itself. Use it when one place lists what exists (a registration list) and another describes it (the function definitions), so an unregistered function is not taken for a command |
| `ignore_members` | Regexes of member names that need no mention |
| `heading` | Regex matched against whole headings; its `name` group names the item described |
| `documented_member` | Optional regex run over a section; each `name` it finds must be a real member, so removed columns or arguments are caught |
| `docs` | Groups of documents, each checked separately (one group per language) |

Reports: item not documented, documented twice, documented but not in the code, member not mentioned, member documented but not in the code. `docs_check.py facts NAME` prints what the sources produce, to test the regexes.

## entries

Names listed in table rows or bullet lists that must still exist in the code. Use it for catalogs that list some, not all, items: tests, files, error codes.

```json
"entries": [{
  "name": "rust-tests",
  "docs": "docs/testing/*/BACKEND_TEST_INDEX.md",
  "row": "^\\| `(?P<name>\\w+)` \\|.*\\| (?P<file>src/\\S+\\.rs) \\|$",
  "source": { "files": "src/**/*.rs", "item": "#\\[test\\]\\s*fn\\s+(?P<name>\\w+)" },
  "complete": false
}, {
  "name": "jest-files",
  "docs": "docs/testing/*/FRONTEND_TEST_INDEX.md",
  "row": "^### (?P<name>[\\w./-]+\\.test\\.js)",
  "source": { "files": "tests/frontend/**/*.js", "strip_prefix": "tests/frontend/" },
  "complete": "\\.test\\.js$"
}]
```

| Key | Meaning |
|-----|---------|
| `row` | Regex run on each line; `name` is the listed name, optional `file` is where the row says it is defined |
| `source` | Like `symbols.source` with `files` and `item`. Without `item`, the names are the file paths minus `strip_prefix` |
| `complete` | `true` also reports items in the code that no row lists; a regex does so only for names it matches (list helper files if you like, but only test files are required). Each document is checked on its own, so a translation that misses a row is caught |

## values

A value written in the docs that must equal a value in the code.

```json
"values": [{
  "name": "version",
  "source": { "file": "Cargo.toml", "regex": "^version = \"([^\"]+)\"" },
  "docs": [{ "files": "README.md", "regex": "Version-([0-9.]+)-" }]
}, {
  "name": "command-count",
  "source": { "count_symbols": "commands" },
  "docs": [{ "files": "docs/INDEX.md", "regex": "(\\d+) commands" }]
}]
```

`source` is one of: `file` + `regex` (group 1), `count_symbols` (number of items of a `symbols` rule), `count_files` (number of files matching a glob). Each `docs[].regex` must match at least once in each file, and its group 1 must equal the value.

## pairs

Translations: every document under `left` has one under `right` and the other way round, with the same heading levels in the same order.

```json
"pairs": [{
  "left": "docs/ja/",
  "right": "docs/en/",
  "names": { "docs/ja/MANUAL.md": "docs/en/MANUAL_en.md" },
  "loose": { "docs/ja/TEST_INDEX.md": "the English one is a summary" },
  "ignore": { "docs/en/POLICY.md": "both languages in one file" }
}]
```

| Key | Meaning |
|-----|---------|
| `names` | Left path to right path, when the file names differ |
| `loose` | Left documents whose counterpart must exist but may be structured differently |
| `ignore` | Documents on either side that need no counterpart |

## index

An index page must link to every document of a kind.

```json
"index": [{ "page": "docs/INDEX.md", "must_link": "docs/**/*.md", "ignore": { "docs/etc/draft.md": "not published" } }]
```

## mentions

A structure page must name every file of a kind, so adding or removing a file is noticed.

```json
"mentions": [{
  "page": "docs/STRUCTURE.md",
  "files": ["src/**/*.rs", "res/js/*.js"],
  "exclude": ["**/unit_tests/**"],
  "match": "basename"
}]
```

`match` is `basename` (the file name alone must appear anywhere on the page, default), `path` (the whole path must appear), or `section` (the file name must appear in the section whose heading names its folder in backticks, such as `` `src/commands/` ``, or the nearest parent folder; the whole page when none does). Use `section` when files in different folders share a name.

---

## map (for `impact`)

Not used by `check`. `impact --since REF` lists, for each code file changed since REF, the documents mapped to it, and marks those not changed yet.

```json
"map": [
  { "code": "src/commands/*.rs", "docs": "docs/*/api/*.md" },
  { "code": ["res/sql/dbaccess.sql", "src/db.rs"], "docs": "docs/*/design/DATABASE_DESIGN*.md" }
],
"map_ignore": ["**/*.md", "**/unit_tests/**"]
```

Changed files that match no `code` and no `map_ignore` are listed at the end, so gaps in the map show up.
