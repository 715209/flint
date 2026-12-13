import subprocess
import unittest
from unittest.mock import patch
from urllib.parse import urlsplit

from main import WebSearch, direct_url, open_url


class WebSearchTest(unittest.TestCase):
    def setUp(self):
        self.extension = WebSearch()
        self.extension.on_init({})

    def test_prefix_search_encodes_only_the_terms(self):
        self.assertEqual(self.extension.on_query("gh  Rust & café/+?# ", False), [{
            "key": "https://github.com/search?q=Rust%20%26%20caf%C3%A9%2F%2B%3F%23",
            "title": "Search GitHub for “Rust & café/+?#”",
            "kind": "Web",
            "action": "Search",
            "score": 10000,
        }])

    def test_builtin_engines(self):
        hosts = {
            "g": "www.google.com",
            "ddg": "duckduckgo.com",
            "gh": "github.com",
            "yt": "www.youtube.com",
            "w": "en.wikipedia.org",
            "nix": "search.nixos.org",
            "nixopt": "search.nixos.org",
            "hm": "home-manager-options.extranix.com",
            "crates": "crates.io",
            "rs": "docs.rs",
        }
        for keyword, host in hosts.items():
            with self.subTest(keyword=keyword):
                row, = self.extension.on_query(f"{keyword} flint", False)
                self.assertEqual(urlsplit(row["key"]).hostname, host)
                self.assertEqual(row["score"], 10000)
        for keyword, path in (("nix", "/packages"), ("nixopt", "/options")):
            row, = self.extension.on_query(f"{keyword} flint", False)
            self.assertEqual(urlsplit(row["key"]).path, path)

    def test_fallback_and_keyword_without_terms(self):
        for query in ("gh", "gh   ", "unknown something"):
            with self.subTest(query=query):
                row, = self.extension.on_query(query, False)
                self.assertEqual(row["title"], f"Search the web for “{query.strip()}”")
                self.assertEqual(row["score"], 1)
                self.assertEqual(row["key"], "https://www.google.com/search?q=" + query.strip().replace(" ", "%20"))
        self.assertEqual(self.extension.on_query("  ", False), [])

    def test_settings_add_and_override_engines_and_select_default(self):
        self.extension.on_init({
            "engines": {
                "g": "https://example.com/{query}",
                "wiki": "https://example.org/search?term={query}",
            },
            "default": "wiki",
        })
        self.assertEqual(self.extension.on_query("g hi", False)[0]["key"], "https://example.com/hi")
        self.assertEqual(self.extension.on_query("wiki hi", False)[0]["key"], "https://example.org/search?term=hi")
        self.assertEqual(self.extension.on_query("hi", False)[0]["key"], "https://example.org/search?term=hi")

    def test_direct_domain_keeps_fallback_row(self):
        direct, fallback = self.extension.on_query("example.com", False)
        self.assertEqual(direct, {
            "key": "https://example.com",
            "title": "Open example.com",
            "kind": "Web",
            "action": "Open",
            "score": 10000,
        })
        self.assertEqual(fallback["score"], 1)
        self.assertEqual(fallback["key"], "https://www.google.com/search?q=example.com")

    def test_detects_web_urls_and_domains(self):
        for query, expected in (
            ("https://example.com/search?q=a%20b", "https://example.com/search?q=a%20b"),
            ("http://localhost:8090", "http://localhost:8090"),
            ("sub.example.com:443/path", "https://sub.example.com:443/path"),
            ("bücher.de", "https://bücher.de"),
        ):
            with self.subTest(query=query):
                self.assertEqual(direct_url(query), expected)
        for query in (
            "launcher", "gh example.com", "1.23", "localhost",
            "foo..com", "-example.com", "example.com:abc", "https:///path",
            "user@example.com", "file:///etc/passwd", "www.example.com\\path",
        ):
            with self.subTest(query=query):
                self.assertIsNone(direct_url(query))

    @patch("main.threading.Thread")
    def test_activate_queues_worker_and_hides(self, thread):
        url = "https://example.com"
        self.assertEqual(self.extension.on_activate(url), "hide")
        thread.assert_called_once_with(target=open_url, args=(url,), daemon=True)
        thread.return_value.start.assert_called_once_with()

    @patch("main.subprocess.Popen")
    def test_worker_opens_url_detached(self, popen):
        url = "https://example.com"
        open_url(url)
        popen.assert_called_once_with(
            ["xdg-open", url],
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
