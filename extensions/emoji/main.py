import re
import unicodedata
from itertools import chain

from flint_extension import Extension


RANGES = (
    (0x1F600, 0x1F64F),
    (0x1F300, 0x1F5FF),
    (0x1F680, 0x1F6FF),
    (0x1F900, 0x1F9FF),
    (0x1FA70, 0x1FAFF),
    (0x2600, 0x27BF),
    (0x20A0, 0x20CF),
    (0x2190, 0x22FF),
)
COMMON_SYMBOLS = "±×÷¢£¥©®°™"
ALIASES = {
    "👍": ("thumbs up",),
    "👎": ("thumbs down",),
    "❤": ("heart", "love"),
    "🎉": ("tada", "celebrate"),
    "🤷": ("shrug",),
    "✅": ("check", "tick"),
    "✓": ("tick",),
    "✗": ("cross",),
    "±": ("plus minus",),
}
WORD = re.compile(r"[^\W_]+")
PRESENTATION_MARK = re.compile(r"[\u200c\u200d\ufe00-\ufe0f\U000e0100-\U000e01ef]")


def build_catalog():
    characters = (
        chr(codepoint)
        for first, last in RANGES
        for codepoint in range(first, last + 1)
    )
    for character in chain(characters, COMMON_SYMBOLS):
        name = unicodedata.name(character, "").lower()
        if name:
            phrases = tuple(
                tuple(WORD.findall(phrase)) for phrase in (name, *ALIASES.get(character, ()))
            )
            words = frozenset(chain.from_iterable(phrases))
            yield character, name, phrases, words


class Emoji(Extension):
    def on_init(self, settings):
        self.catalog = tuple(build_catalog())

    def on_query(self, query, mode):
        if not mode:
            if not query.startswith(":"):
                return []
            query = query[1:]
        terms = tuple(WORD.findall(query.casefold()))
        if terms:
            matches = [
                entry for entry in self.catalog
                if all(any(word.startswith(term) for word in entry[3]) for term in terms)
            ]
            matches.sort(key=lambda entry: (terms not in entry[2], not entry[3].issuperset(terms)))
        elif literal := query.strip():
            symbol = PRESENTATION_MARK.sub("", literal)
            matches = [entry for entry in self.catalog if symbol in entry[0]] if symbol else []
        else:
            matches = self.catalog

        rows = []
        limit = 50 if mode else 8
        for index, (character, name, _, _) in enumerate(matches[:limit]):
            row = {"key": character, "title": f"{character} {name}", "action": "Copy"}
            if not mode:
                row["score"] = 300 - index
            rows.append(row)
        return rows

    def on_activate(self, key):
        self.copy(key)
        return "hide"


if __name__ == "__main__":
    Emoji().run()
