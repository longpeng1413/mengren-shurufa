#!/usr/bin/env python3
"""猛人输入法架构边界、行数规范、除草铁律与隐私红线自动化守护（纯标准库，零外部依赖）。"""

from __future__ import annotations

import pathlib
import re
import subprocess
import sys
from typing import Iterable

ROOT = pathlib.Path(__file__).resolve().parents[1]

PRIMARY_DIRS: tuple[str, ...] = (
    "crates",
    "apps/windows",
    "apps/android",
    "apps/clipboard",
    "apps/settings",
    "apps/cli",
    "mengren/relay",
    "tools",
)

SKIP_PREFIXES: tuple[tuple[str, ...], ...] = (
    ("apps", "macos"),
    ("apps", "linux"),
    ("mengren", "private"),
)

SKIP_DIR_NAMES: frozenset[str] = frozenset(
    {"target", "build", ".gradle", "generated", ".git", "__pycache__"}
)

MAX_FILE_LINES = 800
MAX_INLINE_TEST_LINES = 200

TSF_FORBIDDEN_DEPS: frozenset[str] = frozenset(
    {
        "qingjian-core",
        "qingjian-platform",
        "qingjian-predict",
        "tokio",
        "reqwest",
        "ferrous-opencc",
    }
)

CLIPBOARD_FORBIDDEN_DEPS: frozenset[str] = frozenset(
    {
        "qingjian-predict",
        "tokio",
        "reqwest",
    }
)

DECORATIVE_SEPARATOR_RE = re.compile(
    r"^\s*//(?![/!])(?!\s*:?-{3,}:?\s*\|)\s*(?:={3,}|-{3,}|─{3,})"
)
EXTERNAL_MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;")


def cargo_normal_dep_names(root: pathlib.Path, package: str, all_features: bool = False) -> set[str]:
    """用 `cargo tree -e normal --prefix none` 提取目标包的全部正常依赖包名。"""
    cmd = ["cargo", "tree", "-e", "normal", "-p", package, "--prefix", "none"]
    if all_features:
        cmd.append("--all-features")
    proc = subprocess.run(
        cmd,
        cwd=root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"`{' '.join(cmd)}` failed:\n{proc.stderr.strip()}")
    names: set[str] = set()
    for raw in proc.stdout.splitlines():
        token = raw.strip().split(" ", 1)[0]
        if token and token != package:
            names.add(token)
    return names


def check_dependency_boundaries(root: pathlib.Path = ROOT) -> list[str]:
    """守卫 1~3：校验 TSF、剪贴板与 bamboo-slip 的正常依赖树无越界耦合。"""
    errors: list[str] = []

    tsf_deps = cargo_normal_dep_names(root, "qingjian-windows-tsf", all_features=True)
    tsf_hit = sorted(tsf_deps & TSF_FORBIDDEN_DEPS)
    if tsf_hit:
        errors.append(
            f"[Guard 1] qingjian-windows-tsf normal deps contain forbidden crates: {', '.join(tsf_hit)}"
        )

    for clip_pkg in ("qingjian-clipboard-app", "qingjian-clipboard", "qingjian-clipboard-sync"):
        clip_deps = cargo_normal_dep_names(root, clip_pkg, all_features=True)
        clip_hit = sorted(clip_deps & CLIPBOARD_FORBIDDEN_DEPS)
        if clip_hit:
            errors.append(
                f"[Guard 2] {clip_pkg} normal deps contain forbidden crates: {', '.join(clip_hit)}"
            )

    for ui_pkg in ("bamboo-slip", "bamboo-slip-i18n"):
        bamboo_deps = cargo_normal_dep_names(root, ui_pkg, all_features=True)
        bamboo_hit = sorted(dep for dep in bamboo_deps if dep.startswith("qingjian-"))
        if bamboo_hit:
            errors.append(
                f"[Guard 3] {ui_pkg} normal deps contain qingjian-* crates: {', '.join(bamboo_hit)}"
            )

    return errors


def iter_primary_source_files(
    root: pathlib.Path = ROOT,
    primary_dirs: Iterable[str] = PRIMARY_DIRS,
) -> Iterable[pathlib.Path]:
    """枚举主力 8 大目录下的全部 .rs / .kt 源文件。"""
    for rel_dir in primary_dirs:
        base = root / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file() or path.suffix not in (".rs", ".kt"):
                continue
            rel_parts = path.relative_to(root).parts
            if any(rel_parts[: len(prefix)] == prefix for prefix in SKIP_PREFIXES):
                continue
            if any(part in SKIP_DIR_NAMES for part in rel_parts):
                continue
            yield path


