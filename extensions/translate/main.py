import json
import re
import threading
from collections import OrderedDict
from http.client import HTTPException
from urllib import parse, request

from flint_extension import Extension


ENDPOINT = "https://translate.googleapis.com/translate_a/single"
DEBOUNCE_SECONDS = 0.25
REQUEST_TIMEOUT = 3
CACHE_SIZE = 64
RESULT_KEY = "translation:"
PREFIX = re.compile(r"tr(?::([a-zA-Z]{2,3}(?:-[a-zA-Z0-9]+)*))? ")
LANGUAGE_NAMES = {
    "ar": "Arabic",
    "cs": "Czech",
    "da": "Danish",
    "de": "German",
    "el": "Greek",
    "en": "English",
    "es": "Spanish",
    "fi": "Finnish",
    "fr": "French",
    "he": "Hebrew",
    "hi": "Hindi",
    "hu": "Hungarian",
    "id": "Indonesian",
    "it": "Italian",
    "ja": "Japanese",
    "ko": "Korean",
    "nl": "Dutch",
    "no": "Norwegian",
    "pl": "Polish",
    "pt": "Portuguese",
    "ro": "Romanian",
    "ru": "Russian",
    "sv": "Swedish",
    "th": "Thai",
    "tr": "Turkish",
    "uk": "Ukrainian",
    "vi": "Vietnamese",
    "zh": "Chinese",
    "zh-cn": "Chinese (Simplified)",
    "zh-tw": "Chinese (Traditional)",
}


def parse_query(query, mode, default_target):
    target = default_target
    if not mode:
        prefix = PREFIX.match(query)
        if not prefix:
            return None
        target = prefix[1] or default_target
        query = query[prefix.end():]
    text = query.strip()
    return (text, target) if text else None


def parse_response(payload):
    if isinstance(payload, list) and len(payload) > 2:
        segments, source = payload[0], payload[2]
        if isinstance(source, str) and source and isinstance(segments, list) and all(
            isinstance(segment, list) and segment and isinstance(segment[0], str)
            for segment in segments
        ):
            text = "".join(segment[0] for segment in segments)
            if text:
                return text, source
    raise ValueError("Unexpected response from Google Translate")


def fetch_translation(text, target):
    params = parse.urlencode({
        "client": "gtx",
        "sl": "auto",
        "tl": target,
        "dt": "t",
        "q": text,
    })
    with request.urlopen(f"{ENDPOINT}?{params}", timeout=REQUEST_TIMEOUT) as response:
        return parse_response(json.load(response))


def language_name(code):
    normalized = code.lower()
    return LANGUAGE_NAMES.get(normalized, LANGUAGE_NAMES.get(normalized.split("-")[0], code))


def row(key, title, detail, action):
    return {
        "key": key,
        "title": title,
        "detail": detail,
        "kind": "Translate",
        "action": action,
        "score": 200,
    }


class Translate(Extension):
    def __init__(self):
        self.target = "en"
        self.alt_target = "nl"
        self._lock = threading.Lock()
        self._cache = OrderedDict()
        self._active = None
        self._generation = 0
        self._timer = None
        self._result = None
        self._previous = None

    def on_init(self, settings):
        for name in ("target", "alt_target"):
            value = settings.get(name)
            if isinstance(value, str) and value.strip():
                setattr(self, name, value.strip())

    def _cancel(self):
        self._generation += 1
        if self._timer is not None:
            self._timer.cancel()
            self._timer = None

    def on_shown(self):
        with self._lock:
            self._cancel()
            self._active = self._result = self._previous = None

    def on_query(self, query, mode):
        key = parse_query(query, mode, self.target)
        with self._lock:
            if key is None:
                self._cancel()
                self._active = self._result = self._previous = None
                return []
            if key != self._active:
                self._cancel()
                self._active = key
                self._result = self._cache.get(key)
                if self._result is not None:
                    self._cache.move_to_end(key)
                    self._previous = self._result
                else:
                    self._timer = threading.Timer(
                        DEBOUNCE_SECONDS, self._translate, args=(key, self._generation)
                    )
                    self._timer.daemon = True
                    self._timer.start()
            return [self._result or self._previous or row("pending", "Translating…", "", "Wait")]

    def _translate(self, key, generation):
        with self._lock:
            if generation != self._generation:
                return
        text, target = key
        try:
            translated, source = fetch_translation(text, target)
            if source.lower() == target.lower() and source.lower() != self.alt_target.lower():
                with self._lock:
                    if generation != self._generation:
                        return
                target = self.alt_target
                translated, _ = fetch_translation(text, target)
            detail = f"{language_name(source)} → {language_name(target)}"
            result = row(RESULT_KEY + translated, translated, detail, "Copy")
        except (HTTPException, OSError, ValueError) as error:
            result = row("failed", "Translation failed", str(error), "Stay")

        with self._lock:
            if generation != self._generation:
                return
            self._timer = None
            self._result = result
            if result["key"].startswith(RESULT_KEY):
                self._previous = result
                self._cache[key] = result
                if len(self._cache) > CACHE_SIZE:
                    self._cache.popitem(last=False)
        self.changed()

    def on_activate(self, key):
        if key.startswith(RESULT_KEY):
            self.copy(key[len(RESULT_KEY):])
            return "hide"
        return "stay"


if __name__ == "__main__":
    Translate().run()
