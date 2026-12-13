import io
import json
import sys
import threading
import unittest
from http.client import IncompleteRead
from pathlib import Path
from unittest.mock import Mock, patch
from urllib.error import URLError
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "lib"))
from extensions.translate import main


GOOGLE_RESPONSE = b"""[
  [["Guten Morgen! ", "Good morning! ", null, null, 10],
   ["Wie geht es dir?", "How are you?", null, null, 10]],
  null, "en"
]"""


def response(translated, source):
    return io.BytesIO(json.dumps([[[translated]], None, source]).encode())


class ManualTimer:
    instances = None

    def __init__(self, interval, function, args):
        self.interval = interval
        self.function = function
        self.args = args
        self.cancelled = False

    def start(self):
        self.instances.append(self)

    def cancel(self):
        self.cancelled = True

    def fire(self):
        self.function(*self.args)


class ParsingTests(unittest.TestCase):
    def test_prefix_and_mode(self):
        parse_query = main.parse_query
        self.assertEqual(parse_query("tr hallo", False, "en"), ("hallo", "en"))
        self.assertEqual(parse_query("tr:de good morning", False, "en"), ("good morning", "de"))
        self.assertEqual(parse_query("tr:zh-CN hello", False, "en"), ("hello", "zh-CN"))
        for query in ("translate", "tree", "hello tr hallo", "tr:", "tr:de  ", "tr:! hello"):
            with self.subTest(query=query):
                self.assertIsNone(parse_query(query, False, "en"))
        self.assertEqual(parse_query("good morning", True, "nl"), ("good morning", "nl"))
        self.assertEqual(parse_query("tr:de hallo", True, "nl"), ("tr:de hallo", "nl"))
        self.assertIsNone(parse_query("  ", True, "en"))

    def test_google_response_fixture(self):
        self.assertEqual(
            main.parse_response(json.loads(GOOGLE_RESPONSE)),
            ("Guten Morgen! Wie geht es dir?", "en"),
        )
        for payload in ([[], None, "en"], ["not segments", None, "en"]):
            with self.assertRaisesRegex(ValueError, "Unexpected response"):
                main.parse_response(payload)


class TranslationTests(unittest.TestCase):
    def setUp(self):
        ManualTimer.instances = self.timers = []
        self.enterContext(patch.object(main.threading, "Timer", ManualTimer))
        self.urlopen = self.enterContext(patch.object(main.request, "urlopen"))
        self.extension = main.Translate()
        self.extension.changed = Mock()
        self.extension.copy = Mock()

    def test_debounce_and_cancel_on_ordinary_queries(self):
        self.assertEqual(self.extension.on_query("hello", False), [])
        self.assertEqual(self.timers, [])
        for query in ("tr:de good", "tr:de good morning"):
            self.assertEqual(self.extension.on_query(query, False)[0]["title"], "Translating…")
        old, latest = self.timers
        self.assertEqual(latest.interval, 0.25)
        self.assertTrue(old.cancelled)
        old.fire()
        self.urlopen.assert_not_called()

        self.assertEqual(self.extension.on_query("ordinary search", False), [])
        self.assertTrue(latest.cancelled)
        latest.fire()
        self.urlopen.assert_not_called()
        self.extension.changed.assert_not_called()

    def test_latest_in_flight_response_wins(self):
        started, release = threading.Event(), threading.Event()

        def open_url(url, timeout):
            if parse_qs(urlsplit(url).query)["q"] == ["old"]:
                started.set()
                if not release.wait(3):
                    raise TimeoutError("test did not release the old response")
                return response("oud", "en")
            return response("nieuw", "en")

        self.urlopen.side_effect = open_url
        self.extension.on_query("tr:nl old", False)
        old = threading.Thread(target=self.timers[-1].fire)
        old.start()
        try:
            self.assertTrue(started.wait(3))
            self.extension.on_query("tr:nl new", False)
            self.timers[-1].fire()
        finally:
            release.set()
            old.join(3)

        self.assertFalse(old.is_alive())
        self.assertEqual(self.extension.on_query("tr:nl new", False)[0]["title"], "nieuw")
        self.extension.changed.assert_called_once()

    def test_url_fallback_cache_previous_and_copy(self):
        self.extension.on_init({"target": "de", "alt_target": "fr"})
        self.urlopen.side_effect = [response("Morgen & Abend", "de"), response("Matin et soir", "de")]
        self.extension.on_query("Morgen & Abend", True)
        self.timers[-1].fire()
        item, = self.extension.on_query("Morgen & Abend", True)
        self.assertEqual((item["title"], item["detail"], item["kind"], item["action"]),
                         ("Matin et soir", "German → French", "Translate", "Copy"))
        for call, target in zip(self.urlopen.call_args_list, ("de", "fr"), strict=True):
            url, = call.args
            self.assertEqual(call.kwargs, {"timeout": 3})
            self.assertEqual(url.split("?")[0], main.ENDPOINT)
            self.assertEqual(parse_qs(urlsplit(url).query), {
                "client": ["gtx"], "sl": ["auto"], "tl": [target], "dt": ["t"],
                "q": ["Morgen & Abend"],
            })

        self.assertEqual(self.extension.on_query("another query", True), [item])
        self.assertEqual(self.extension.on_activate(item["key"]), "hide")
        self.extension.copy.assert_called_once_with("Matin et soir")
        self.extension.on_shown()
        self.assertEqual(self.extension.on_query("Morgen & Abend", True), [item])
        self.assertEqual(len(self.timers), 2)

    def test_network_error_is_displayed_without_retry_loop(self):
        self.urlopen.side_effect = URLError("offline")
        self.extension.on_query("tr hallo", False)
        self.timers[-1].fire()
        item, = self.extension.on_query("tr hallo", False)
        self.assertEqual(item["title"], "Translation failed")
        self.assertIn("offline", item["detail"])
        self.assertEqual(len(self.timers), 1)
        self.assertEqual(self.extension.on_activate(item["key"]), "stay")
        self.extension.copy.assert_not_called()

    def test_incomplete_http_response_is_reported(self):
        self.urlopen.side_effect = IncompleteRead(b"[]", 12)
        self.extension.on_query("tr hallo", False)
        self.timers[-1].fire()
        item, = self.extension.on_query("tr hallo", False)
        self.assertEqual(item["title"], "Translation failed")
        self.assertIn("IncompleteRead", item["detail"])


if __name__ == "__main__":
    unittest.main()