def is_dedicated_test_file(rel_path: pathlib.Path) -> bool:
    """判断是否为独立测试/基准/示例文件（此类文件不算生产文件内嵌测试）。"""
    parts = rel_path.parts
    if any(p in ("tests", "test", "androidTest", "benches", "examples") for p in parts):
        return True
    name = rel_path.name
    return name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs")


def _strip_rust_strings_and_comments(lines: list[str]) -> list[str]:
    """剥除 Rust 行/块注释及字符串/字符字面量内容，使花括号深度配对不受干扰。"""
    cleaned: list[str] = []
    block_comment_depth = 0
    in_string = False
    raw_hashes: int | None = None

    for line in lines:
        out: list[str] = []
        i = 0
        n = len(line)
        while i < n:
            ch = line[i]
            if block_comment_depth > 0:
                if line[i : i + 2] == "/*":
                    block_comment_depth += 1
                    i += 2
                elif line[i : i + 2] == "*/":
                    block_comment_depth -= 1
                    i += 2
                else:
                    i += 1
                continue
            if raw_hashes is not None:
                if ch == '"' and line[i + 1 : i + 1 + raw_hashes] == "#" * raw_hashes:
                    i += 1 + raw_hashes
                    raw_hashes = None
                else:
                    i += 1
                continue
            if in_string:
                if ch == "\\":
                    i += 2
                elif ch == '"':
                    in_string = False
                    i += 1
                else:
                    i += 1
                continue

            if line[i : i + 2] == "//":
                break
            if line[i : i + 2] == "/*":
                block_comment_depth += 1
                i += 2
                continue
            if ch in ("r", "b"):
                m = re.match(r"b?r(#*)\"", line[i:])
                if m:
                    raw_hashes = len(m.group(1))
                    i += len(m.group(0))
                    continue
            if ch == '"':
                in_string = True
                i += 1
                continue
            if ch == "'":
                char_lit = re.match(r"'(?:\\.|[^'\\])'", line[i:])
                if char_lit:
                    i += len(char_lit.group(0))
                    continue
            out.append(ch)
            i += 1
        cleaned.append("".join(out))
    return cleaned


def _split_top_level_args(text: str) -> list[str]:
    parts: list[str] = []
    depth = 0
    start = 0
    for idx, ch in enumerate(text):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            item = text[start:idx].strip()
            if item:
                parts.append(item)
            start = idx + 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def _requires_cfg_test(predicate: str) -> bool:
    pred = predicate.strip()
    if pred == "test":
        return True
    if pred.startswith("all") and pred[3:].lstrip().startswith("(") and pred.endswith(")"):
        open_idx = pred.find("(")
        inner = pred[open_idx + 1 : -1]
        return any(_requires_cfg_test(arg) for arg in _split_top_level_args(inner))
    return False


def _is_test_only_cfg_attr(attr_inner: str) -> bool:
    attr = attr_inner.strip()
    if not attr.startswith("cfg"):
        return False
    rest = attr[3:].lstrip()
    if not (rest.startswith("(") and rest.endswith(")")):
        return False
    return _requires_cfg_test(rest[1:-1])


def _consume_rust_attribute(
    stripped: list[str], line_idx: int, col_idx: int
) -> tuple[str, int, str] | None:
    if line_idx >= len(stripped) or stripped[line_idx][col_idx : col_idx + 2] != "#[":
        return None
    depth = 0
    chunks: list[str] = []
    cur = line_idx
    pos = col_idx + 1
    while cur < len(stripped):
        line = stripped[cur]
        while pos < len(line):
            ch = line[pos]
            if ch == "[":
                depth += 1
                if depth > 1:
                    chunks.append(ch)
            elif ch == "]":
                depth -= 1
                if depth == 0:
                    return "".join(chunks), cur, line[pos + 1 :]
                chunks.append(ch)
            else:
                chunks.append(ch)
            pos += 1
        chunks.append(" ")
        cur += 1
        pos = 0
    return None


def _advance_non_empty(
    stripped: list[str], line_idx: int, text: str
) -> tuple[int, str]:
    cur = line_idx
    cur_text = text.lstrip()
    while cur < len(stripped) and not cur_text.strip():
        cur += 1
        cur_text = stripped[cur].lstrip() if cur < len(stripped) else ""
    return cur, cur_text


