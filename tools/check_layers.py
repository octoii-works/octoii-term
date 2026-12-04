#!/usr/bin/env python3
"""Check that octoii-term resolves only public registry dependencies."""

import json
import subprocess
from pathlib import Path


root = Path(__file__).resolve().parent.parent
metadata = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--format-version", "1"], cwd=root,
))
workspace = set(metadata["workspace_members"])
allowed_source = "registry+https://github.com/rust-lang/crates.io-index"
forbidden = []
for package in metadata["packages"]:
    if package["id"] in workspace:
        continue
    if package["source"] != allowed_source or package["name"].startswith(("siphon", "octara", "octoii")):
        forbidden.append(package["name"])
if forbidden:
    raise SystemExit(f"Unexpected dependencies: {', '.join(sorted(forbidden))}")
print("octoii-term dependency layers passed")
