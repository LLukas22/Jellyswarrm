#!/usr/bin/env python3
"""Tests for scripts/ci-scope.py (run in CI by the `changes` job): python3 scripts/test-ci-scope.py"""

import importlib.util
import pathlib
import unittest

HERE = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("ci_scope", HERE / "ci-scope.py")
ci_scope = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci_scope)

TOML = """[workspace]
members = ["crates/a"]

[workspace.package]
version = "2.1.0"
edition = "2021"

[workspace.dependencies]
serde = "1"
"""

LOCK = """version = 4

[[package]]
name = "a"
version = "2.1.0"
dependencies = ["serde"]

[[package]]
name = "serde"
version = "1.0.200"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aa"
"""


class VersionOnly(unittest.TestCase):
    def test_workspace_version_bump_is_version_only(self):
        self.assertTrue(ci_scope.version_only(TOML, TOML.replace("2.1.0", "2.2.0"), "Cargo.toml"))
        self.assertTrue(ci_scope.version_only(LOCK, LOCK.replace("2.1.0", "2.2.0"), "Cargo.lock"))

    def test_dependency_change_is_not_version_only(self):
        self.assertFalse(ci_scope.version_only(TOML, TOML.replace('serde = "1"', 'serde = "2"'), "Cargo.toml"))
        self.assertFalse(ci_scope.version_only(LOCK, LOCK.replace("1.0.200", "1.0.201"), "Cargo.lock"))
        self.assertFalse(ci_scope.version_only(TOML, TOML.replace('edition = "2021"', 'edition = "2024"'),
                                               "Cargo.toml"))

    def test_missing_or_broken_file_is_not_version_only(self):
        self.assertFalse(ci_scope.version_only(None, TOML, "Cargo.toml"))
        self.assertFalse(ci_scope.version_only(TOML, "not [toml", "Cargo.toml"))


class Classify(unittest.TestCase):
    def test_patch_and_docs_only(self):
        result = ci_scope.classify(["patches/jellyfin-web/0002-x.patch", "README.md", "docs/releasing.md"], set())
        self.assertEqual(result, {"rust": False, "web": True})

    def test_docs_only_runs_nothing_heavy(self):
        self.assertEqual(ci_scope.classify(["CLAUDE.md"], set()), {"rust": False, "web": False})

    def test_version_bump_with_patch(self):
        changed = ["Cargo.toml", "Cargo.lock", "patches/jellyfin-web/0002-x.patch"]
        result = ci_scope.classify(changed, {"Cargo.toml", "Cargo.lock"})
        self.assertEqual(result, {"rust": False, "web": True})

    def test_rust_code_or_dependencies_run_rust(self):
        self.assertTrue(ci_scope.classify(["crates/jellyswarrm-proxy/src/main.rs"], set())["rust"])
        self.assertTrue(ci_scope.classify(["Cargo.lock"], set())["rust"])

    def test_workflow_dockerfile_and_submodule_run_rust(self):
        for path in (".github/workflows/ci.yml", "Dockerfile", "ui", "justfile", "scripts/ci-scope.py"):
            self.assertTrue(ci_scope.classify([path], set())["rust"], path)
        self.assertTrue(ci_scope.classify(["ui"], set())["web"])
        self.assertTrue(ci_scope.classify(["Dockerfile"], set())["web"])

    def test_nothing_changed(self):
        self.assertEqual(ci_scope.classify([], set()), {"rust": False, "web": False})


if __name__ == "__main__":
    unittest.main()
