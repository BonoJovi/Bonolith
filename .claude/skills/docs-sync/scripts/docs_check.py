#!/usr/bin/env python3
"""docs_check.py - find documentation that no longer matches the code.

This file is project-independent. Everything specific to a repository (which
files hold the code facts, which docs describe them, what to ignore) lives in
the config file, docs/docs-sync.json by default. See
../references/config.md for the format.

Usage:
  docs_check.py [check]            run every check; exit 1 if one fails
  docs_check.py impact --since REF docs that describe the code changed since REF
  docs_check.py facts [NAME]       print the facts extracted from the code

Needs Python 3.9+ and git. No other dependency.
"""
import argparse
import json
import os
import posixpath
import re
import subprocess
import sys
import unicodedata
from urllib.parse import unquote

DEFAULT_CONFIG = "docs/docs-sync.json"


def git(*args):
    done = subprocess.run(["git", "-c", "core.quotepath=off", *args],
                          capture_output=True, text=True, encoding="utf-8")
    if done.returncode != 0:
        sys.exit(f"git {' '.join(args)} failed: {done.stderr.strip()}")
    return done.stdout


def glob_re(pattern):
    """`**/` matches any number of folders, `*` stays inside one folder."""
    out = ""
    i = 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out, i = out + "(?:.*/)?", i + 3
        elif pattern.startswith("**", i):
            out, i = out + ".*", i + 2
        elif pattern[i] == "*":
            out, i = out + "[^/]*", i + 1
        else:
            out, i = out + re.escape(pattern[i]), i + 1
    return re.compile(out + r"\Z")


def as_list(value):
    return value if isinstance(value, list) else [value]


class Repo:
    def __init__(self):
        # Untracked files count too, so a new document can be checked before
        # it is committed. Files deleted from the working tree do not.
        listed = git("ls-files", "--cached", "--others", "--exclude-standard")
        self.files = sorted({f for f in listed.splitlines() if os.path.isfile(f)})
        self.file_set = set(self.files)
        self._text = {}

    def match(self, patterns):
        regexes = [glob_re(p) for p in as_list(patterns)]
        return [f for f in self.files if any(r.match(f) for r in regexes)]

    def text(self, path):
        if path not in self._text:
            with open(path, encoding="utf-8", errors="replace") as handle:
                self._text[path] = handle.read()
        return self._text[path]


def without_code_blocks(text):
    """Blank out fenced code, keeping the line numbers."""
    out, fence = [], None
    for line in text.split("\n"):
        mark = re.match(r"\s*(`{3,}|~{3,})", line)
        if fence is None and mark:
            fence = mark[1]
            out.append("")
        elif fence is not None:
            if mark and mark[1].startswith(fence) and line.strip() == mark[1]:
                fence = None
            out.append("")
        else:
            out.append(line)
    return "\n".join(out)


def headings(text):
    """(line number, level, title) of every Markdown heading."""
    found = []
    for number, line in enumerate(without_code_blocks(text).split("\n"), 1):
        match = re.match(r"(#{1,6})\s+(.*?)\s*#*\s*$", line)
        if match:
            found.append((number, len(match[1]), match[2]))
    return found


def github_slug(title):
    title = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", title)
    title = re.sub(r"<[^>]+>", "", title).replace("`", "").strip().lower()
    keep = []
    for char in title:
        if char == " ":
            keep.append("-")
        elif char in "-_" or unicodedata.category(char)[0] in "LNM":
            keep.append(char)
    return "".join(keep)


def anchors(text):
    seen, result = {}, set(re.findall(r'\b(?:id|name)="([^"]+)"', text))
    for _, _, title in headings(text):
        slug = github_slug(title)
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        result.add(slug if count == 0 else f"{slug}-{count}")
    return result


