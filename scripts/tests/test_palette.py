"""Tests for scripts/palette.py, the one source of the app's colours.

The app builds from two files the script writes (the theme JSON and
`ui/palette_gen.rs`); these tests fail when either drifts from `color.css`, and
when a contrast or colour-vision promise breaks.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import tempfile
import unittest
from pathlib import Path

from support import REPO

PALETTE = REPO / "scripts" / "palette.py"


def load_palette():
    spec = importlib.util.spec_from_file_location("palette", PALETTE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class PaletteTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.palette = load_palette()

    def test_write_needs_one_complete_scales_block(self):
        palette = load_palette()
        with tempfile.TemporaryDirectory() as tmp:
            palette.CSS = Path(tmp) / "color.css"
            block = palette.scales_css()
            for css in (block.replace("/* scales:end */", ""), block + block):
                palette.CSS.write_text(css, encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "exactly one"):
                    palette.write()
                self.assertEqual(palette.CSS.read_text(encoding="utf-8"), css)
            palette.CSS.write_text(block, encoding="utf-8")
            palette.write()
            self.assertEqual(palette.CSS.read_text(encoding="utf-8"), block)

    def test_the_app_files_match_color_css(self):
        for path, text in self.palette.generated().items():
            with self.subTest(path=path):
                with open(path) as file:
                    self.assertEqual(file.read(), text,
                                     f"{path} is out of date: run palette.py --theme-json")

    def test_every_promised_pair_passes(self):
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.palette.check(False)
        self.assertIn("All checks pass.", out.getvalue())

    def test_increase_contrast_strengthens_state_text_edges_and_links(self):
        p = self.palette
        base, more = p.load(), p.load(more=True)
        # The light state text of color.css's prefers-contrast block.
        self.assertEqual([more["light"][k] for k in ("danger", "warning", "success")],
                         ["#880033", "#674103", "#035065"])
        for theme in ("light", "dark"):
            tray = base[theme]["tray"]
            for key in ("border", "input_border", "link", "ring", "muted_foreground"):
                with self.subTest(theme=theme, key=key):
                    self.assertGreater(p.cr(more[theme][key], tray), p.cr(base[theme][key], tray))
        self.assertNotEqual(more["light"]["recording"], base["light"]["recording"])

    def test_the_contrast_formula_and_the_simulation_are_the_references(self):
        p = self.palette
        self.assertAlmostEqual(p.cr("#000000", "#FFFFFF"), 21)
        # #767676 is the lightest grey that passes 4.5:1 on white.
        self.assertAlmostEqual(p.cr("#767676", "#FFFFFF"), 4.54, places=2)
        # Neutral greys look the same under every deficiency.
        for kind in p.MACHADO:
            self.assertLess(p.de(p.seen("#808080", kind), p.seen("#808080", "none")), 1)

    def test_the_theme_has_four_variants_with_the_same_keys(self):
        themes = json.loads(self.palette.theme_json())["themes"]
        self.assertEqual([t["name"] for t in themes], [v[0] for v in self.palette.VARIANTS])
        keys = {frozenset(t["colors"]) for t in themes}
        self.assertEqual(len(keys), 1)

    def test_hover_and_pressed_fills_raise_label_contrast(self):
        p = self.palette
        for fill, label in (("#A71F43", "#FFFFFF"), ("#F58393", "#15141A")):
            hover = p.toward_label(fill, label, 0.04)
            pressed = p.toward_label(fill, label, 0.08)
            self.assertLess(p.cr(fill, label), p.cr(hover, label))
            self.assertLess(p.cr(hover, label), p.cr(pressed, label))

    def test_shadows_parse_into_layers(self):
        layers = self.palette.shadow_layers(
            {}, "0 1px 2px rgba(40, 32, 20, 0.05), 0 0 0 1px var(--border)", {"border": "#E4DFD6"})
        self.assertEqual(layers, [(0, 1, 2, 0, 0x2820140D), (0, 0, 0, 1, 0xE4DFD6FF)])
        self.assertEqual(self.palette.shadow_layers({}, "none", {}), [])


if __name__ == "__main__":
    unittest.main()
