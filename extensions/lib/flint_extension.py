import json
import sys
import threading


class Extension:
    """Handlers run on different threads.

    `on_query` runs on a worker thread; `on_activate` and `on_shown` run on the
    main thread. Use a lock for state shared between handlers.
    """

    def on_init(self, settings):
        pass

    def on_query(self, query, mode):
        return []

    def on_activate(self, key):
        return "hide"

    def on_shown(self):
        pass

    def on_text_targets(self, action, text):
        """Targets for a `[[text_action]]`: dicts with `key`, `title` and optional `detail`."""
        return []

    def on_text_action(self, action, text, target):
        """Returns an effect, or `("query", text)` to replace what is typed."""
        return "stay"

    def changed(self):
        self._send({"type": "changed"})

    def copy(self, text, sensitive=False):
        self._send({"type": "copy", "text": text, "sensitive": sensitive})

    def type_text(self, text):
        self._send({"type": "type", "text": text})

    def run(self):
        self._output_lock = threading.Lock()
        self._query_condition = threading.Condition()
        self._pending_query = None
        self._running = True
        threading.Thread(target=self._query_loop, daemon=True).start()

        for line in sys.stdin:
            try:
                message = json.loads(line)
            except json.JSONDecodeError as error:
                print(f"flint_extension: invalid input: {error}", file=sys.stderr)
                continue
            kind = message.get("type")
            if kind == "init":
                self._call("on_init", message.get("settings", {}))
            elif kind == "query":
                query_id = message.get("id")
                if not isinstance(query_id, int):
                    print("flint_extension: query has no integer id", file=sys.stderr)
                    continue
                with self._query_condition:
                    self._pending_query = message
                    self._query_condition.notify()
            elif kind == "activate":
                effect = self._call("on_activate", message.get("key", ""))
                if effect not in ("hide", "stay", "enter"):
                    effect = "hide"
                self._send({"type": "done", "effect": effect})
            elif kind == "shown":
                self._call("on_shown")
            elif kind == "text_targets":
                items = self._call(
                    "on_text_targets", message.get("action", ""), message.get("text", "")
                )
                if not isinstance(items, list):
                    items = []
                self._send({"type": "targets", "id": message.get("id"), "items": items})
            elif kind == "text_action":
                effect = self._call(
                    "on_text_action",
                    message.get("action", ""),
                    message.get("text", ""),
                    message.get("target"),
                )
                if isinstance(effect, tuple) and len(effect) == 2 and effect[0] == "query":
                    self._send({"type": "done", "effect": "query", "query": effect[1]})
                else:
                    if effect not in ("hide", "stay", "enter"):
                        effect = "stay"
                    self._send({"type": "done", "effect": effect})

        with self._query_condition:
            self._running = False
            self._query_condition.notify_all()

    def _query_loop(self):
        while True:
            with self._query_condition:
                while self._running and self._pending_query is None:
                    self._query_condition.wait()
                if not self._running:
                    return
                message = self._pending_query
                self._pending_query = None

            items = self._call(
                "on_query",
                message.get("query", ""),
                bool(message.get("mode", False)),
            )
            if not isinstance(items, list):
                items = []

            with self._query_condition:
                stale = self._pending_query is not None
                if not stale and self._running:
                    self._send(
                        {
                            "type": "results",
                            "id": message["id"],
                            "items": items,
                        }
                    )

    def _call(self, method, *args):
        try:
            return getattr(self, method)(*args)
        except Exception as error:
            print(f"flint_extension: {method} failed: {error}", file=sys.stderr)
            return None

    def _send(self, message):
        if not getattr(self, "_running", False):
            return
        try:
            with self._output_lock:
                sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
                sys.stdout.flush()
        except (BrokenPipeError, OSError) as error:
            print(f"flint_extension: output failed: {error}", file=sys.stderr)


def run(extension):
    extension.run()
