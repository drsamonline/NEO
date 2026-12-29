#!/usr/bin/env python3
"""How many stdlib functions do the value tests actually call?

`DEV_PLAN.md` Stage 7 has a clause — "every stdlib function that runs has a test
asserting its value" — and two documents stated its number differently: the test
file's own docstring said 189 of 249 exercised, the plan said "about 110 of 249".
Neither was measured, so both were guesses that drifted apart.

This measures it the only way the repository can without running the compiler:
the test programs live in string literals in `compiler/tests/stdlib.rs`, so a
stdlib function counts as exercised when its name is called inside one of them.

    python3 tools/stdlib-tests-check.py

It is a lower bound by construction — a function reached only through another
stdlib function is not counted — and the docs say so.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TESTS = ROOT / "compiler" / "tests" / "stdlib.rs"

DECLARED = re.compile(r"^(?:pub\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)", re.M)
RAW = re.compile(r'r#"(.*?)"#', re.S)
QUOTED = re.compile(r'"((?:[^"\\]|\\.)*)"')


def stdlib_names() -> set[str]:
    names: set[str] = set()
    for path in sorted((ROOT / "stdlib").rglob("*.nova")):
        names.update(DECLARED.findall(path.read_text(encoding="utf-8")))
    return names


def test_programs() -> str:
    """The string literals of the test file — the NOVA source the tests run."""
    source = TESTS.read_text(encoding="utf-8")
    literals = RAW.findall(source) + QUOTED.findall(source)
    return "\n".join(literals)


def main() -> int:
    names = stdlib_names()
    blob = test_programs()
    called = {
        name
        for name in names
        if re.search(r"(?<![A-Za-z0-9_])" + re.escape(name) + r"\s*\(", blob)
    }
    print(f"stdlib functions declared: {len(names)}")
    print(f"called by a test program:  {len(called)}")
    print(f"not called:                {len(names - called)}")
    print(
        "\nThis is a lower bound: a function reached only through another stdlib\n"
        "function is not counted. The documents quote this number."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
