//! `~/.config/warpr/config.toml`. Every field has a default (warpd's), so an empty file works.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::keys::{Stroke, parse_sequence};

/// An RGBA colour, written `#rrggbb` or `#rrggbbaa`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgb(hex: u32) -> Self {
        Self {
            r: (hex >> 16) as u8,
            g: (hex >> 8) as u8,
            b: hex as u8,
            a: 255,
        }
    }

    pub const fn rgba(hex: u32) -> Self {
        Self {
            r: (hex >> 24) as u8,
            g: (hex >> 16) as u8,
            b: (hex >> 8) as u8,
            a: hex as u8,
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let hex = text
            .strip_prefix('#')
            .ok_or_else(|| format!("colour \"{text}\" must start with #"))?;
        let value = u32::from_str_radix(hex, 16).map_err(|_| format!("bad colour \"{text}\""))?;
        match hex.len() {
            6 => Ok(Self::rgb(value)),
            8 => Ok(Self::rgba(value)),
            _ => Err(format!("colour \"{text}\" must be #rrggbb or #rrggbbaa")),
        }
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Color::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let text = if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        };
        s.serialize_str(&text)
    }
}

/// A background and the text drawn on it, as in yavcpdf's `hint_key1`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Pair {
    pub background: Color,
    pub text: Color,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub normal: Normal,
    pub scroll: Scroll,
    pub cursor: Cursor,
    pub hints: Hints,
    pub grid: Grid,
    pub screenshot: Screenshot,
    pub pick: Pick,
    pub keys: Keys,
}

/// Pointer movement in normal mode, in logical pixels.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Normal {
    /// Speed when a direction key is first pressed (px/s).
    pub speed: f64,
    pub max_speed: f64,
    /// px/s².
    pub acceleration: f64,
    /// Acceleration while the accelerator key is held.
    pub accelerator_acceleration: f64,
    /// Speed while the decelerator key is held.
    pub decelerator_speed: f64,
}

impl Default for Normal {
    fn default() -> Self {
        Self {
            speed: 220.0,
            max_speed: 1600.0,
            acceleration: 700.0,
            accelerator_acceleration: 2900.0,
            decelerator_speed: 50.0,
        }
    }
}

/// Scrolling, in scroll units (about a pixel each).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scroll {
    pub speed: f64,
    pub max_speed: f64,
    pub acceleration: f64,
    /// Applied after the key is released (negative).
    pub deceleration: f64,
}

