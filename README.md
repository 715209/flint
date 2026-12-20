# flint

Fast, keyboard-driven launcher for Wayland: find something, pick an action, run it.

![flint searching for "g", with GIMP selected and the Open action next to it](docs/banner.png)

## Install on NixOS

Try it without installing (start the daemon, then toggle it from another terminal):

```sh
nix run github:715209/flint -- daemon
nix run github:715209/flint -- toggle
```

CI pushes x86_64 builds to a public [Cachix](https://flint.cachix.org) cache. To download them
instead of compiling, add it to your NixOS configuration. It only helps when flint is built
against the same nixpkgs as CI, so drop `inputs.nixpkgs.follows` below if you want cache hits.

```nix
nix.settings = {
  extra-substituters = [ "https://flint.cachix.org" ];
  extra-trusted-public-keys = [ "flint.cachix.org-1:C4erf2ijy2n04iiqD4N+qJrrRhJ8KHduSq71Vb4kAgU=" ];
};
```

### Home Manager

Add the flake as an input and import the module:

```nix
{
  inputs.flint = {
    url = "github:715209/flint";
    inputs.nixpkgs.follows = "nixpkgs";
  };
}
```

```nix
{ inputs, ... }:
{
  imports = [ inputs.flint.homeManagerModules.default ];

  programs.flint = {
    enable = true;
    # Written to ~/.config/flint/config.toml; see config.example.toml.
    settings = {
      theme = "auto";
      accent = "#7fc8ff";
      terminal = "alacritty -e";
    };
  };
}
```

This installs `flint` and starts `flint daemon` as the systemd user service
`flint.service` with the graphical session. Without Home Manager, add
`inputs.flint.packages.${pkgs.stdenv.hostPlatform.system}.default` to your packages and start
`flint daemon` from your compositor.

## Install on other distributions

### Prebuilt binaries

Each [release](https://github.com/715209/flint/releases) has a tarball for x86_64 and aarch64
Linux (built on Ubuntu 24.04, so it needs glibc 2.39 or newer). It unpacks into `bin/` and
`share/`, so it can go straight into `~/.local`:

```sh
mkdir -p ~/.local
tar -xzf flint-v*-x86_64-unknown-linux-gnu.tar.gz --strip-components=1 -C ~/.local
```

At runtime flint draws with Vulkan, or OpenGL ES when Vulkan is missing, so your GPU's
Vulkan or Mesa driver has to be installed. Pasting into windows needs
[`wtype`](https://github.com/atx/wtype).

### Build from source

You need a recent stable Rust (distribution packages are often too old; use
[rustup](https://rustup.rs)), a C toolchain, `pkg-config`, and the Wayland and xkbcommon
libraries:

```sh
sudo apt install build-essential pkg-config libwayland-dev libxkbcommon-dev    # Debian, Ubuntu
sudo dnf install gcc pkgconf-pkg-config wayland-devel libxkbcommon-devel       # Fedora
sudo pacman -S --needed base-devel wayland libxkbcommon                        # Arch
```

The runtime needs are the same as above. Build, then install the binaries to `~/.local/bin` and the bundled extensions next to them in
`~/.local/share/flint` (flint looks for them in `../share/flint/extensions` relative to its
own binary):

```sh
git clone https://github.com/715209/flint
cd flint
cargo build --release --workspace
install -Dm755 -t ~/.local/bin target/release/flint target/release/flint-ext-{bluetooth,emoji,gifs,media,speedtest,translate,websearch}
mkdir -p ~/.local/share/flint
cp -R extensions ~/.local/share/flint/
```

### Start with your session

Start the daemon from your compositor's autostart or as a systemd
user service in `~/.config/systemd/user/flint.service`:

```ini
[Unit]
Description=flint launcher
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=%h/.local/bin/flint daemon
Restart=on-failure

[Install]
WantedBy=graphical-session.target
```

```sh
systemctl --user enable --now flint
```

The configuration lives in `~/.config/flint/config.toml`; see
[config.example.toml](config.example.toml).

## niri

```kdl
binds {
    Mod+D { spawn "flint" "toggle"; }
    Mod+S { spawn "flint" "screenshot" "region"; }
    Print { spawn "flint" "screenshot" "screen"; }
}
```

flint asks niri to blur what is behind its panels (`blur` in the config). niri blurs the
wallpaper by default; this rule makes it blur the windows under the launcher instead:

```kdl
layer-rule {
    match namespace="^flint$"
    background-effect { xray false; }
}
```

The strength of the blur is set in niri's own `blur` block.

## Usage

`flint daemon` is the resident process; `flint toggle`, `flint show [mode]`, `flint hide` and
`flint quit` control it over a Unix socket at `$XDG_RUNTIME_DIR/flint.sock`. A mode name opens
the launcher directly in that provider's mode.

The launcher shows two tiles: what you picked and what Enter does with it. Typing fills the
focused tile.

| Key | Does |
| --- | --- |
| Enter | Runs the action on the selection |
| Tab / Shift+Tab | Moves to the action tile to pick another action / back |
| Down | Shows the list under the tiles, then moves through it |
| Right | Steps into the selected row when it is marked with `›`: a folder's contents, a Bluetooth device's actions, a media player's controls |
| Left | Steps back out, with what was typed and selected before |
| Escape | Closes the list, then leaves the action tile, then steps back out, then hides the launcher |

Right and Left are still the text cursor's keys. Right steps in only when the cursor is at
the end of what is typed (or nothing is typed) and the selected row has a `›`; Left steps
back only when the cursor is at the start. Anywhere else, with Shift or Ctrl held, or while
a key is held down and repeating, they move the cursor as usual, so a held arrow stops at the
end of the text instead of stepping on. Inside a row, typing filters what it lists, Right
goes deeper where there is a `›`, and Backspace on an empty filter steps back like Left. In
a grid the arrows move between cells.

Modes such as clipboard history and GIFs open with their list showing.

An action that ends in "…" needs one more thing, such as the workspace to move a window to.
Enter or Tab on it opens a third tile with the choices listed below; type to filter, Enter runs
the action, and Escape goes back to the action.

What a result can do besides Enter:

- **Apps** list the actions their desktop file declares, such as Firefox's **New Window** and
  **New Private Window**. An app that takes files also has **Open File…**: pick the file from
  the file index, the ones you opened lately first.
- **Windows** have **Focus**, **Close**, **Move to Workspace…**, **Move to Monitor…**,
  **Toggle Fullscreen**, **Toggle Maximized**, **Toggle Floating** and **Screenshot**.
- **Files** have **Open With…**: the apps that declare the file's type come first, and any
  other app that takes files is reachable by typing its name.

### Typed text

Whatever you type in the main search is also offered as a **Text** row, always the last one,
so it never pushes a match down and is the only row when nothing matches. With the list
open, Up from the first row reaches it. Enter searches the web for it. Tab shows its other
actions: **Copy**, **Search with…** (pick the engine), **Search GIFs**, and
**Translate to…** (pick the language). Enter runs the action you picked last time.
Extensions add their own actions to this row; see
[docs/extensions.md](docs/extensions.md).

### Pick from stdin (dmenu)

Replace `dmenu` or `fuzzel --dmenu` in a script with `flint dmenu [-p TEXT]`.
It reads one choice per line, waits for Enter, then prints the selected line
and exits with status 0. If no rows match, Enter prints what you typed instead.
Escape or closing the launcher exits with status 1 and prints nothing. Opening
a new dmenu request cancels the previous one. `--prompt` is an alias for `-p`;
`-i`, `-l N`, and `--dmenu` are accepted for compatibility but ignored.

For example, run this script from a niri binding to pick an output:

```sh
#!/bin/sh
niri msg --json outputs | jq -r 'keys[]' | flint dmenu -p 'Pick an output'
```

### Screenshots

Type `shot` in the launcher, or run `flint screenshot region|window|screen`.

- `region` freezes the focused output and lets you drag an area. Enter copies it to the
  clipboard, `S` saves it, Escape cancels. Drag inside the selection to move it, or a corner
  to resize it.
- `screen` copies the focused output to the clipboard and saves it.
- `window` asks the compositor to capture the focused window (niri only for now), so the
  file goes to niri's `screenshot-path`.

Files are saved as PNG in `screenshot_dir`. Capture uses `wlr-screencopy`.

### What flint learns

Flint orders results by what you ran before, and forgets slowly: a use counts half after
a week.

- With nothing typed, the apps you launch most come first. Jumping to a window counts as
  use of its app.
- What you picked for a typed text wins for that text next time: pick Steam for `st` and
  `s` or `st` leads with Steam.
- Extension results you run often move up, in the main search and inside their mode.
- Enter runs the action you picked last time for that result. Pick another one from the
  action list to change it. Only actions that close the launcher are remembered, so a
  toggle or a removal never becomes what Enter does.
- The target you picked leads the list next time: the app for **Open With…**, per file
  extension, the language for **Translate to…**, the engine for **Search with…**.

Clipboard entries, calculator results and dmenu lines are never recorded. The rest is kept
in `~/.local/state/flint` (`history.json`, `usage.json`, `picks.json`, `actions.json`,
`targets.json`, `files.json`), readable by you only; it includes the beginnings of what you typed and the
web addresses you opened. Delete the files to start over.

### Clipboard history

Type `clipboard` in the launcher and open **Clipboard history**, or run `flint show clipboard`
to open the clipboard mode directly.

- Watches the Wayland clipboard via `ext-data-control-v1` (falling back to
  `zwlr_data_control_manager_v1`) and records recent text, links, hex colors, and PNG images.
- Entries tagged with `x-kde-passwordManagerHint` (password managers and sensitive copies) are
  skipped and never stored.
- Press Enter on an entry to copy it back to the clipboard.
- Press Delete on an entry to remove it.
- **Paste into Window** puts the entry into the window under the launcher: text is typed,
  an image is pasted with Ctrl+V. It needs `wtype` (the Nix package brings its own) and a
  compositor with the virtual keyboard protocol.
- **Pin** keeps an entry at the top of the list and out of the `max_entries` roll-over;
  **Unpin** lets it go again.
- Stored under `$XDG_DATA_HOME/flint/clipboard/` (mode `0700`, files `0600`). Configure
  `[clipboard]` (`enabled`, `max_entries`) in `config.toml`.

### Files

Type `files` in the launcher and open **Files**, or run `flint show files`. The mode searches
file and folder names, and the folders on the way: `taxes summary` finds
`~/taxes/2025/summary.pdf`. Before you type it lists what you opened lately.

- The main search also shows up to three files, for a query of three or more characters whose
  words each start a word of the name.
- A query starting with `/` or `~/` browses that folder instead, in the main search as well;
  what follows the last slash filters it. Right on a folder, or its **Browse** action,
  steps into it; Left steps back out.
- Enter opens with the default application. The other actions are **Open With…**,
  **Show in Folder** and **Copy Path**.
- The folders in `roots` are indexed in memory at startup and again when the launcher is shown
  and the index is over a minute old. Hidden and git-ignored entries are skipped, as are the
  names in `exclude`. Configure `[files]` (`enabled`, `roots`, `exclude`) in `config.toml`.

### Calculator

Type a math expression, percentage, base conversion, or unit conversion directly in the main
search (e.g. `1920*1.5+84`, `5 ft to cm`, `0xff to decimal`, `20% of 150`). The answer appears
pinned at the top; press Enter to copy the plain result to the clipboard, or pick **Copy expression = result**
to copy both (`2*600 = 1200`).

## Configuration

flint reads `~/.config/flint/config.toml` each time it is shown. See
[`config.example.toml`](config.example.toml) for the options and their defaults.

## Extensions

See the [extension guide](docs/extensions.md) for the manifest, JSON-lines protocol, and
Python helper.

### Media

Media controls Spotify and other MPRIS players directly over the D-Bus session bus.
Search for actions such as `pause spotify` or `skip`, or run `flint show media` to see
the current track, control playback and shuffle, or switch players. Besides its own
Enter action, every control row also lists the player's other actions (Play or Pause,
Next, Previous, Shuffle when the player supports it, and Stop), and a **Switch to** row
can send Play/Pause, Next, Previous, or Stop to that player without switching. **Focus Player Window**
jumps to the player's window when it has one. Media
has no extension-specific settings.

### Translate

Type `tr <text>` in main search, or use `tr:<language-code> <text>` to pick a target
for one query (for example, `tr:de good morning`). Open Translate mode with
`flint show translate` to translate without a prefix. Only those translation queries
are sent to Google Translate. Press Enter on a translation to copy it and close flint.
Its other action, **Open in Google Translate**, opens the same text in the browser.
**Swap Languages** turns the query around: the translation becomes the text, translated
back into the language the original was detected as.
Any typed text can also be translated without the prefix: Tab on its Text row, choose
**Translate to…** and pick the language.

```toml
[extensions.translate]
target = "en"
alt_target = "nl" # Used when the detected source is already the target.
```

### GIFs

Type `gif <query>` to search KLIPY without making a request from the main search, then
press Enter to open the animated grid. Run `flint show gifs` to browse trending GIFs.
Enter copies a share link; Shift+Enter copies the GIF file. A GIF's third action,
**Open in browser**, opens the share link with `xdg-open`. **Search GIFs** on the Text
row opens the grid for whatever you typed.

Get an API key at [partner.klipy.com](https://partner.klipy.com), then configure:

The recommended option is to store the key in a private file. Flint reads
`~/.config/flint/klipy-api-key` by default:

```sh
mkdir -p ~/.config/flint
install -m600 /dev/stdin ~/.config/flint/klipy-api-key
```

Home Manager settings are world-readable in the Nix store, so avoid putting a secret in
`programs.flint.settings`. For sops-nix or agenix, point `api_key_file` at the secret path.
An inline `api_key` remains available as an alternative outside world-readable configuration.

```toml
[extensions.gifs]
# api_key_file = "/run/secrets/klipy" # sops-nix or agenix
# api_key = "your-klipy-api-key"      # inline alternative
content_filter = "medium" # off, low, medium, or high
# locale = "US"           # ISO 3166 alpha-2
# per_page = 24           # clamped to 8–50
```

`base_url` defaults to `https://api.klipy.com` and is mainly useful for local testing.
KLIPY test keys are limited to 100 requests per hour.

### Web search

Type a prefix and some text, such as `g flint launcher` or `gh wayland`. The built-in
prefixes are `g` (Google), `ddg` (DuckDuckGo), `gh` (GitHub), `yt` (YouTube),
`w` (Wikipedia), `nix` (NixOS packages), `nixopt` (NixOS options), `hm` (Home Manager
options), `crates` (crates.io), and `rs` (docs.rs). URLs and domains such as `example.com`
get an Open row. Enter opens the row with `xdg-open`; **Copy link** copies its URL instead.
**Open in Private Window** opens it in a private window of your default browser (Firefox,
Chromium and their relatives are recognised). For another browser, set
`private_command = ["my-browser", "--private"]`; the URL is added at the end.

Anything else is searched from its Text row: **Search the web** uses the default engine and
**Search with…** lets you pick one.

Add or override prefixes with HTTP(S) URL templates containing `{query}`, and set
the default prefix used by **Search the web** (defaults to `g`):

```toml
[extensions.websearch]
default = "ddg"
engines = { mdn = "https://developer.mozilla.org/en-US/search?q={query}" }
```

### Emoji and symbols

Open **Emoji** from the launcher or run `flint show emoji`. Filter by name or
shortcode (for example, `grin face` or `tada`), or use `:fire` in the main search.
The picker also matches typed symbols like `±`. Press Enter to copy the selected
character. **Copy name** and **Copy code point** copy its name (`fire`) or its code
points (`U+1F525`) instead. **Type into Window** types the character into the window
under the launcher (needs `wtype`, as for the clipboard). The picker works offline and has no extension settings.

### Bluetooth

Open Bluetooth mode with `flint show bluetooth` or by selecting **Bluetooth** in
main search. Toggle the adapter's power, or connect and disconnect paired devices.
You can also search for a paired device by name directly from main search. Connected
devices show their battery level when BlueZ reports it.

Each device also has a **Forget device** action that removes its pairing. It has no
shortcut, and it only runs when you choose it a second time within 10 seconds: the
first time, the row asks you to choose Forget again.

**Scan for New Devices** on the power row looks for devices in pairing mode for 30 seconds and
lists them as new devices; Enter on one pairs it, trusts it and connects.

Requires BlueZ on the system bus. There are no `[extensions.bluetooth]` settings.

### Speed test

Type `speed` and press Enter, or open the mode with `flint show speedtest`. It measures
against Cloudflare's speed endpoints and fills in ping, download and upload as it goes.
**Copy Results** copies the summary, **Run Again** measures again. It needs no account or
binary beyond the bundled extension, and has no settings.

### Power

Search for `lock`, `sleep`, `log out`, `restart`, `power off`, or
`reboot to firmware`. Log out, reboot, shutdown, and reboot to firmware require a
second Enter to confirm. Power runs no background process and has no settings.

## Development

```sh
nix develop
cargo run -- daemon
```

## Made with AI

Most of the code in this repository was written by an AI coding agent
([Devin](https://devin.ai)). I directed the design, tested every change on my own desktop and
reviewed what went in, but expect the code to read that way.

## Credits

Inspired by [Quicksilver](https://qsapp.com), which started the find-something, pick-an-action
idea on the Mac, and [Tuna](https://tunaformac.com), which brought it to today's macOS.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. The bundled Inter fonts are under the SIL Open
Font License; see [assets/fonts/LICENSE.txt](assets/fonts/LICENSE.txt).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in this work, as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
