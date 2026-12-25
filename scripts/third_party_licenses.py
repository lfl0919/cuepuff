#!/usr/bin/env python3
"""汇总随程序分发的第三方库的许可证，写到指定文件。用法：third_party_licenses.py <目标平台> <输出文件>"""
import json, pathlib, subprocess, sys

sys.stdout.reconfigure(encoding="utf-8")
target, out = sys.argv[1], pathlib.Path(sys.argv[2])
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target]))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}

# 只收进入程序的依赖，不含构建和测试用的
seen, todo = set(), [meta["resolve"]["root"]]
while todo:
    node = todo.pop()
    if node in seen:
        continue
    seen.add(node)
    todo += [d["pkg"] for d in nodes[node]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
seen.discard(meta["resolve"]["root"])

texts, missing = {}, []
for pid in sorted(seen, key=lambda i: packages[i]["name"]):
    p = packages[pid]
    label = f'{p["name"]} {p["version"]} ({p["license"] or "see below"})'
    root = pathlib.Path(p["manifest_path"]).parent
    files = [f for pattern in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*", "UNLICENSE*", "LICENSES/*")
             for f in root.glob(pattern) if f.is_file()]
    if not files:
        missing.append(f'{label}  {p["repository"] or ""}')
    for f in files:
        texts.setdefault(f.read_text(encoding="utf-8", errors="replace").strip(), []).append(label)

with out.open("w", encoding="utf-8", newline="\n") as f:
    f.write("CuePuff includes the following third-party software.\n")
    for text, labels in texts.items():
        f.write("\n" + "=" * 78 + "\n" + "\n".join(dict.fromkeys(labels)) + "\n" + "-" * 78 + "\n" + text + "\n")
    f.write("\n" + "=" * 78 + "\nThese packages state a licence but ship no licence file:\n" + "\n".join(missing) + "\n")
print(f"{len(seen)} 个依赖，{len(texts)} 份不同的许可证，{len(missing)} 个没有附带文件")