class Checker:
    def __init__(self, repo, config):
        self.repo = repo
        self.config = config
        self.problems = []
        history = config.get("history", {})
        self.history = set(repo.match(history.get("files", [])))
        excluded = set(repo.match(config.get("exclude", []))) | self.history
        self.docs = [f for f in repo.match(config.get("docs", ["**/*.md"]))
                     if f not in excluded]

    def report(self, check, where, message):
        self.problems.append((check, where, message))

    def ignored(self, check):
        return self.config.get(check, {}).get("ignore", {})

    # -- links -------------------------------------------------------------
    def check_links(self):
        ignore = self.ignored("links")
        for doc in self.docs:
            body = without_code_blocks(self.repo.text(doc))
            for number, line in enumerate(body.split("\n"), 1):
                line = re.sub(r"`[^`]*`", "", line)
                for target in re.findall(r"\]\(<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\)", line):
                    if re.match(r"[a-zA-Z][a-zA-Z+.-]*:|//", target) or target in ignore:
                        continue
                    path, _, anchor = target.partition("#")
                    # Links may percent-encode non-ASCII names and headings.
                    path, anchor = unquote(path), unquote(anchor)
                    full = posixpath.normpath(posixpath.join(posixpath.dirname(doc), path)) if path else doc
                    if not os.path.exists(full):
                        self.report("links", f"{doc}:{number}", f"broken link: {target}")
                    elif anchor and full in self.repo.file_set and full.endswith(".md") \
                            and anchor not in anchors(self.repo.text(full)):
                        self.report("links", f"{doc}:{number}", f"no such heading: {target}")

    # -- paths -------------------------------------------------------------
    def check_paths(self):
        settings = self.config.get("paths")
        if not settings:
            return
        ignore = settings.get("ignore", {})
        prefix = "|".join(re.escape(p) for p in settings["prefixes"])
        extension = "|".join(re.escape(e) for e in settings["extensions"])
        regex = re.compile(rf"(?<![\w/.~-])(?:\./)?((?:{prefix})[\w./-]*\.(?:{extension}))\b")
        for doc in self.docs:
            for number, line in enumerate(self.repo.text(doc).split("\n"), 1):
                for path in regex.findall(line):
                    if path not in self.repo.file_set and path not in ignore:
                        self.report("paths", f"{doc}:{number}", f"no such file: {path}")

    # -- symbols -----------------------------------------------------------
    def facts(self, rule):
        """{name: [members]} read from the code for one symbol rule."""
        found = {}
        # Sources marked "members_only" add members to names other sources
        # define, and never define a name themselves (for example: names come
        # from a registration list, arguments from the function definitions).
        sources = sorted(as_list(rule["source"]), key=lambda one: bool(one.get("members_only")))
        for source in sources:
            item = re.compile(source["item"], re.M)
            member = re.compile(source["member"], re.M) if "member" in source else None
            for path in self.repo.match(source["files"]):
                text = self.repo.text(path)
                if "strip" in source:
                    text = re.sub(source["strip"], "", text, flags=re.M)
                for block in (re.findall(source["block"], text) if "block" in source else [text]):
                    for match in item.finditer(block):
                        if source.get("members_only") and match["name"] not in found:
                            continue
                        members = found.setdefault(match["name"], [])
                        if member:
                            for one in member.finditer(match["members"]):
                                if one["name"] not in members:
                                    members.append(one["name"])
        skip = [re.compile(p) for p in rule.get("ignore_members", [])]
        return {name: [m for m in members if not any(s.fullmatch(m) for s in skip)]
                for name, members in found.items()}

    def check_symbols(self):
        for rule in self.config.get("symbols", []):
            label = f"symbols/{rule['name']}"
            facts = self.facts(rule)
            if not facts:
                self.report(label, "config", "the source patterns match nothing in the code")
                continue
            ignore = rule.get("ignore", {})
            heading = re.compile(rule["heading"])
            for group, files in rule["docs"].items():
                sections = {}
                if not self.repo.match(files):
                    self.report(label, "config", f"docs/{group} matches no document: {files}")
                for doc in self.repo.match(files):
                    lines = self.repo.text(doc).split("\n")
                    titles = headings(self.repo.text(doc))
                    for index, (number, level, title) in enumerate(titles):
                        match = heading.fullmatch(title)
                        if not match:
                            continue
                        end = next((n for n, l, _ in titles[index + 1:] if l <= level), len(lines) + 1)
                        section = "\n".join(lines[number:end - 1])
                        sections.setdefault(match["name"], []).append((f"{doc}:{number}", section))
                for name in facts:
                    if name not in sections and name not in ignore:
                        self.report(label, group, f"not documented: {name}")
                for name, places in sections.items():
                    if name in ignore:
                        continue
                    if name not in facts:
                        for where, _ in places:
                            self.report(label, where, f"documented but not in the code: {name}")
                        continue
                    if len(places) > 1:
                        self.report(label, places[1][0], f"documented twice: {name} (also {places[0][0]})")
                    where, section = places[0]
                    for one in facts[name]:
                        if not re.search(rf"(?<!\w){re.escape(one)}(?!\w)", section):
                            self.report(label, where, f"{name}: '{one}' is not described")
                    if "documented_member" in rule:
                        for one in re.finditer(rule["documented_member"], section, re.M):
                            if one["name"] not in facts[name]:
                                self.report(label, where, f"{name}: '{one['name']}' is not in the code")

    # -- values ------------------------------------------------------------
    def value_of(self, source):
        if "count_symbols" in source:
            rule = next(r for r in self.config["symbols"] if r["name"] == source["count_symbols"])
            return str(len(self.facts(rule)))
        if "count_files" in source:
            return str(len(self.repo.match(source["count_files"])))
        if source["file"] not in self.repo.file_set:
            return None
        match = re.search(source["regex"], self.repo.text(source["file"]), re.M)
        return match[1] if match else None

    def check_values(self):
        for rule in self.config.get("values", []):
            label = f"values/{rule['name']}"
            expected = self.value_of(rule["source"])
            if expected is None:
                self.report(label, "config", "cannot read the value from the code")
                continue
            for target in rule["docs"]:
                if not self.repo.match(target["files"]):
                    self.report(label, "config", f"docs matches no document: {target['files']}")
                for doc in self.repo.match(target["files"]):
                    text = self.repo.text(doc)
                    found = list(re.finditer(target["regex"], text, re.M))
                    if not found:
                        self.report(label, doc, "the value is no longer in this document")
                    for match in found:
                        if match[1] != expected:
                            line = text.count("\n", 0, match.start(1)) + 1
                            self.report(label, f"{doc}:{line}", f"says {match[1]}, the code says {expected}")

    # -- pairs -------------------------------------------------------------
    def check_pairs(self):
        """Translations must exist and have the same heading structure."""
        for rule in self.config.get("pairs", []):
            ignore, loose = rule.get("ignore", {}), rule.get("loose", {})
            names = rule.get("names", {})
            back = {v: k for k, v in names.items()}
            left, right = rule["left"], rule["right"]
            for doc in self.repo.match(left + "**/*.md"):
                other = names.get(doc, right + doc[len(left):])
                if doc in ignore or doc in self.history or other in self.history:
                    continue
                if other not in self.repo.file_set:
                    self.report("pairs", doc, f"no counterpart: {other}")
                elif doc not in loose:
                    here = [h[1] for h in headings(self.repo.text(doc))]
                    there = [h[1] for h in headings(self.repo.text(other))]
                    if here != there:
                        self.report("pairs", doc, f"heading structure differs from {other} "
                                                  f"({len(here)} / {len(there)} headings)")
            for doc in self.repo.match(right + "**/*.md"):
                other = back.get(doc, left + doc[len(right):])
                if doc in self.history or other in self.history:
                    continue
                if doc not in ignore and other not in self.repo.file_set:
                    self.report("pairs", doc, f"no counterpart: {other}")

    # -- index -------------------------------------------------------------
    def check_index(self):
        for rule in self.config.get("index", []):
            page, linked = rule["page"], set()
            if page not in self.repo.file_set:
                self.report("index", page, "the index page does not exist")
                continue
            for target in re.findall(r"\]\(([^)#\s]+)", self.repo.text(page)):
                linked.add(posixpath.normpath(posixpath.join(posixpath.dirname(page), target)))
            for doc in self.repo.match(rule["must_link"]):
                if doc not in linked and doc != page and doc not in rule.get("ignore", {}):
                    self.report("index", page, f"does not link to {doc}")

    # -- mentions ----------------------------------------------------------
    def check_mentions(self):
        """A structure page must name every file of a kind, so a new file is noticed."""
        for rule in self.config.get("mentions", []):
            page = rule["page"]
            if page not in self.repo.file_set:
                self.report("mentions", page, "the page does not exist")
                continue
            text = self.repo.text(page)
            lines = text.split("\n")
            titles = headings(text)
            mode = rule.get("match", "basename")
            skip = [glob_re(p) for p in as_list(rule.get("exclude", []))]
            for path in self.repo.match(as_list(rule["files"])):
                if any(r.match(path) for r in skip):
                    continue
                name = path if mode == "path" else posixpath.basename(path)
                where = self.section_for(path, lines, titles) if mode == "section" else text
                if not re.search(rf"(?<![\w.-]){re.escape(name)}(?![\w-])", where):
                    self.report("mentions", page, f"does not mention {path}")

    @staticmethod
    def section_for(path, lines, titles):
        """Text of the section whose heading names the file's folder (or the
        nearest parent folder), so two files with the same name in different
        folders are told apart. The whole page when no heading names one."""
        folder = posixpath.dirname(path)
        while folder:
            # Every section naming this folder counts (a folder may be split
            # over several headings, such as screens and shared scripts).
            sections = []
            for index, (number, level, title) in enumerate(titles):
                if f"`{folder}/`" in title or f"`{folder}`" in title:
                    end = len(lines)
                    for later_number, later_level, _ in titles[index + 1:]:
                        if later_level <= level:
                            end = later_number - 1
                            break
                    sections.append("\n".join(lines[number - 1:end]))
            if sections:
                return "\n".join(sections)
            folder = posixpath.dirname(folder)
        return "\n".join(lines)

    # -- entries -----------------------------------------------------------
    def check_entries(self):
        """Names listed in table rows (tests, error codes) must still exist in the code."""
        for rule in self.config.get("entries", []):
            label = f"entries/{rule['name']}"
            where_defined = {}
            for source in as_list(rule["source"]):
                if "item" not in source:
                    # The names are the file paths themselves, minus a prefix.
                    prefix = source.get("strip_prefix", "")
                    for path in self.repo.match(source["files"]):
                        name = path[len(prefix):] if path.startswith(prefix) else path
                        where_defined.setdefault(name, set()).add(path)
                    continue
                item = re.compile(source["item"], re.M)
                for path in self.repo.match(source["files"]):
                    for match in item.finditer(self.repo.text(path)):
                        where_defined.setdefault(match["name"], set()).add(path)
            if not where_defined:
                self.report(label, "config", "the source patterns match nothing in the code")
                continue
            row = re.compile(rule["row"])
            complete = rule.get("complete")
            required = set(where_defined) - set(rule.get("ignore", {}))
            if isinstance(complete, str):
                # A regex: only matching names must be listed (helpers may be left out).
                required = {name for name in required if re.search(complete, name)}
            # A renamed index must not turn the check into a silent pass.
            if not self.repo.match(rule["docs"]):
                self.report(label, "config", f"docs matches no document: {rule['docs']}")
            for doc in self.repo.match(rule["docs"]):
                listed = set()
                for number, line in enumerate(self.repo.text(doc).split("\n"), 1):
                    match = row.search(line)
                    if not match:
                        continue
                    name = match["name"]
                    listed.add(name)
                    if name in rule.get("ignore", {}):
                        continue
                    if name not in where_defined:
                        self.report(label, f"{doc}:{number}", f"not in the code: {name}")
                    elif "file" in match.groupdict() and match["file"] not in where_defined[name]:
                        self.report(label, f"{doc}:{number}", f"{name} is in {', '.join(sorted(where_defined[name]))}, not {match['file']}")
                # Each document is checked on its own, so a translation that
                # misses a row is caught even when the other language has it.
                if complete:
                    for name in sorted(required - listed):
                        self.report(label, doc, f"not listed: {name}")

    # -- history -----------------------------------------------------------
    def check_history(self):
        """Records of past work are not kept in sync, so they must say so at the top."""
        banner = self.config.get("history", {}).get("banner")
        if not banner:
            return
        for doc in sorted(self.history):
            head = "\n".join(self.repo.text(doc).split("\n")[:15])
            if not re.search(banner, head):
                self.report("history", doc, "no history banner in the first 15 lines")

    def run(self):
        for check in (self.check_history, self.check_links, self.check_paths, self.check_symbols,
                      self.check_values, self.check_pairs, self.check_index,
                      self.check_entries, self.check_mentions):
            check()
        return self.problems


