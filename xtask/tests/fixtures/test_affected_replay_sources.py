from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from affected_replay_sources import reachable_seeds


class ReachableSeeds(unittest.TestCase):
    def roots_for(self, files, changed):
        with TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            for name, contents in files.items():
                path = root / "subject" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(contents)
            members = [
                {"id": name, "name": name, "manifest_path": str(root / name / "Cargo.toml")}
                for name in ("subject", "unrelated")
            ]
            units = [
                {
                    "pkg_id": name,
                    "target": {
                        "kind": ["lib"], "name": name,
                        "src_path": str(root / name / "src/lib.rs"),
                    },
                    "dependencies": [],
                }
                for name in ("subject", "unrelated")
            ]
            return reachable_seeds(
                {"units": units, "roots": [0, 1]},
                [f"subject/{changed}"], root, members,
            )

    def test_renamed_path_module_reaches_its_root(self):
        files = {
            "src/lib.rs": "mod render;\n",
            "src/render/mod.rs": "mod source_sample;\n",
            "src/render/source_sample.rs": (
                '#[cfg(test)]\n#[path = "tests/source_sample.rs"]\nmod frame_tests;\n'
            ),
            "src/render/tests/source_sample.rs": "#[test] fn sample() {}\n",
        }
        self.assertEqual(
            self.roots_for(files, "src/render/tests/source_sample.rs"),
            {"subject::lib::subject"},
        )

    def test_path_is_relative_to_the_declaring_file(self):
        files = {
            "src/lib.rs": "mod outer;\n",
            "src/outer.rs": '#[path = "../shared/cases.rs"] pub(crate) mod renamed;\n',
            "shared/cases.rs": "mod child;\n",
            "shared/child.rs": "",
        }
        self.assertEqual(
            self.roots_for(files, "shared/child.rs"), {"subject::lib::subject"},
        )

    def test_explicit_path_replaces_the_conventional_module_path(self):
        files = {
            "src/lib.rs": '#[path = "other.rs"] mod renamed;\n',
            "src/other.rs": "",
            "src/renamed.rs": "",
        }
        self.assertEqual(self.roots_for(files, "src/renamed.rs"), set())

    def test_conventional_and_inline_modules_keep_their_roots(self):
        files = {
            "src/lib.rs": "mod outer;\n",
            "src/outer/mod.rs": "mod inline {\nmod child;\n}\n",
            "src/outer/inline/child.rs": "",
            "src/outer/inline/unreferenced.rs": "",
        }
        self.assertEqual(
            self.roots_for(files, "src/outer/inline/child.rs"), {"subject::lib::subject"},
        )
        self.assertEqual(self.roots_for(files, "src/outer/inline/unreferenced.rs"), set())

    def test_inline_path_uses_its_module_directory(self):
        files = {
            "src/lib.rs": 'mod outer;\n',
            "src/outer.rs": (
                'mod inline {\n#[path = "cases.rs"] mod renamed;\n}\n'
                'const TEXT: &str = "{ mod fake; }";\n'
                '// #[path = "unreferenced.rs"] mod ignored;\n'
            ),
            "src/outer/inline/cases.rs": "",
            "src/cases.rs": "",
            "src/unreferenced.rs": "",
        }
        self.assertEqual(
            self.roots_for(files, "src/outer/inline/cases.rs"), {"subject::lib::subject"},
        )
        for changed in ("src/cases.rs", "src/unreferenced.rs"):
            self.assertEqual(self.roots_for(files, changed), set())


if __name__ == "__main__":
    unittest.main()
