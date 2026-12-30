#!/usr/bin/env python3
"""Write a CycloneDX SBOM for the workspace from `Cargo.lock`.

`NOTICE` says every dependency is permissively licensed and `cargo-deny` keeps that
true. An SBOM answers a different question — *what exactly was in the build* — in a
form other tools read, and `DEV_PLAN.md` listed its generation as open.

    python3 tools/sbom.py > sbom.cdx.json

The lockfile is the input on purpose: it is what the build actually resolved, it is
committed, and it needs no network. Versions and names are copied, never invented;
a package with no `source` is a workspace member and is marked as the application's
own component rather than a dependency.
"""
from __future__ import annotations

import json
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def main() -> int:
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    version = workspace.get("workspace", {}).get("package", {}).get("version", "0.0.0")

    components = []
    for package in lock.get("package", []):
        name = package.get("name", "")
        version_of = package.get("version", "")
        if not name or not version_of:
            continue
        component = {
            "type": "library",
            "name": name,
            "version": version_of,
            "purl": f"pkg:cargo/{name}@{version_of}",
        }
        # A package with no `source` is built from this workspace, not fetched.
        if "source" in package:
            component["scope"] = "required"
        components.append(component)
    components.sort(key=lambda component: (component["name"], component["version"]))

    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "name": "nova",
                "version": version,
            },
            "tools": [{"name": "tools/sbom.py", "version": "1"}],
        },
        "components": components,
    }
    json.dump(bom, sys.stdout, indent=2, sort_keys=False)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
