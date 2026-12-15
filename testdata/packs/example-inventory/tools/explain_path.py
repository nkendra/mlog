#!/usr/bin/env python3
"""Example mlog tool: prints each part of an object's path. mlog runs it with the path of the
object at the cursor ({object} in mlog-pack.toml) and shows what it prints."""
import sys

path = sys.argv[1] if len(sys.argv) > 1 else ""
if not path:
    print("No object at the cursor.")
for depth, part in enumerate(path.split(",") if path else []):
    cls, _, ident = part.partition("=")
    print(f"{'  ' * depth}{cls}: {ident}")
