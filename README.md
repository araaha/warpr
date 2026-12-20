# warpr

Keyboard pointer control for wlroots Wayland compositors (labwc, sway, river, Hyprland and
others), in the manner of [warpd](https://github.com/rvaiya/warpd). It also traces a rectangle
from the pointer and takes a screenshot of it.

warpr needs a compositor with `wlr-layer-shell` and `wlr-virtual-pointer`.

## Install

Arch Linux, from the AUR:

```sh
paru -S warpr-bin   # prebuilt binary
paru -S warpr       # built from source
```

Prebuilt binaries for x86_64 and aarch64 are on the
[releases page](https://github.com/araaha/warpr/releases). They need `libxkbcommon`.

From source (Rust 1.89 or newer, and the `libxkbcommon` development files):

```sh
cargo install --locked --git https://github.com/araaha/warpr
```

Screenshot mode runs `grim` by default and announces the picture with `notify-send`.

## Usage

Bind the modes to keys in your compositor, for example in labwc's `rc.xml`:

```xml
<keybind key="W-x"><action name="Execute"><command>warpr --hint</command></action></keybind>
<keybind key="W-c"><action name="Execute"><command>warpr --normal</command></action></keybind>
```

| Option | |
|---|---|
| `--normal` | Move the pointer with the movement keys (the default). |
| `--hint` | Jump to a hint, then continue in normal mode. |
| `--grid` | Narrow a grid down to the target, then continue in normal mode. |
| `--screenshot` | Trace a rectangle from the pointer and screenshot it. |
| `--oneshot` | Print the point (`x y`), or the geometry (`x,y wxh`) with `--screenshot`, instead of clicking or taking the picture. |
| `-c, --config FILE` | Config file (default `$XDG_CONFIG_HOME/warpr/config.toml`). |
| `--dump-config` | Print the full default config. |
| `--check-config` | Check the config file. |
| `--completions SHELL` | Print a completion script for bash, zsh, fish, elvish or powershell. |

Default keys in normal mode: `h j k l` move (hold `a` to speed up, `d` to slow down), `m , .`
click buttons 1–3, `C` centres the pointer, `n - /` click and exit, `v` drags, `o` toggles hover (apps see the pointer as it moves), `e r` scroll, `x` hints, `g` grid, `p`
prints the position, `Esc` exits.

In grid mode the grid keys pick a cell, `w a s d` slide the box by half its size and `W A S D`
keep one half of it; holding any of these keys repeats it.

In screenshot mode the movement keys move one corner of the rectangle, `o` jumps to the other
corner (hold it to keep swapping), `Ctrl-d` and `Ctrl-u` move the corner half a screen down or
up, and `y` or `Y` takes the picture.

`--oneshot --screenshot` suits scripts:

```sh
grim -g "$(warpr --screenshot --oneshot)" shot.png
```

## Configuration

Copy [`config.example.toml`](config.example.toml) to `~/.config/warpr/config.toml`, or start
from `warpr --dump-config`. Keys use yavcpdf notation: `K`, `<C-c>`, `<A-x>`, `<space>`, `gg`.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