def command_check(repo, config):
    problems = Checker(repo, config).run()
    if not problems:
        print("OK: the checked documents match the code.")
        return 0
    current = None
    for check, where, message in sorted(problems, key=lambda p: p[0]):
        if check != current:
            print(f"\n[{check}]")
            current = check
        print(f"  {where}: {message}")
        if os.environ.get("GITHUB_ACTIONS"):
            path, _, line = where.partition(":")
            place = f"file={path}" + (f",line={line}" if line else "") if path in repo.file_set else ""
            print(f"::error {place}::[{check}] {message}")
    print(f"\n{len(problems)} problem(s) found.")
    return 1


def command_impact(repo, config, since):
    changed = git("diff", "--name-only", since, "--").splitlines()
    changed += git("ls-files", "--others", "--exclude-standard").splitlines()
    unmapped, rows = [], {}
    rules = [(rule, [glob_re(p) for p in as_list(rule["code"])]) for rule in config.get("map", [])]
    not_code = [glob_re(p) for p in config.get("map_ignore", ["**/*.md"])]
    for path in changed:
        hit = False
        for rule, regexes in rules:
            if any(r.match(path) for r in regexes):
                hit = True
                for doc in repo.match(rule["docs"]):
                    rows.setdefault(doc, []).append(path)
        if not hit and not any(r.match(path) for r in not_code):
            unmapped.append(path)
    for doc in sorted(rows):
        mark = "changed too" if doc in changed else "NOT changed"
        print(f"{doc}  ({mark})")
        for path in sorted(set(rows[doc])):
            print(f"    <- {path}")
    if unmapped:
        print("\nChanged files with no entry in \"map\":")
        for path in unmapped:
            print(f"    {path}")
    if not rows and not unmapped:
        print("No mapped code changed.")
    return 0


