from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from affected_replay_sources import reachable_seeds, source_text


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

    def test_comments_keep_path_attributes_attached_to_the_module(self):
        for label, comment in {
            "line": "// Frame regression cases.\n",
            "doc": "/// Frame regression cases.\n",
            "block": "/* Frame regression cases. */",
            "nested block": '/* Outer " /* nested */ still outer \' */',
        }.items():
            with self.subTest(comment=label):
                files = {
                    "src/lib.rs": (
                        '#[path = "tests/source_sample.rs"]\n'
                        f'{comment}\nmod frame_tests;\n'
                    ),
                    "src/tests/source_sample.rs": "",
                }
                self.assertEqual(
                    self.roots_for(files, "src/tests/source_sample.rs"),
                    {"subject::lib::subject"},
                )

    def test_comments_keep_interleaved_attributes_and_visibility_attached(self):
        for declaration in (
            '#[path = "tests/source_sample.rs"]\n// cases\n'
            '#[cfg(test)]\n/* outer /* nested */ comment */\n/// Frame cases.\n'
            'pub(crate)\n// Visible frame cases.\nmod frame_tests;\n',
            '#[path = "tests/source_sample.rs"] /* cases */ #[cfg(test)]\n'
            'pub /* visibility */ (crate) /* cases */ mod frame_tests;\n',
        ):
            with self.subTest(declaration=declaration):
                files = {
                    "src/lib.rs": declaration,
                    "src/tests/source_sample.rs": "",
                    "src/frame_tests.rs": "",
                }
                self.assertEqual(
                    self.roots_for(files, "src/tests/source_sample.rs"),
                    {"subject::lib::subject"},
                )
                self.assertEqual(self.roots_for(files, "src/frame_tests.rs"), set())

    def test_comment_markers_in_literals_are_preserved(self):
        literals = r'''const URL: &str = "https://example.test/*path*/";
const ESCAPED: &str = "\" /* still a string */ // still a string";
const RAW: &str = r###"// raw "## /* still raw */"###;
const BYTES: &[u8] = br#"/* raw bytes */ // raw bytes"#;
const CONTINUED: &str = "prefix\
    // still inside the string
    /* still inside the string */ suffix";
const SLASH: char = '/';
const STAR: char = '*';
const QUOTE: char = '\'';
const BACKSLASH: char = '\\';
'''
        block = '/* Outer " /* nested */ still outer \' */'
        line = "// Actual comment."
        with TemporaryDirectory() as directory:
            path = Path(directory) / "lib.rs"
            path.write_text(literals + block + "\n" + line + "\n")
            self.assertEqual(
                source_text(path),
                literals + " " * len(block) + "\n" + " " * len(line) + "\n",
            )


if __name__ == "__main__":
    unittest.main()
