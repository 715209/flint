import re
import subprocess
import sys
import threading
from urllib.parse import quote, urlsplit

from flint_extension import Extension


ENGINES = {
    "g": ("Google", "https://www.google.com/search?q={query}"),
    "ddg": ("DuckDuckGo", "https://duckduckgo.com/?q={query}"),
    "gh": ("GitHub", "https://github.com/search?q={query}"),
    "yt": ("YouTube", "https://www.youtube.com/results?search_query={query}"),
    "w": ("Wikipedia", "https://en.wikipedia.org/w/index.php?search={query}"),
    "nix": ("NixOS packages", "https://search.nixos.org/packages?query={query}"),
    "nixopt": ("NixOS options", "https://search.nixos.org/options?query={query}"),
    "hm": ("Home Manager options", "https://home-manager-options.extranix.com/?query={query}"),
    "crates": ("crates.io", "https://crates.io/search?q={query}"),
    "rs": ("docs.rs", "https://docs.rs/releases/search?query={query}"),
}
DOMAIN_LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", re.IGNORECASE)


def direct_url(query):
    if not query or not query.isprintable() or any(c.isspace() or c == "\\" for c in query):
        return None
    has_scheme = query.lower().startswith(("https://", "http://"))
    url = query if has_scheme else "https://" + query
    try:
        parsed = urlsplit(url)
        if not parsed.hostname or parsed.port == 0:
            return None
        if has_scheme:
            return url
        if parsed.username is not None:
            return None
        hostname = parsed.hostname.encode("idna").decode("ascii").removesuffix(".")
    except (ValueError, UnicodeError):
        return None

    labels = hostname.split(".")
    tld = labels[-1]
    if (
        len(labels) >= 2
        and len(hostname) <= 253
        and all(DOMAIN_LABEL.fullmatch(label) for label in labels)
        and (len(tld) >= 2 and tld.isalpha() or tld.startswith("xn--"))
    ):
        return url
    return None


def open_url(url):
    try:
        subprocess.Popen(
            ["xdg-open", url],
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).wait()
    except OSError as error:
        print(f"websearch: cannot start xdg-open: {error}", file=sys.stderr)


class WebSearch(Extension):
    def on_init(self, settings):
        self.engines = ENGINES.copy()
        configured = settings.get("engines")
        if isinstance(configured, dict):
            for keyword, template in configured.items():
                if (
                    keyword
                    and not any(c.isspace() for c in keyword)
                    and isinstance(template, str)
                    and "{query}" in template
                    and template.lower().startswith(("https://", "http://"))
                ):
                    name = self.engines.get(keyword, (keyword,))[0]
                    self.engines[keyword] = (name, template)
        default = settings.get("default", "g")
        self.default = default if isinstance(default, str) and default in self.engines else "g"

    def on_query(self, query, mode):
        query = query.strip()
        if mode or not query:
            return []

        keyword, _, terms = query.partition(" ")
        terms = terms.strip()
        if keyword in self.engines and terms:
            name, template = self.engines[keyword]
            title = f"Search {name} for “{terms}”"
            score = 10000
        else:
            _, template = self.engines[self.default]
            terms = query
            title = f"Search the web for “{query}”"
            score = 1

        rows = []
        url = direct_url(query)
        if url:
            rows.append({
                "key": url,
                "title": f"Open {query}",
                "kind": "Web",
                "action": "Open",
                "score": 10000,
            })
        rows.append({
            "key": template.replace("{query}", quote(terms, safe="")),
            "title": title,
            "kind": "Web",
            "action": "Search",
            "score": score,
        })
        return rows

    def on_activate(self, key):
        threading.Thread(target=open_url, args=(key,), daemon=True).start()
        return "hide"


if __name__ == "__main__":
    WebSearch().run()