def measure_inline_cfg_test_lines(lines: list[str]) -> int:
    """统计生产 .rs 文件中内嵌 `#[cfg(test)]` 及 `#[cfg(all(..., test, ...))]` 代码块的总行数（忽略外部 `mod tests;` 声明）。"""
    stripped = _strip_rust_strings_and_comments(lines)
    total = 0
    n = len(lines)
    cur_line = 0
    cur_text = stripped[0].lstrip() if n > 0 else ""

    while cur_line < n:
        cur_line, cur_text = _advance_non_empty(stripped, cur_line, cur_text)
        if cur_line >= n:
            break
        if not cur_text.startswith("#["):
            cur_line += 1
            cur_text = stripped[cur_line].lstrip() if cur_line < n else ""
            continue
        col = len(stripped[cur_line]) - len(cur_text)
        consumed = _consume_rust_attribute(stripped, cur_line, col)
        if consumed is None:
            cur_line += 1
            cur_text = stripped[cur_line].lstrip() if cur_line < n else ""
            continue
        attr_inner, end_line, rest = consumed
        if not _is_test_only_cfg_attr(attr_inner):
            cur_line = end_line
            cur_text = rest.lstrip()
            continue

        block_start = cur_line
        scan_line, scan_text = _advance_non_empty(stripped, end_line, rest)
        while scan_line < n and scan_text.startswith("#["):
            scan_col = len(stripped[scan_line]) - len(scan_text)
            next_attr = _consume_rust_attribute(stripped, scan_line, scan_col)
            if next_attr is None:
                scan_line += 1
                scan_text = stripped[scan_line].lstrip() if scan_line < n else ""
                break
            _, next_end, next_rest = next_attr
            scan_line, scan_text = _advance_non_empty(stripped, next_end, next_rest)

        if scan_line >= n or EXTERNAL_MOD_DECL_RE.match(scan_text):
            cur_line = scan_line + 1
            cur_text = stripped[cur_line].lstrip() if cur_line < n else ""
            continue

        k = scan_line
        depth = 0
        opened = False
        while k < n:
            segment = scan_text if k == scan_line else stripped[k]
            for ch in segment:
                if ch == "{":
                    depth += 1
                    opened = True
                elif ch == "}":
                    depth -= 1
            if opened and depth <= 0:
                k += 1
                break
            if not opened and ";" in segment:
                k += 1
                break
            k += 1
        total += k - block_start
        cur_line = k
        cur_text = stripped[cur_line].lstrip() if cur_line < n else ""

    return total


def check_source_hygiene(
    root: pathlib.Path = ROOT,
    primary_dirs: Iterable[str] = PRIMARY_DIRS,
) -> tuple[list[str], int]:
    """守卫 4~5：校验主力 .rs/.kt 行数 <= 800、内嵌测试 <= 200 及 0 装饰分隔线。"""
    errors: list[str] = []
    scanned = 0
    for path in iter_primary_source_files(root, primary_dirs):
        scanned += 1
        rel = path.relative_to(root)
        rel_posix = rel.as_posix()
        lines = path.read_text(encoding="utf-8").splitlines()
        line_count = len(lines)
        if line_count > MAX_FILE_LINES:
            errors.append(
                f"[Guard 4] {rel_posix} has {line_count} lines (limit <= {MAX_FILE_LINES})"
            )
        if path.suffix == ".rs" and not is_dedicated_test_file(rel):
            inline_test = measure_inline_cfg_test_lines(lines)
            if inline_test > MAX_INLINE_TEST_LINES:
                errors.append(
                    f"[Guard 4] {rel_posix} has {inline_test} inline #[cfg(test)] lines "
                    f"(limit <= {MAX_INLINE_TEST_LINES})"
                )
        for line_no, raw_line in enumerate(lines, start=1):
            if DECORATIVE_SEPARATOR_RE.match(raw_line):
                errors.append(
                    f"[Guard 5] {rel_posix}:{line_no} contains decorative separator: {raw_line.strip()}"
                )
    return errors, scanned


def check_private_untracked(root: pathlib.Path = ROOT) -> list[str]:
    """守卫 6：确保 `mengren/private` 下无任何文件进入 Git 暂存/跟踪索引。"""
    proc = subprocess.run(
        ["git", "ls-files", "--cached", "--", "mengren/private"],
        cwd=root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        return [f"[Guard 6] git ls-files failed: {proc.stderr.strip()}"]
    tracked = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    if tracked:
        return [
            f"[Guard 6] mengren/private must not be tracked in git index: {', '.join(tracked)}"
        ]
    return []


def run_all_checks(root: pathlib.Path = ROOT) -> tuple[list[str], int]:
    """执行全部 6 项架构与规范守卫，返回 (错误列表, 扫描文件数)。"""
    errors: list[str] = []
    errors.extend(check_dependency_boundaries(root))
    hygiene_errors, scanned = check_source_hygiene(root)
    errors.extend(hygiene_errors)
    errors.extend(check_private_untracked(root))
    return errors, scanned


def main() -> int:
    errors, scanned = run_all_checks(ROOT)
    if errors:
        print("Architecture guard FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1
    print(
        f"Architecture guard PASSED: all 6 guards green across {scanned} primary .rs/.kt files."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
