# Extensions

An extension adds rows to flint: commands, live results, or a whole mode of its own
(like `bluetooth` or `emoji`). Extensions are separate programs, in any language. flint
starts each one once, when the daemon starts, and keeps it running, so typing never waits
for a program to launch.

## Layout

An extension is a directory with a `manifest.toml`:

```
~/.config/flint/extensions/bluetooth/
  manifest.toml
  main.py
```

flint looks in, in order (a later directory with the same extension `name` wins):

1. `$FLINT_EXTENSIONS_DIR` when set, otherwise `<prefix>/share/flint/extensions`, where
   `<prefix>` is the parent of the directory holding the `flint` binary (bundled extensions).
2. `$XDG_CONFIG_HOME/flint/extensions` (your own).

## Manifest

Modes use the list layout by default and show `Filter` as their input placeholder. Set
`layout = "grid"` to display mode results as a grid, and set `placeholder` to customize
the mode input text.

```toml
name = "bluetooth"            # unique id: [a-z0-9-]+
title = "Bluetooth"           # shown in the mode chip and the entry row

# Long-running program, relative to this directory. Optional: an extension with only
# [[command]] entries needs no program at all.
exec = ["python3", "main.py"]

# Receive main-search queries (default false). Without it the program only sees queries
# inside its own mode.
search = true

# Own a mode. Entered from a row titled `title` in the main search, or with
# `flint show <name>`.
mode = true

# Optional mode presentation settings. Defaults are "list" and "Filter".
layout = "grid"
placeholder = "Search KLIPY"

# Static commands, matched by flint itself. No program runs until one is chosen.
[[command]]
title = "Reboot"
detail = "Restart the computer"
run = ["systemctl", "reboot"]
confirm = true                # Enter twice: the first press asks "Press Enter again"
icon = "system-reboot"
```

## Settings

Users configure extensions in `config.toml`:

```toml
[extensions]
disabled = ["spotify"]

[extensions.translate]
target = "en"
```

The table under `[extensions.<name>]` is handed to the extension in `init`.

## Protocol

Newline-delimited JSON on the program's stdin (from flint) and stdout (to flint), one object
per line, UTF-8. Anything on stderr goes to flint's log. Unknown fields and unknown message
types must be ignored by both sides.
Extensions must exit when stdin closes.

### flint → extension

```json
{"type":"init","protocol":1,"settings":{"target":"en"}}
{"type":"query","id":7,"query":"air","mode":false}
{"type":"activate","key":"dev_08_FF_44_51_9A_65"}
{"type":"activate","key":"dev_08_FF_44_51_9A_65","alt":true}
{"type":"activate","key":"dev_08_FF_44_51_9A_65","action":"forget"}
{"type":"shown"}
```

- `init` is sent once, first.
- `query` is sent on every keystroke: for the main search when `search = true`
  (`mode: false`), and inside the extension's mode (`mode: true`, `query` may be empty).
  `id` increases; only the latest matters. flint never waits for the answer: rows appear
  as soon as they arrive.
- `activate` is sent when the user presses Enter on one of the extension's rows. When the
  selected item has `alt_action`, Shift+Enter sends `"alt": true`; otherwise Shift+Enter
  does nothing. When the item lists `actions`, `"action"` carries the id of the one to run.
- `shown` is sent each time the launcher opens. Use it to refresh cached state.

flint sets `FLINT_EXTENSION=<name>` in the program's environment and prepends the bundled
`lib` directory (next to the bundled extensions) to `PYTHONPATH`, so Python extensions can
`import flint_extension`, a small helper that does the protocol loop for you.

### extension → flint

```json
{"type":"results","id":7,"items":[ ... ]}
{"type":"done","effect":"hide"}
{"type":"changed"}
{"type":"copy","text":"hunter2","sensitive":true}
{"type":"copy","path":"/home/user/.cache/flint/gifs/hello-md.gif","mime":"image/gif"}
```

