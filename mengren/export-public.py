"""从当前代码导出可公开源码；不携带开发仓库的 Git 历史和本机资料。"""

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import stat
import subprocess

ROOT = Path(__file__).resolve().parent.parent
PRIVATE = {"mengren/开发笔记.md", "mengren/设计文档-v0.2.md"}


BLOCKED_DIRS = (".workbuddy-ai", "mengren/private", "mengren/design", "mengren/安装包")
BLOCKED_SUFFIXES = {
    ".dpapi", ".keystore", ".jks", ".p12", ".pfx",
    ".db", ".sqlite", ".sqlite3", ".wal", ".shm", ".log", ".bak",
    ".pem", ".key", ".p8", ".pk8", ".bks", ".kdbx", ".env",
}


def excluded(name):
    name = name.casefold()
    return name in {item.casefold() for item in PRIVATE} or any(
        name == directory or name.startswith(directory + "/") for directory in BLOCKED_DIRS
    )


def check_suffix(path):
    leaf = path.name.lower()
    if ((leaf.startswith(".env") and leaf != ".env.example")
            or leaf in BLOCKED_SUFFIXES or path.suffix.lower() in BLOCKED_SUFFIXES
            or leaf.endswith(("-wal", "-shm", "-journal"))):
        raise SystemExit(f"发现敏感文件类型，拒绝公开导出：{path.name}")


def is_reparse_point(path):
    try:
        attributes = getattr(path.lstat(), "st_file_attributes", 0)
    except FileNotFoundError:
        return False
    return bool(attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)


def public_source(name):
    if not name or excluded(name):
        return None
    relative = Path(name)
    check_suffix(relative)
    source = ROOT
    for component in relative.parts:
        source = source / component
        if source.is_symlink() or is_reparse_point(source):
            raise SystemExit(f"发现链接，拒绝公开导出：{name}")
    try:
        resolved = source.resolve().relative_to(ROOT)
    except ValueError:
        raise SystemExit(f"路径超出仓库，拒绝公开导出：{name}") from None
    if excluded(resolved.as_posix()):
        raise SystemExit(f"路径指向排除目录，拒绝公开导出：{name}")
    check_suffix(resolved)
    return source if source.is_file() else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True)
    args = parser.parse_args()
    output = Path(args.output).resolve()
    if output.exists() and any(output.iterdir()):
        raise SystemExit("输出目录必须不存在或为空，避免混入旧文件")
    output.relative_to(ROOT / "target")
    output.mkdir(parents=True, exist_ok=True)
    paths = subprocess.check_output(["git", "ls-files", "--cached", "-z"], cwd=ROOT).decode("utf-8").split("\0")
    manifest = {}
    for name in sorted(set(paths)):
        source = public_source(name)
        if source is None:
            continue
        destination = output / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        manifest[name] = hashlib.sha256(destination.read_bytes()).hexdigest()
    (output.parent / (output.name + "-manifest.json")).write_text(json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"已导出 {len(manifest)} 个文件到 {output}")


if __name__ == "__main__":
    main()
