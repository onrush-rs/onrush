"""Check workspace target selection without compiling Rust."""

import unittest
from unittest.mock import patch

import workspace_tests as workspace


def package(name, *tests):
    return {
        "name": name,
        "targets": [
            {"kind": ["test"], "name": test, "test": True} for test in tests
        ],
    }


class WorkspaceTests(unittest.TestCase):
    def setUp(self):
        self.packages = [
            package("onrush-macros", "compile_fail"),
            package("onrush", "no_prelude"),
            package("onrush-orm", "policies", "shared"),
            package("onrush-json", "policies"),
            package("onrush-web", "shared", "browser"),
            package("onrush-mcp", "tools"),
            package("new-crate", "new_test"),
        ]

    def test_selects_shared_names_once_and_includes_new_packages(self):
        groups = workspace.split(self.packages)
        self.assertEqual(groups, workspace.split(reversed(self.packages)))
        self.assertIn("policies", groups["orm"] + groups["api"])
        self.assertIn("browser", groups["web"])
        self.assertIn("tools", groups["api"])
        self.assertIn("new_test", groups["rest"])
        args = sum(groups.values(), [])
        self.assertCountEqual(
            [args[i + 1] for i, flag in enumerate(args) if flag == "--test"],
            ["policies", "shared", "browser", "tools", "new_test"],
        )
        self.assertEqual(args.count("--lib"), 1)
        self.assertEqual(args.count("--bins"), 1)

    def test_a_collision_with_a_dedicated_compile_test_is_an_error(self):
        with self.assertRaisesRegex(ValueError, "compile_fail"):
            workspace.split(self.packages + [package("extra", "compile_fail")])

    def test_verification_rejects_lost_duplicate_or_changed_binaries(self):
        suite = ("path", {"test": {"ignored": False}})
        baseline = {
            "onrush::no_prelude": (),
            "onrush-macros::compile_fail": (),
            "one": suite,
        }
        cases = [
            [{}, {}],
            [{"one": suite}, {"one": suite}],
            [{"one": ("different-build", suite[1])}, {}],
            [{"one": ("path", {"test": {"ignored": True}})}, {}],
        ]
        for groups in cases:
            with self.subTest(groups=groups), patch.object(
                workspace, "inventory", side_effect=[baseline.copy(), *groups]
            ), self.assertRaises(SystemExit):
                workspace.verify({"a": [], "b": []})
