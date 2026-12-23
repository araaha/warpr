# warpr

Keyboard pointer control for wlroots Wayland compositors (labwc, sway, river, Hyprland and
others), in the manner of [warpd](https://github.com/rvaiya/warpd). It also traces a rectangle
from the pointer and takes a screenshot of it, and picks colours off a frozen screen.

warpr needs a compositor with `wlr-layer-shell` and `wlr-virtual-pointer`. Screenshots and
`--pick` also need `wlr-screencopy`, and `--pick` needs `wp_viewporter`.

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

Screenshot mode takes the picture itself and announces it with `notify-send`. `--pick` copies
with `wl-copy`, from `wl-clipboard`.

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
| `--pick` | Freeze the screen and copy the colour of a pixel. |
| `--oneshot` | Print the point (`x y`), the geometry (`x,y wxh`) with `--screenshot`, or the colour with `--pick`, instead of clicking, taking the picture or copying. |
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
up, and `y` or `Y` takes the picture. Set `screenshot.command` to have another program take it.

In pick mode the screen is frozen and a lens beside the pointer shows the pixels around it and
the colour of the one in the middle. Tapping a movement key moves exactly one device pixel;
holding it glides, after `pick.hold_delay`. Jumps, hints and grid work as in normal mode, `y` or
`Y` copies the colour and `Esc` leaves without picking.

`--oneshot --screenshot` suits scripts:

```sh
grim -g "$(warpr --screenshot --oneshot)" shot.png
```

## Configuration

Copy [`config.example.toml`](config.example.toml) to `~/.config/warpr/config.toml`, or start
from `warpr --dump-config`. Keys use yavcpdf notation: `K`, `<C-c>`, `<A-x>`, `<space>`, `gg`.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
