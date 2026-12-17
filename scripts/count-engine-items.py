#!/usr/bin/env python3
"""Counts the distinct jj-lib items loom-vcs-core uses, grouped by the jj sub-crate that defines them.

The upgrade cost of jj-lib grows with this number. Run: scripts/count-engine-items.py [jj-lib source dir]
"""
import os, re, sys, glob

root = os.path.join(os.path.dirname(__file__), "..", "crates", "loom-vcs-core", "src")
reg = sys.argv[1] if len(sys.argv) > 1 else sorted(glob.glob(os.path.expanduser(
    "~/.cargo/registry/src/*/jj-lib-0.48.0")))[-1]

# Which sub-crate each jj_lib module comes from (jj-lib 0.48 re-exports most of them).
module_crate = {}
for line in open(os.path.join(reg, "src", "lib.rs")):
    m = re.match(r"pub use (jj_[a-z_]+)::([a-z_]+)( as ([a-z_]+))?;", line.strip())
    if m:
        module_crate[m.group(4) or m.group(2)] = m.group(1).replace("_", "-")
    m = re.match(r"pub mod ([a-z_]+);", line.strip())
    if m:
        module_crate[m.group(1)] = "jj-lib"

def expand(prefix, body):
    out, depth, cur = [], 0, ""
    for ch in body:
        if ch == "{": depth += 1
        if ch == "}": depth -= 1
        if ch == "," and depth == 0:
            out.append(cur); cur = ""
        else:
            cur += ch
    out.append(cur)
    items = []
    for part in (p.strip() for p in out):
        if not part:
            continue
        m = re.match(r"([\w:]*?)::?\{(.*)\}$", part, re.S)
        if m:
            items += expand(prefix + [x for x in m.group(1).split("::") if x], m.group(2))
        else:
            name = part.split(" as ")[0].strip()
            items.append(prefix + [x for x in name.split("::") if x])
    return items

items = set()
for path in glob.glob(os.path.join(root, "**", "*.rs"), recursive=True):
    text = open(path).read()
    for m in re.finditer(r"use jj_lib::(.*?);", text, re.S):
        body = m.group(1).strip()
        if body.startswith("{"):
            found = expand([], body[1:-1])
        else:
            mm = re.match(r"([\w:]*?)::\{(.*)\}$", body, re.S)
            found = expand([x for x in mm.group(1).split("::") if x], mm.group(2)) if mm else [body.split(" as ")[0].split("::")]
        items.update(tuple(i) for i in found if i and i[-1] != "self")
    for m in re.finditer(r"(?<!use )jj_lib::((?:\w+::)*\w+)", text):
        parts = m.group(1).split("::")
        # A path ending in a method or variant names the type before it.
        while len(parts) > 2 and parts[-1][0].islower() and parts[-2][0].isupper():
            parts.pop()
        items.add(tuple(parts))

by_crate = {}
for item in sorted(items):
    crate = module_crate.get(item[0], "jj-lib")
    by_crate.setdefault(crate, []).append("::".join(item))
total = sum(len(v) for v in by_crate.values())
for crate, names in sorted(by_crate.items()):
    print(f"{crate}: {len(names)}")
    for n in names:
        print(f"  {n}")
print(f"total: {total} items across {len(by_crate)} crates")