def command_facts(repo, config, name):
    checker = Checker(repo, config)
    for rule in config.get("symbols", []):
        if name in (None, rule["name"]):
            facts = checker.facts(rule)
            print(f"# {rule['name']} ({len(facts)})")
            for symbol, members in facts.items():
                print(f"{symbol}: {', '.join(members)}" if members else symbol)
    for rule in config.get("values", []):
        if name in (None, rule["name"]):
            print(f"# {rule['name']}: {checker.value_of(rule['source'])}")
    return 0


def main():
    parser = argparse.ArgumentParser(description="Find documentation that no longer matches the code.")
    parser.add_argument("command", nargs="?", default="check", choices=["check", "impact", "facts"])
    parser.add_argument("name", nargs="?", help="facts: show only this rule")
    parser.add_argument("--config", default=DEFAULT_CONFIG)
    parser.add_argument("--since", help="impact: compare with this commit, tag or branch")
    args = parser.parse_args()
    os.chdir(git("rev-parse", "--show-toplevel").strip())
    if not os.path.isfile(args.config):
        sys.exit(f"{args.config} not found. See references/config.md of the docs-sync skill.")
    with open(args.config, encoding="utf-8") as handle:
        config = json.load(handle)
    repo = Repo()
    if args.command == "impact":
        if not args.since:
            parser.error("impact needs --since REF")
        return command_impact(repo, config, args.since)
    if args.command == "facts":
        return command_facts(repo, config, args.name)
    return command_check(repo, config)


if __name__ == "__main__":
    sys.exit(main())
