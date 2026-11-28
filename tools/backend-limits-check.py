#!/usr/bin/env python3
"""Every construct a backend refuses is listed in `COMPATIBILITY.md`.

The refusals live in the backends as `Err("...")` strings, and a user meets them by hitting one. The
document that says what works where did not mention any of them: the only list was a `//!` comment in
`backends/wasm/src/lib.rs`, which is invisible unless you are reading that file.

This check closes that gap the way the others here do — by making the second place machine-checked
rather than remembered. It extracts every literal passed to `Err(` in a backend's source, normalises
the whitespace (these literals continue across lines with a trailing backslash), and requires each to
appear in `COMPATIBILITY.md`.

It checks **both directions**. The first is a backend that refuses something the document does not
mention; the second is a row for a construct no backend refuses any more — a limit that no longer
exists, which is how three rows survived the features that removed them.

The first version checked only one direction and said the other was prose a human had to compare by
eye. It was not: the messages are literals on both sides, and a table row is as checkable as a source
string. What remains human is whether a row *describes* its message well.
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
DOC = ROOT / "COMPATIBILITY.md"
BACKENDS = sorted((ROOT / "backends").glob("*/src/lib.rs"))

# `Err("...")`, honouring a backslash-newline continuation: `\\.` alone does not match one, and
# several of these literals are written across lines.
ERR_LITERAL = re.compile(r'Err\(\s*"((?:[^"\\]|\\[\s\S])*)"')


def normalise(text: str) -> str:
    text = re.sub(r"\\\s*\n\s*", "", text)
    text = text.replace('\\"', '"').replace("\\\\", "\\")
    return " ".join(text.split())


def refusals(source: str) -> list[str]:
    return [normalise(m.group(1)) for m in ERR_LITERAL.finditer(source)]


def main() -> int:
    if not DOC.is_file():
        print("FAIL COMPATIBILITY.md is missing")
        return 1
    document = " ".join(DOC.read_text().split())

    missing: list[str] = []
    checked = 0
    known: list[str] = []
    for path in BACKENDS:
        known.extend(refusals(path.read_text()))
    for path in BACKENDS:
        backend = path.parts[-3]
        for refusal in refusals(path.read_text()):
            checked += 1
            if refusal not in document:
                missing.append(f"{backend}: {refusal!r}")

    if missing:
        print("FAIL a backend refuses something COMPATIBILITY.md does not mention:")
        for entry in missing:
            print(f"     {entry}")
        print()
        print("     A refusal a user cannot look up is one they meet as a surprise. Add it to the")
        print('     "What each backend refuses" table, with the message it produces.')
        return 1

    # The other direction: a row in the document for a construct no backend refuses any more. That
    # is how three rows survived the features that removed them — a table nobody re-reads.
    stale = stale_rows(documented_messages(), known)
    if stale:
        print("FAIL COMPATIBILITY.md lists a refusal no backend makes:")
        for entry in stale:
            print(f"     {entry!r}")
        print()
        print("     The construct is supported now, or was renamed. A row left behind reads as a")
        print("     limit that does not exist.")
        return 1

    print(f"{checked} refusal(s) across {len(BACKENDS)} backend(s) are documented in COMPATIBILITY.md")
    print("every construct a backend refuses is one a user can look up before hitting it")
    return 0


def documented_messages() -> list[str]:
    """The message column of the refusal table, and nothing else.

    Only the `| ... | *message* |` rows that follow the "WebAssembly refuses" heading, up to the first
    line that is not a table row. A whole-document scan for italics picks up every emphasised phrase
    in `COMPATIBILITY.md` — the first version did exactly that and reported forty false positives.
    """
    messages: list[str] = []
    in_table = False
    for line in DOC.read_text().splitlines():
        if "WebAssembly refuses" in line:
            in_table = True
            continue
        if not in_table:
            continue
        if not line.startswith("|"):
            # The table ends at the first line that is not one of its rows.
            if messages:
                break
            continue
        # The message is the italic cell; the construct column may hold `code` instead.
        for cell in re.findall(r"\*([^*]+)\*", line):
            messages.append(normalise(cell))
    return messages


def stale_rows(documented: list[str], known: list[str]) -> list[str]:
    """Documented messages that no backend produces."""
    return [entry for entry in documented if entry and entry not in known]


if __name__ == "__main__":
    sys.exit(main())
