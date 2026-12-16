"""架构边界与源码规范自动化守卫测试（覆盖真实工作区全量检查与 6 项负例拦截验证）。"""

from __future__ import annotations

import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "check-arch.py"
SPEC = importlib.util.spec_from_file_location("check_arch", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
ARCH = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ARCH)


class ArchGuardTests(unittest.TestCase):
    def test_workspace_passes_all_six_architecture_guards(self):
        errors, scanned = ARCH.run_all_checks(ARCH.ROOT)
        self.assertEqual(errors, [], f"unexpected guard failures: {errors}")
        self.assertGreater(scanned, 1000)

    def test_dependency_guards_detect_forbidden_crates(self):
        fake_outputs = {
            "qingjian-windows-tsf": "qingjian-windows-tsf v0.6.5\nqingjian-ipc v0.1.1 (*)\nqingjian-core v0.1.1\ntokio v1.53.1\n",
            "qingjian-clipboard-app": "qingjian-clipboard-app v0.6.5\nreqwest v0.13.0\n",
            "qingjian-clipboard": "qingjian-clipboard v0.1.1\ntokio v1.53.1\n",
            "qingjian-clipboard-sync": "qingjian-clipboard-sync v0.1.1\nqingjian-predict v0.1.1\n",
            "bamboo-slip": "bamboo-slip v0.1.1\ntiny-skia v0.12.0\nqingjian-render v0.1.1\n",
            "bamboo-slip-i18n": "bamboo-slip-i18n v0.1.1\nqingjian-core v0.1.1\n",
        }
        seen_cmds: list[list[str]] = []

        def fake_run(cmd, **_kwargs):
            seen_cmds.append(cmd)
            pkg = cmd[cmd.index("-p") + 1]
            return subprocess.CompletedProcess(
                args=cmd,
                returncode=0,
                stdout=fake_outputs[pkg],
                stderr="",
            )

        with patch.object(ARCH.subprocess, "run", side_effect=fake_run):
            errors = ARCH.check_dependency_boundaries(ARCH.ROOT)

        self.assertEqual(len(seen_cmds), 6)
        self.assertTrue(all("--all-features" in cmd for cmd in seen_cmds), seen_cmds)
        self.assertEqual(len(errors), 6)
        self.assertIn("[Guard 1]", errors[0])
        self.assertIn("qingjian-core", errors[0])
        self.assertIn("[Guard 2]", errors[1])
        self.assertIn("qingjian-clipboard-app", errors[1])
        self.assertIn("reqwest", errors[1])
        self.assertIn("[Guard 2]", errors[2])
        self.assertIn("qingjian-clipboard", errors[2])
        self.assertIn("[Guard 2]", errors[3])
        self.assertIn("qingjian-clipboard-sync", errors[3])
        self.assertIn("[Guard 3]", errors[4])
        self.assertIn("bamboo-slip", errors[4])
        self.assertIn("qingjian-render", errors[4])
        self.assertIn("[Guard 3]", errors[5])
        self.assertIn("bamboo-slip-i18n", errors[5])

    def test_cargo_normal_dep_names_raises_on_nonzero_exit(self):
        def failing_run(cmd, **_kwargs):
            return subprocess.CompletedProcess(
                args=cmd,
                returncode=101,
                stdout="",
                stderr="error: package not found",
            )

        with patch.object(ARCH.subprocess, "run", side_effect=failing_run):
            with self.assertRaises(RuntimeError) as ctx:
                ARCH.cargo_normal_dep_names(ARCH.ROOT, "missing-pkg", all_features=True)
        self.assertIn("package not found", str(ctx.exception))

    def test_source_hygiene_detects_oversized_file_inline_tests_and_separators(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            big = root / "crates" / "demo" / "src" / "big.rs"
            big.parent.mkdir(parents=True, exist_ok=True)
            big.write_text("//! header\n" + "let _x = 1;\n" * 805, encoding="utf-8")

            test_body = "\n".join(["    let a = 1;"] * 205)

            inline = root / "apps" / "windows" / "src" / "inline.rs"
            inline.parent.mkdir(parents=True, exist_ok=True)
            inline.write_text(
                f"//! prod\npub fn ok() {{}}\n#[cfg(test)]\nmod tests {{\n{test_body}\n}}\n",
                encoding="utf-8",
            )

            compound_inline = root / "apps" / "windows" / "src" / "compound_inline.rs"
            compound_inline.write_text(
                f"//! prod\npub fn ok() {{}}\n#[cfg(all(test, windows))]\nmod tests {{\n{test_body}\n}}\n",
                encoding="utf-8",
            )

            same_line_inline = root / "apps" / "windows" / "src" / "same_line_inline.rs"
            same_line_inline.write_text(
                f"//! prod\npub fn ok() {{}}\n#[cfg(test)] mod tests {{\n{test_body}\n}}\n",
                encoding="utf-8",
            )

            external_mod = root / "apps" / "windows" / "src" / "clean.rs"
            external_mod.write_text(
                "//! clean\npub fn ok() {}\n#[cfg(all(test, windows))] mod tests;\n",
                encoding="utf-8",
            )

            not_test_block = root / "apps" / "windows" / "src" / "prod_only.rs"
            not_test_block.write_text(
                f"//! prod\n#[cfg(not(test))]\nmod prod {{\n{test_body}\n}}\n#[cfg(any(test, feature = \"x\"))]\nmod shared {{\n{test_body}\n}}\n",
                encoding="utf-8",
            )

            deco = root / "apps" / "android" / "Demo.kt"
            deco.parent.mkdir(parents=True, exist_ok=True)
            deco.write_text(
                "package demo\n// === bad banner\n// ─── unicode banner\n/// --- doc ok\n// --- | ---\nclass Demo\n",
                encoding="utf-8",
            )

            skipped_macos = root / "apps" / "macos" / "src" / "huge.rs"
            skipped_macos.parent.mkdir(parents=True, exist_ok=True)
            skipped_macos.write_text("// ----\n" * 900, encoding="utf-8")

            errors, scanned = ARCH.check_source_hygiene(root)
            self.assertEqual(scanned, 7)
            self.assertTrue(any("[Guard 4]" in e and "big.rs" in e for e in errors), errors)
            self.assertTrue(any("[Guard 4]" in e and "inline.rs" in e for e in errors), errors)
            self.assertTrue(any("[Guard 4]" in e and "compound_inline.rs" in e for e in errors), errors)
            self.assertTrue(any("[Guard 4]" in e and "same_line_inline.rs" in e for e in errors), errors)
            self.assertFalse(any("clean.rs" in e for e in errors), errors)
            self.assertFalse(any("prod_only.rs" in e for e in errors), errors)
            deco_errors = [e for e in errors if "[Guard 5]" in e and "Demo.kt" in e]
            self.assertEqual(len(deco_errors), 2, deco_errors)

    def test_private_directory_guard_detects_cached_git_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "--quiet"], cwd=root, check=True)
            secret = root / "mengren" / "private" / "secret.key"
            secret.parent.mkdir(parents=True, exist_ok=True)
            secret.write_text("placeholder", encoding="utf-8")
            self.assertEqual(ARCH.check_private_untracked(root), [])
            subprocess.run(
                ["git", "add", "-f", "--", "mengren/private/secret.key"],
                cwd=root,
                check=True,
            )
            errors = ARCH.check_private_untracked(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("[Guard 6]", errors[0])


if __name__ == "__main__":
    unittest.main()