- `results` answers `query` with the same `id`. Answers to older ids are dropped.
- `done` answers `activate`. `effect` is `"hide"` (close the launcher, the default),
  `"stay"` (keep it open and query again), or `"enter"` (enter this extension's mode).
  Answer immediately and do slow work afterwards (then send `changed`): flint waits at most
  150 ms for `done` before closing the launcher anyway.
- `changed`: state changed on its own (a device connected, a song changed); flint
  re-sends the current query if the launcher is open.
- `copy` puts `text` on the clipboard. With `sensitive: true` it is marked as a password
  (`x-kde-passwordManagerHint: secret`), so clipboard history skips it. Image copies may
  instead specify an absolute `path` and `mime`; Flint accepts `image/*` files up to 20 MiB.

### Items

```json
{
  "key": "dev_08_FF_44_51_9A_65",
  "title": "AirPods Max",
  "detail": "Connected · 80%",
  "kind": "Bluetooth",
  "action": "Disconnect",
  "icon": "audio-headphones",
  "preview": "/home/user/.cache/flint/gifs/hello-sm.webp",
  "alt_action": "Copy GIF",
  "actions": [
    {"id": "toggle", "label": "Disconnect"},
    {"id": "forget", "label": "Forget", "shortcut": "delete"}
  ],
  "score": 150,
  "confirm": false,
  "children": [
    {"key": "toggle@/org/bluez/hci0/dev_AA", "title": "Disconnect"}
  ]
}
```

Only `key` and `title` are required.

- `kind`: right-hand label; defaults to the extension's `title`.
- `action`: label for Enter; defaults to `"Open"`.
- `icon`: a freedesktop icon name or an absolute path to a PNG, JPEG, or SVG.
- `preview`: an absolute path to an animated GIF or WebP used as a selected grid-cell preview.
- `alt_action`: a label for Shift+Enter. The extension handles this activation through
  `activate_alt`; its default effect is to stay.
- `actions`: everything the item can do. The first runs on Enter. `shortcut` is optional and
  is `"shift+enter"` or `"delete"`. When present, `actions` replaces `action` and
  `alt_action`. The Rust helper passes these to `run_action`.
- `score`: main search only. When omitted, flint fuzzy-matches `title` against the query
  and drops the item if it does not match, so a fixed list can be returned unchanged for
  every query. When present it is used as is; a good fuzzy match of a short word scores
  around 100 to 200. Inside a mode, rows keep the order they were sent in.
- `confirm`: the first Enter only asks for a second one.
- `children`: what the Right arrow lists when the user steps into the item. Each child is an
  item like any other (it can have `actions`, and `children` of its own) and is activated
  by its own `key`, which must differ from every other key in the reply. flint filters
  children by `title` itself as the user types; without a filter they keep the order they
  were sent in. While the user is inside an item, flint keeps showing the children from the
  latest `results`, so send `changed` when they change. Items without `children` cannot be
  stepped into. An older flint ignores the field.

Grid modes use square, cropped cells; the selected item's title shows in its tile. The
launcher decodes the GIF/WebP previews of the cells in view off the UI thread and plays them
all; a cell shows its `icon` thumbnail until its preview is ready.

## Rust helper

Rust extension code lives in `crates/flint-ext-<name>/`, with a binary named
`flint-ext-<name>`. Its manifest lives in `extensions/<name>/manifest.toml` and invokes
that binary:

```toml
name = "bluetooth"
title = "Bluetooth"
exec = ["flint-ext-bluetooth"]
search = true
mode = true
```

Workspace membership uses `crates/*`, so an extension branch adds its crate directory and
manifest directory without editing the workspace list. A minimal Rust extension is:

```rust
use flint_extension::{Action, Effect, Extension, Handle, Item, Shortcut, Value, run};

struct Hello(Option<Handle>);

impl Extension for Hello {
    fn init(&mut self, _settings: &Value, handle: Handle) {
        self.0 = Some(handle);
    }

    fn query(&mut self, query: &str, _mode: bool) -> Vec<Item> {
        vec![
            Item::new("hello", format!("Hello, {query}"))
                .add_action(Action::new("greet", "Greet"))
                .add_action(Action::new("copy", "Copy").shortcut(Shortcut::ShiftEnter)),
        ]
    }

    fn run_action(&mut self, _key: &str, action: &str) -> Effect {
        if action == "copy"
            && let Some(handle) = &self.0
        {
            handle.copy("Hello", false);
        }
        Effect::Hide
    }
}

fn main() {
    run(Hello(None));
}
```

`query` should return quickly from cached state. Run slow work on the extension's own threads,
then call `Handle::changed()` after updating that state.

List everything a row can do with `Item::add_action`; the first action added is the one Enter
runs, and `run_action` receives the row's key and the chosen action's id. A row without
actions gets a single `Open` action that calls `activate`. `confirm` applies to the whole
row, so an action that needs confirming on a row whose Enter does not (the bundled Bluetooth
extension's `Forget device`) has to ask for a second choice itself. `open_url` opens a URL
with `xdg-open` and waits for it, so call it from a thread.

`Item::child` adds a row to what stepping into an item lists. The bundled Bluetooth extension
lists a device's actions that way, and the media extension a player's controls.

The bundled Rust extensions expose these actions, the first being the Enter action:

| Extension | Row | Actions |
| --- | --- | --- |
| bluetooth | Adapter | Turn on / Turn off |
| bluetooth | Device | Connect / Disconnect, Forget device (chosen twice) |
| emoji | Character | Copy, Copy name, Copy code point |
| gifs | Search row | Search |
| gifs | GIF | Copy link, Copy GIF (Shift+Enter), Open in browser |
| media | Track and control rows | The row's control, then Play / Pause, Next, Previous, Shuffle, Stop |
| media | Switch to player | Switch, Play/Pause, Next, Previous, Stop |
| translate | Translation | Copy, Open in Google Translate |
| websearch | Search or URL | Search / Open, Copy link |

## Python helper

The bundled `extensions/lib/flint_extension.py` is a standard-library-only helper for
Python extensions. Python extensions require `python3` to be installed. Subclass `Extension`,
override the handlers you need, and call `run()`:

```python
from flint_extension import Extension


class MyExtension(Extension):
    def on_init(self, settings):
        self.settings = settings

    def on_query(self, query, mode):
        return []

    def on_activate(self, key):
        return "hide"

    def on_shown(self):
        pass


MyExtension().run()
```

Use `self.changed()` to announce background state changes and `self.copy(text,
sensitive=False)` to copy text. The helper runs query handlers separately from its input
reader, keeps only the newest pending query, and echoes each query's `id` in its results.
