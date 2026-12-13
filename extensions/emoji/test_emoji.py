import unittest
from unittest.mock import patch

from main import Emoji


class EmojiTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.extension = Emoji()
        cls.extension.on_init({})

    def test_all_query_words_must_match_word_prefixes(self):
        rows = self.extension.on_query("FACE grin", True)
        self.assertEqual(rows[0]["title"], "😀 grinning face")
        self.assertEqual(rows[0]["action"], "Copy")
        self.assertEqual(self.extension.on_query("rinn face", True), [])
        self.assertEqual(self.extension.on_query("grin nonexistent", True), [])

    def test_aliases(self):
        for query, character in (
            ("thumb u", "👍"), ("heart", "❤"), ("tada", "🎉"), ("shrug", "🤷"),
        ):
            with self.subTest(query=query):
                rows = self.extension.on_query(query, True)
                self.assertIn(character, [row["key"] for row in rows])

    def test_hyphenated_name_matches_in_mode_and_main_search(self):
        for query, mode in (("t-shirt", True), (":t-shirt", False)):
            with self.subTest(query=query):
                rows = self.extension.on_query(query, mode)
                self.assertEqual(rows[0]["title"], "👕 t-shirt")

    def test_common_symbols(self):
        for query, character in (
            ("check mark", "✓"), ("ballot x", "✗"), ("rightwards arrow", "→"),
            ("plus minus", "±"), ("euro sign", "€"),
        ):
            with self.subTest(query=query):
                rows = self.extension.on_query(query, True)
                self.assertIn(character, [row["key"] for row in rows])

    def test_symbol_only_query_matches_character_instead_of_listing_defaults(self):
        for query, mode, expected in (
            ("±", True, ["±"]), (":±", False, ["±"]), ("→", True, ["→"]),
            (":??", False, []),
        ):
            with self.subTest(query=query):
                rows = self.extension.on_query(query, mode)
                self.assertEqual([row["key"] for row in rows], expected)
        self.assertEqual(len(self.extension.on_query(":", False)), 8)

    def test_pasted_symbol_ignores_variation_selectors_and_joiners(self):
        for query, mode in (("❤️", True), (":❤\ufe0e", False), (":❤\ufe0f\u200d", False)):
            with self.subTest(query=query, mode=mode):
                rows = self.extension.on_query(query, mode)
                self.assertEqual([row["key"] for row in rows], ["❤"])
        self.assertEqual(self.extension.on_query(":\ufe0f", False), [])

    def test_mode_cap(self):
        rows = self.extension.on_query("", True)
        self.assertEqual(len(rows), 50)
        self.assertNotIn("score", rows[0])

    def test_main_search_requires_colon_and_prioritizes_exact_match(self):
        self.assertEqual(self.extension.on_query("fire", False), [])
        rows = self.extension.on_query(":fire", False)
        self.assertEqual(rows[0]["title"], "🔥 fire")
        self.assertGreater(rows[0]["score"], rows[1]["score"])
        self.assertEqual(len(self.extension.on_query(":face", False)), 8)

    def test_activate_copies_character_and_hides(self):
        with patch.object(self.extension, "copy") as copy:
            self.assertEqual(self.extension.on_activate("🔥"), "hide")
            copy.assert_called_once_with("🔥")
