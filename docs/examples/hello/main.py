from flint_extension import Extension


class Hello(Extension):
    def on_query(self, query, mode):
        if mode:
            rows = [
                {
                    "key": "copy-mode-greeting",
                    "title": "Copy greeting",
                    "detail": "Copy text to the clipboard",
                    "kind": "Greeting",
                    "action": "Copy",
                },
                {
                    "key": "stay",
                    "title": "Stay in Hello",
                    "detail": "Keep the launcher open",
                },
            ]
            if not query:
                return rows
            return [row for row in rows if query.casefold() in row["title"].casefold()]

        if "hello" not in query.casefold():
            return []
        return [
            {
                "key": "hello-result",
                "title": "Hello from an extension",
                "detail": "A live result from the example process",
                "kind": "Example",
                "action": "Open",
                "score": 180,
            },
            {
                "key": "copy-search-greeting",
                "title": "Copy greeting",
                "detail": "Copy text to the clipboard",
                "kind": "Greeting",
                "action": "Copy",
            },
        ]

    def on_activate(self, key):
        if key in ("copy-mode-greeting", "copy-search-greeting"):
            self.copy("Hello from Flint!", sensitive=False)
        return "stay"


Hello().run()
