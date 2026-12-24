#!/usr/bin/env python3
"""把编译日志里的报错写成 GitHub 注解，不用下载日志就能看到。用法：ci_report.py <日志> [...]"""
import pathlib, re, sys

sys.stdout.reconfigure(encoding="utf-8")  # Windows 默认的编码打印不了中文
CHUNK, LIMIT = 3500, 9  # 每条注解的长度和每步的条数都有上限


def interesting(text):
    lines = re.sub(r"\x1b\[[0-9;]*m", "", text).splitlines()
    keep = set()
    for i, line in enumerate(lines):
        if re.search(r"^error|: error|fatal error|LNK\d{4}|panicked|FAILED|^failures:|test result: F|CMake Error", line):
            keep.update(range(max(0, i - 2), min(len(lines), i + 12)))
    return "\n".join(lines[i] for i in sorted(keep))


for name in sys.argv[1:]:
    path = pathlib.Path(name)
    if not path.exists():
        continue
    text = interesting(path.read_text(encoding="utf-8", errors="replace"))
    for n in range(0, min(len(text), CHUNK * LIMIT), CHUNK):
        part = text[n:n + CHUNK].replace("%", "%25").replace("\r", "").replace("\n", "%0A")
        print(f"::error title={path.stem} {n // CHUNK + 1}::{part}")
