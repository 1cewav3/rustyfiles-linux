"""Run with python -B scripts/test_zed_theme_locales.py. No downloads needed."""

import unittest

from zed_themes import keep_localized_descriptions


class ZedThemeLocalesTest(unittest.TestCase):
    def entry(self, ident="zed-a", author="Author"):
        return {"id": ident, "by": "community", "description": f"Zed theme by {author}",
                "locales": {"ko-KR": {"description": f"{author} 님이 만든 Zed 테마"}}}

    def test_curated_text_and_other_locales_survive_regeneration(self):
        fresh = self.entry()
        old = self.entry()
        old["locales"] = {"ko-KR": {"description": "검토한 설명"}, "fr": {"description": "Description"},
                          "zh-Hans": {"description": "说明"}}
        keep_localized_descriptions([fresh], [old])
        self.assertEqual(fresh["locales"], old["locales"])

    def test_blank_korean_keeps_generated_fallback(self):
        fresh = self.entry()
        old = self.entry()
        old["locales"]["ko-KR"]["description"] = "  "
        keep_localized_descriptions([fresh], [old])
        self.assertEqual(fresh["locales"]["ko-KR"]["description"], "Author 님이 만든 Zed 테마")

    def test_changed_source_does_not_reuse_old_text(self):
        fresh = self.entry(author="New author")
        old = self.entry(author="Old author")
        old["locales"]["fr"] = {"description": "Stale translation"}
        keep_localized_descriptions([fresh], [old])
        self.assertEqual(fresh["locales"], {"ko-KR": {"description": "New author 님이 만든 Zed 테마"}})

    def test_new_theme_keeps_generated_text(self):
        fresh = self.entry(ident="new")
        keep_localized_descriptions([fresh], [self.entry()])
        self.assertEqual(fresh["locales"], self.entry(ident="new")["locales"])

    def test_malformed_optional_locales_are_ignored(self):
        for bad in ([], None, {"fr": "not a field map"}):
            fresh = self.entry()
            old = self.entry()
            old["locales"] = bad
            keep_localized_descriptions([fresh], [old])
            self.assertEqual(fresh["locales"], self.entry()["locales"])


if __name__ == "__main__":
    unittest.main()

