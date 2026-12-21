import pathlib
import unittest
import xml.etree.ElementTree as ET

LOGO = pathlib.Path(__file__).resolve().parent.parent / "docs" / "assets" / "ish-logo.svg"


class LogoTest(unittest.TestCase):
    def test_logo_is_a_small_valid_svg_wordmark(self):
        self.assertLess(LOGO.stat().st_size, 2048)
        root = ET.fromstring(LOGO.read_text())
        self.assertEqual(root.tag, "{http://www.w3.org/2000/svg}svg")
        texts = [e.text for e in root.iter("{http://www.w3.org/2000/svg}text")]
        self.assertEqual(texts, ["ish"])

    def test_logo_has_no_scripts_or_external_references(self):
        text = LOGO.read_text().lower()
        for bad in ("<script", "href", "<image", "onload"):
            self.assertNotIn(bad, text)


if __name__ == "__main__":
    unittest.main()
