#!/usr/bin/env python3
"""Quick check of tests/conversion_cases/cases.jsonl against schema.json.

Catches a broken case right after it is written, before the much slower
`cargo test --test conversion_quality` run: invalid JSON, missing required
fields, values outside the enums, a bad id or date, duplicate ids, and
`expected_readings` that do not rebuild `input_hiragana` or do not line up
1:1 with `expected`. Standard library only.

Usage: python3 scripts/check_conversion_cases.py [CASES_FILE]
"""
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_CASES = ROOT / "tests/conversion_cases/cases.jsonl"
SCHEMA = ROOT / "tests/conversion_cases/schema.json"


def check_case(case, schema):
    problems = []
    properties = schema["properties"]
    for field in schema["required"]:
        if field not in case:
            problems.append(f"missing required field '{field}'")
    for field, value in case.items():
        spec = properties.get(field)
        if spec is None:
            problems.append(f"unknown field '{field}'")
            continue
        if "enum" in spec and value not in spec["enum"]:
            problems.append(f"'{field}' is {value!r}, expected one of {spec['enum']}")
        if spec.get("type") == "string" and not isinstance(value, str):
            problems.append(f"'{field}' must be a string")
        if spec.get("type") == "array":
            if not isinstance(value, list) or not all(isinstance(v, str) for v in value):
                problems.append(f"'{field}' must be a list of strings")
            elif len(value) < spec.get("minItems", 0):
                problems.append(f"'{field}' needs at least {spec['minItems']} item(s)")
        if "pattern" in spec and isinstance(value, str) and not re.search(spec["pattern"], value):
            problems.append(f"'{field}' is {value!r}, does not match {spec['pattern']}")
    expected = case.get("expected")
    readings = case.get("expected_readings")
    if isinstance(expected, list) and isinstance(readings, list):
        if len(expected) != len(readings):
            problems.append(f"'expected' has {len(expected)} item(s), 'expected_readings' has {len(readings)}")
        if all(isinstance(r, str) for r in readings) and "".join(readings) != case.get("input_hiragana"):
            problems.append(f"'expected_readings' joins to {''.join(readings)!r}, not 'input_hiragana'")
    return problems


def main():
    path = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT_CASES
    schema = json.loads(SCHEMA.read_text(encoding="utf-8"))
    problems = []
    seen = {}
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        try:
            case = json.loads(line)
        except json.JSONDecodeError as e:
            problems.append(f"line {number}: invalid JSON: {e}")
            continue
        if not isinstance(case, dict):
            problems.append(f"line {number}: not a JSON object")
            continue
        case_id = case.get("id", "?")
        if case_id in seen:
            problems.append(f"line {number} ({case_id}): id already used on line {seen[case_id]}")
        seen[case_id] = number
        problems += [f"line {number} ({case_id}): {p}" for p in check_case(case, schema)]
    if problems:
        print("\n".join(problems))
        return 1
    print(f"OK: {len(seen)} conversion cases are valid.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
