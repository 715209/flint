# flint
Fast Spotlight-style application launcher for Wayland, written in Rust

## Install on NixOS

Try it without installing (start the daemon, then toggle it from another terminal):

```sh
nix run github:715209/flint -- daemon
nix run github:715209/flint -- toggle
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
      theme = "dark";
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

### niri

```kdl
binds {
    Mod+D { spawn "flint" "toggle"; }
    Mod+S { spawn "flint" "screenshot" "region"; }
    Print { spawn "flint" "screenshot" "screen"; }
}
```

## Usage

`flint daemon` is the resident process; `flint toggle`, `flint show [mode]`, `flint hide` and
`flint quit` control it over a Unix socket at `$XDG_RUNTIME_DIR/flint.sock`. A mode name opens
the launcher directly in that provider's mode.

### Screenshots

Type `shot` in the launcher, or run `flint screenshot region|window|screen`.

- `region` freezes the focused output and lets you drag an area. Enter copies it to the
  clipboard, `S` saves it, Escape cancels. Drag inside the selection to move it, or a corner
  to resize it.
- `screen` copies the focused output to the clipboard and saves it.
- `window` asks the compositor to capture the focused window (niri only for now), so the
  file goes to niri's `screenshot-path`.

Files are saved as PNG in `screenshot_dir`. Capture uses `wlr-screencopy`.

## Configuration

flint reads `~/.config/flint/config.toml` each time it is shown. See
[`config.example.toml`](config.example.toml) for the options and their defaults.

## Extensions

See the [extension guide](docs/extensions.md) for the manifest, JSON-lines protocol, and
Python helper.

### Translate

Type `tr <text>` in main search, or use `tr:<language-code> <text>` to pick a target
for one query (for example, `tr:de good morning`). Open Translate mode with
`flint show translate` to translate without a prefix. Only those translation queries
are sent to Google Translate. Press Enter on a translation to copy it and close flint.

```toml
[extensions.translate]
target = "en"
alt_target = "nl" # Used when the detected source is already the target.
```

## Development

```sh
nix develop
cargo run -- daemon
```
