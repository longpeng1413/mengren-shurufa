"""公开源码导出的本地回归，使用临时 Git 仓库。"""

import importlib.util
import re
import tomllib
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "export-public.py"
SPEC = importlib.util.spec_from_file_location("export_public", SCRIPT)
EXPORT = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(EXPORT)


class PublicExportTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.git("init", "--quiet")
        root = patch.object(EXPORT, "ROOT", self.root)
        root.start()
        self.addCleanup(root.stop)

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def fixture(self, name):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("fixture", encoding="utf-8")
        return path

    def test_tracked_release_and_relay_export_untracked_does_not(self):
        tracked = ["mengren/releases/releases.json", "mengren/relay/example.txt"]
        for name in tracked:
            self.fixture(name)
        self.git("add", "--", *tracked)
        self.fixture("untracked.txt")
        output = self.root / "target" / "public"
        with patch("sys.argv", [str(SCRIPT), "--output", str(output)]):
            EXPORT.main()
        for name in tracked:
            self.assertTrue((output / name).is_file())
        self.assertFalse((output / "untracked.txt").exists())

    def test_symlinks_are_rejected(self):
        target = self.fixture("fixture.txt")
        link = self.root / "alias.txt"
        try:
            link.symlink_to(target)
        except OSError as error:
            self.skipTest(f"symlink creation unavailable: {error.winerror if hasattr(error, 'winerror') else error.errno}")
        with self.assertRaises(SystemExit):
            EXPORT.public_source(link.name)

    def test_env_example_is_exportable(self):
        example = self.fixture(".env.example")
        self.assertEqual(EXPORT.public_source(example.name), example)

    def test_sensitive_suffixes_are_rejected(self):
        for suffix in (".DB", ".sqlite", ".sqlite3", ".wal", ".shm", ".log", ".bak",
                       ".pem", ".key", ".pk8", ".bks", ".kdbx", ".sqlite3-wal",
                       ".env", ".p8", ".sqlite3-journal"):
            name = "fixture" + suffix
            with self.subTest(name=name), self.assertRaises(SystemExit):
                EXPORT.public_source(name)


def rule_matches(rule, path, content):
    if "path" in rule and not re.search(rule["path"], path):
        return False
    if "regex" not in rule:
        return True
    for match in re.finditer(rule["regex"], content):
        secret = match.group(rule.get("secretGroup", 0))
        for allow in rule.get("allowlists", []):
            predicates = []
            if "paths" in allow:
                predicates.append(any(re.search(pattern, path) for pattern in allow["paths"]))
            if "regexes" in allow:
                predicates.append(any(re.search(pattern, secret) for pattern in allow["regexes"]))
            if (all if allow.get("condition") == "AND" else any)(predicates):
                break
        else:
            return True
    return False


class GitleaksRuleTests(unittest.TestCase):
    def setUp(self):
        self.root = SCRIPT.parent.parent
        document = tomllib.loads((self.root / ".gitleaks.toml").read_text(encoding="utf-8"))
        self.rules = {rule["id"]: rule for rule in document["rules"]}

    def test_public_tracked_corpus_has_no_false_positives(self):
        paths = subprocess.check_output(["git", "ls-files", "--cached", "-z"], cwd=self.root)
        checked = 0
        excluded = 0
        binary = 0
        findings = []
        for name in sorted(set(paths.decode("utf-8").split("\0")) - {""}):
            if EXPORT.excluded(name):
                excluded += 1
                continue
            path = self.root / name
            for parent in Path(name).parents:
                source = self.root / parent
                self.assertFalse(source.is_symlink() or EXPORT.is_reparse_point(source), name)
            if path.is_symlink() or EXPORT.is_reparse_point(path) or not path.is_file():
                continue
            raw = path.read_bytes()
            try:
                content = raw.decode("utf-8")
            except UnicodeDecodeError:
                binary += 1
                continue
            if "\0" in content:
                binary += 1
                continue
            checked += 1
            for name_id, rule in self.rules.items():
                if rule_matches(rule, name, content):
                    findings.append((name_id, name))
        print(f"Gitleaks project rules: {checked} tracked UTF-8 files, {binary} binary/non-UTF-8, "
              f"{excluded} excluded paths, {len(findings)} findings")
        self.assertGreater(checked, 0)
        self.assertEqual(findings, [])

    def test_provider_credentials_detected_and_headers_do_not_bleed(self):
        rule = self.rules["qingjian-provider-secret"]
        value = "sample-" + "actual-provider-value"
        voice = "[voice]\n\n  # key follows\n  api_key = " + repr(value)
        youdao = "[predict.youdao]\r\n \r\n secret = " + repr(value)
        for fixture in [voice, youdao, "youdao." + "secret = " + repr(value),
                        "voice." + "api_key = " + repr(value)]:
            self.assertTrue(rule_matches(rule, "config.toml", fixture))
        self.assertFalse(rule_matches(rule, "config.toml", "[voice]\n  [other]\napi_key = " + repr(value)))
        self.assertFalse(rule_matches(rule, "apps/settings/locales/en.toml", voice))
        literal = "[voice]\napi_key = " + repr("fixture-voice")
        self.assertFalse(rule_matches(rule, "apps/settings/src/system/action.rs", literal))
        self.assertTrue(rule_matches(rule, "config.toml", literal))
        print("Gitleaks provider positive fixtures: 4/4 detected")

    def test_signing_and_protected_path_fixtures(self):
        name = "QINGJIAN_" + "INDEX_SIGNING_KEY"
        value = "sample-" + "signing-material-only-for-test"
        self.assertTrue(rule_matches(self.rules["qingjian-index-signing-key"], "sample", f"{name}={value}"))
        directory = "mengren/" + "private"
        self.assertTrue(rule_matches(self.rules["qingjian-private-path"], directory + "/demo.pem", ""))
        print("Gitleaks signing and protected-path fixtures: 2/2 detected")


if __name__ == "__main__":
    unittest.main()