impl Default for Scroll {
    fn default() -> Self {
        Self {
            speed: 300.0,
            max_speed: 9000.0,
            acceleration: 1600.0,
            deceleration: -3400.0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cursor {
    /// Side of the cursor square, in logical pixels.
    pub size: f32,
    pub color: Color,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            size: 7.0,
            color: Color::rgb(0xff4500),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hints {
    /// Characters hints are made from; the screen gets `len²` hints.
    pub alphabet: String,
    /// A fontconfig pattern (`monospace`, `Noto Sans Mono:bold`) or a path to a font file.
    pub font: String,
    /// Text height in logical pixels.
    pub font_size: f32,
    /// Corner rounding of a hint, in logical pixels; 0 is square.
    pub border_radius: f32,
    /// Colours of a hint's first remaining character.
    pub key1: Pair,
    /// Colours of the rest.
    pub key2: Pair,
}

impl Default for Hints {
    fn default() -> Self {
        Self {
            alphabet: "abcdefghijklmnopqrstuvwxyz".into(),
            font: "monospace".into(),
            font_size: 20.0,
            border_radius: 0.0,
            key1: Pair {
                background: Color::rgb(0x1c1c1e),
                text: Color::rgb(0xa1aba7),
            },
            key2: Pair {
                background: Color::rgb(0x1c1c1e),
                text: Color::rgb(0xa1aba7),
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Grid {
    pub rows: u32,
    pub cols: u32,
    pub line_width: f32,
    pub color: Color,
    pub border_width: f32,
    pub border_color: Color,
}

impl Default for Grid {
    fn default() -> Self {
        Self {
            rows: 2,
            cols: 2,
            line_width: 4.0,
            color: Color::rgb(0x1c1c1e),
            border_width: 0.0,
            border_color: Color::rgb(0xffffff),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Screenshot {
    /// Fill of the selected area.
    pub selection: Color,
    /// Outline and corner markers.
    pub accent: Color,
    /// Where the picture goes: a strftime pattern, `~` allowed.
    pub file: String,
    /// Empty: warpr takes the picture itself. Otherwise run through `sh -c`; `{geometry}` and
    /// `{file}` are replaced, already quoted.
    pub command: String,
    /// Send a notification with notify-send when done.
    pub notify: bool,
}

impl Default for Screenshot {
    fn default() -> Self {
        Self {
            selection: Color::rgba(0x83a59840),
            accent: Color::rgb(0x83a598),
            file: "~/Screenshots/%Y-%m-%d-%H%M%S-screenshot.png".into(),
            command: String::new(),
            notify: true,
        }
    }
}

/// How `--pick` writes a colour.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ColorFormat {
    /// `#rrggbb`
    Hex,
    /// `rgb(r, g, b)`
    Rgb,
    /// `hsl(h, s%, l%)`
    Hsl,
}

/// The colour picker.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pick {
    pub format: ColorFormat,
    /// Send a notification with notify-send when the colour is copied.
    pub notify: bool,
    /// How long a movement key is held before the pointer starts to glide, in milliseconds.
    pub hold_delay: u32,
    /// Source pixels across the lens; odd, so one is in the middle.
    pub lens_pixels: u32,
    /// Logical pixels each source pixel takes in the lens.
    pub lens_zoom: f32,
    /// Outline of the lens and its centre.
    pub accent: Color,
}

impl Default for Pick {
    fn default() -> Self {
        Self {
            format: ColorFormat::Hex,
            notify: true,
            hold_delay: 100,
            lens_pixels: 15,
            lens_zoom: 8.0,
            accent: Color::rgb(0x83a598),
        }
    }
}

/// Key bindings, each a list of sequences in yavcpdf notation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keys {
    pub exit: Vec<String>,
    pub left: Vec<String>,
    pub down: Vec<String>,
    pub up: Vec<String>,
    pub right: Vec<String>,
    pub top: Vec<String>,
    pub middle: Vec<String>,
    pub bottom: Vec<String>,
    /// Jump to the centre of the output.
    pub center: Vec<String>,
    pub start: Vec<String>,
    pub end: Vec<String>,
    pub accelerator: Vec<String>,
    pub decelerator: Vec<String>,
    pub scroll_down: Vec<String>,
    pub scroll_up: Vec<String>,
    /// Left, middle and right click, in that order.
    pub buttons: Vec<String>,
    /// Click and exit: left, middle, right.
    pub oneshot_buttons: Vec<String>,
    pub drag: Vec<String>,
    /// Toggle hover: the windows below see the pointer as it moves.
    pub hover: Vec<String>,
    pub print: Vec<String>,
    /// Enter hint mode from normal mode.
    pub hint: Vec<String>,
    /// Enter grid mode from normal mode.
    pub grid: Vec<String>,
    /// Also enters hint mode (warpd's `hint_activation_key`).
    pub hint_activation: Vec<String>,
    /// Returns to normal mode from hint or grid mode (warpd's `activation_key`).
    pub activation: Vec<String>,
    pub hint_exit: Vec<String>,
    pub hint_undo: Vec<String>,
    /// One key per grid cell, left to right then top to bottom.
    pub grid_keys: Vec<String>,
    pub grid_exit: Vec<String>,
    pub grid_up: Vec<String>,
    pub grid_down: Vec<String>,
    pub grid_left: Vec<String>,
    pub grid_right: Vec<String>,
    pub grid_cut_up: Vec<String>,
    pub grid_cut_down: Vec<String>,
    pub grid_cut_left: Vec<String>,
    pub grid_cut_right: Vec<String>,
    /// Screenshot mode: take the picture of the traced rectangle.
    pub screenshot_capture: Vec<String>,
    /// Screenshot mode: jump to the other corner.
    pub screenshot_swap: Vec<String>,
    /// Screenshot mode: move the corner half the output's height; holding the key repeats it.
    pub half_page_down: Vec<String>,
    pub half_page_up: Vec<String>,
    /// Pick mode: copy the colour under the pointer.
    pub pick_copy: Vec<String>,
}

fn keys(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            exit: keys(&["<esc>"]),
            left: keys(&["h"]),
            down: keys(&["j"]),
            up: keys(&["k"]),
            right: keys(&["l"]),
            top: keys(&["H"]),
            middle: keys(&["M"]),
            bottom: keys(&["L"]),
            center: keys(&["C"]),
            start: keys(&["0"]),
            end: keys(&["$"]),
            accelerator: keys(&["a"]),
            decelerator: keys(&["d"]),
            scroll_down: keys(&["e"]),
            scroll_up: keys(&["r"]),
            buttons: keys(&["m", ",", "."]),
            oneshot_buttons: keys(&["n", "-", "/"]),
            drag: keys(&["v"]),
            hover: keys(&["o"]),
            print: keys(&["p"]),
            hint: keys(&["x"]),
            grid: keys(&["g"]),
            hint_activation: keys(&["<A-x>"]),
            activation: keys(&["<A-c>"]),
            hint_exit: keys(&["<esc>"]),
            hint_undo: keys(&["<bs>"]),
            grid_keys: keys(&["u", "i", "j", "k"]),
            grid_exit: keys(&["c"]),
            grid_up: keys(&["w"]),
            grid_down: keys(&["s"]),
            grid_left: keys(&["a"]),
            grid_right: keys(&["d"]),
            grid_cut_up: keys(&["W"]),
            grid_cut_down: keys(&["S"]),
            grid_cut_left: keys(&["A"]),
            grid_cut_right: keys(&["D"]),
            screenshot_capture: keys(&["y", "Y"]),
            screenshot_swap: keys(&["o"]),
            half_page_down: keys(&["<C-d>"]),
            half_page_up: keys(&["<C-u>"]),
            pick_copy: keys(&["y", "Y"]),
        }
    }
}

/// Parses every sequence of a binding list, naming the option in errors.
pub fn parse_list(name: &str, list: &[String]) -> Result<Vec<Vec<Stroke>>> {
    list.iter()
        .map(|s| parse_sequence(s).map_err(|e| anyhow::anyhow!("keys.{name}: {e}")))
        .collect()
}

impl Config {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
            });
        base.join("warpr/config.toml")
    }

    /// Reads `path`; a missing default file gives the defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let (path, explicit) = match path {
            Some(p) => (p.to_owned(), true),
            None => (Self::default_path(), false),
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let config = Self::from_str(&text).with_context(|| format!("in {}", path.display()))?;
        Ok(config)
    }

    pub fn from_str(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let chars: Vec<char> = self.hints.alphabet.chars().collect();
        if chars.len() < 2 {
            bail!("hints.alphabet needs at least 2 characters");
        }
        if (1..chars.len()).any(|i| chars[..i].contains(&chars[i])) {
            bail!("hints.alphabet has a repeated character");
        }
        if self.grid.rows == 0 || self.grid.cols == 0 {
            bail!("grid.rows and grid.cols must be at least 1");
        }
        let cells = self
            .grid
            .rows
            .checked_mul(self.grid.cols)
            .context("grid.rows × grid.cols is too large")? as usize;
        if self.keys.grid_keys.len() != cells {
            bail!(
                "keys.grid_keys needs {cells} entries (grid.rows × grid.cols), has {}",
                self.keys.grid_keys.len()
            );
        }
        if self.keys.buttons.len() > 3 || self.keys.oneshot_buttons.len() > 3 {
            bail!(
                "keys.buttons and keys.oneshot_buttons take at most 3 entries (left, middle, right)"
            );
        }
        let motion = [
            ("normal.speed", self.normal.speed),
            ("normal.max_speed", self.normal.max_speed),
            ("normal.acceleration", self.normal.acceleration),
            (
                "normal.accelerator_acceleration",
                self.normal.accelerator_acceleration,
            ),
            ("normal.decelerator_speed", self.normal.decelerator_speed),
            ("scroll.speed", self.scroll.speed),
            ("scroll.max_speed", self.scroll.max_speed),
            ("scroll.acceleration", self.scroll.acceleration),
            ("scroll.deceleration", self.scroll.deceleration),
        ];
        if let Some((name, _)) = motion.iter().find(|(_, v)| !v.is_finite()) {
            bail!("{name} must be a finite number");
        }
        // Sizes in logical pixels; the upper bounds keep glyph and stroke buffers reasonable.
        let sizes = [
            ("hints.font_size", self.hints.font_size, true, 512.0),
            ("cursor.size", self.cursor.size, true, 512.0),
            (
                "hints.border_radius",
                self.hints.border_radius,
                false,
                512.0,
            ),
            ("grid.line_width", self.grid.line_width, false, 256.0),
            ("grid.border_width", self.grid.border_width, false, 256.0),
        ];
        for (name, value, positive, max) in sizes {
            let low_ok = if positive { value > 0.0 } else { value >= 0.0 };
            if !(low_ok && value <= max) {
                let low = if positive { "above 0" } else { "at least 0" };
                bail!("{name} must be {low} and at most {max}, is {value}");
            }
        }
        let bad_strftime = chrono::format::StrftimeItems::new(&self.screenshot.file)
            .any(|item| matches!(item, chrono::format::Item::Error));
        if bad_strftime {
            bail!("screenshot.file is not a valid strftime pattern (write a literal % as %%)");
        }
        if self.pick.hold_delay > 10_000 {
            bail!("pick.hold_delay must be at most 10000 milliseconds");
        }
        if !(3..=63).contains(&self.pick.lens_pixels) || self.pick.lens_pixels.is_multiple_of(2) {
            bail!(
                "pick.lens_pixels must be an odd number from 3 to 63, is {}",
                self.pick.lens_pixels
            );
        }
        if !(1.0..=64.0).contains(&self.pick.lens_zoom) {
            bail!(
                "pick.lens_zoom must be from 1 to 64, is {}",
                self.pick.lens_zoom
            );
        }
        Ok(())
    }
}

/// Expands a leading `~/`.
pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unusable_numbers() {
        assert!(Config::from_str("[hints]\nfont_size = nan").is_err());
        assert!(Config::from_str("[hints]\nfont_size = 100000.0").is_err());
        assert!(Config::from_str("[grid]\nline_width = -1.0").is_err());
        assert!(Config::from_str("[normal]\nspeed = inf").is_err());
        assert!(Config::from_str("[grid]\nrows = 65536\ncols = 65536").is_err());
        assert!(Config::from_str("[scroll]\ndeceleration = -18000").is_ok());
    }

    #[test]
    fn rejects_bad_strftime() {
        assert!(Config::from_str("[screenshot]\nfile = \"~/shot-100%.png\"").is_err());
        assert!(Config::from_str("[screenshot]\nfile = \"~/shot-100%%-%F.png\"").is_ok());
    }

    #[test]
    fn pick_options() {
        assert!(Config::from_str("[pick]\nformat = \"hsl\"\nlens_pixels = 9").is_ok());
        for bad in [
            "format = \"cmyk\"",
            "lens_pixels = 14",
            "lens_pixels = 1",
            "lens_pixels = 65",
            "lens_zoom = 0.5",
            "lens_zoom = nan",
            "hold_delay = 20000",
            "hold_delay = -1",
        ] {
            assert!(
                Config::from_str(&format!("[pick]\n{bad}")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn empty_is_default() {
        let c = Config::from_str("").unwrap();
        assert_eq!(c.cursor.size, 7.0);
        assert_eq!(c.keys.grid_keys.len(), 4);
    }

    #[test]
    fn colours() {
        assert_eq!(
            Color::parse("#9cd365").unwrap(),
            Color {
                r: 0x9c,
                g: 0xd3,
                b: 0x65,
                a: 255
            }
        );
        assert_eq!(Color::parse("#9cd365aa").unwrap().a, 0xaa);
        assert!(Color::parse("9cd365").is_err());
        assert!(Color::parse("#9cd").is_err());
    }

    #[test]
    fn hint_pairs_like_yavcpdf() {
        let c = Config::from_str(
            "[hints]\nkey1 = { background = \"#83a598\", text = \"#242424\" }\nkey2 = { background = \"#fabd2f\", text = \"#242424\" }",
        )
        .unwrap();
        assert_eq!(c.hints.key2.background, Color::rgb(0xfabd2f));
    }

    #[test]
    fn rejects_typos_and_bad_grids() {
        assert!(Config::from_str("[cursor]\nsise = 3").is_err());
        assert!(Config::from_str("[keys]\ngrid_keys = [\"a\"]").is_err());
        assert!(Config::from_str("[hints]\nalphabet = \"aa\"").is_err());
    }

    #[test]
    fn defaults_round_trip() {
        let text = toml::to_string(&Config::default()).unwrap();
        Config::from_str(&text).unwrap();
    }

    #[test]
    fn example_config_parses() {
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"))
                .unwrap();
        let c = Config::from_str(&text).unwrap();
        for (name, list) in [
            ("exit", &c.keys.exit),
            ("grid_keys", &c.keys.grid_keys),
            ("buttons", &c.keys.buttons),
        ] {
            parse_list(name, list).unwrap();
        }
    }
}
