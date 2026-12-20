//! Key bindings in yavcpdf notation: `K`, `<C-c>`, `<A-x>`, `<space>`, `zq`.

use smithay_client_toolkit::seat::keyboard::{Keysym, Modifiers};

/// One key press. Printable keys hold their character as typed (`G`, `$`), so shift is only set
/// for named keys and for keys held with control or alt.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Stroke {
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Stroke {
    pub fn plain(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            ctrl: false,
            alt: false,
            shift: false,
        }
    }

    pub fn from_char(c: char) -> Self {
        if c == ' ' {
            Self::plain("space")
        } else {
            Self::plain(&c.to_string())
        }
    }

    /// The stroke for a key event, or `None` for a lone modifier or a key with no name here.
    pub fn from_event(keysym: Keysym, mods: &Modifiers) -> Option<Self> {
        let chord = mods.ctrl || mods.alt;
        if let Some(name) = named_key(keysym) {
            return Some(Self {
                key: name.to_owned(),
                ctrl: mods.ctrl,
                alt: mods.alt,
                shift: mods.shift,
            });
        }
        let mut c = keysym.key_char().filter(|c| !c.is_control())?;
        // Keymaps with one level per key (virtual keyboards) leave shifted letters lowercase.
        if mods.shift && c.is_lowercase() {
            c = c.to_uppercase().next().unwrap_or(c);
        }
        if chord {
            Some(Self {
                key: c.to_lowercase().collect(),
                ctrl: mods.ctrl,
                alt: mods.alt,
                shift: mods.shift,
            })
        } else {
            Some(Self::from_char(c))
        }
    }

    /// The character this stroke types, if it types one.
    pub fn text(&self) -> Option<char> {
        if self.ctrl || self.alt {
            return None;
        }
        if self.key == "space" {
            return Some(' ');
        }
        let mut chars = self.key.chars();
        let c = chars.next()?;
        chars.next().is_none().then_some(c)
    }
}

fn named_key(keysym: Keysym) -> Option<&'static str> {
    Some(match keysym {
        Keysym::Escape => "esc",
        Keysym::Tab | Keysym::ISO_Left_Tab => "tab",
        Keysym::Return | Keysym::KP_Enter => "cr",
        Keysym::BackSpace => "bs",
        Keysym::Delete => "del",
        Keysym::space => "space",
        Keysym::Up => "up",
        Keysym::Down => "down",
        Keysym::Left => "left",
        Keysym::Right => "right",
        Keysym::Prior => "pageup",
        Keysym::Next => "pagedown",
        Keysym::Home => "home",
        Keysym::End => "end",
        Keysym::F1 => "f1",
        Keysym::F2 => "f2",
        Keysym::F3 => "f3",
        Keysym::F4 => "f4",
        Keysym::F5 => "f5",
        Keysym::F6 => "f6",
        Keysym::F7 => "f7",
        Keysym::F8 => "f8",
        Keysym::F9 => "f9",
        Keysym::F10 => "f10",
        Keysym::F11 => "f11",
        Keysym::F12 => "f12",
        _ => return None,
    })
}

/// The canonical name for a key inside `<...>`.
fn canonical_key(name: &str) -> Option<String> {
    if name.chars().count() == 1 {
        return Some(name.to_owned());
    }
    let lower = name.to_lowercase();
    let named = match lower.as_str() {
        "esc" | "escape" => "esc",
        "cr" | "enter" | "return" => "cr",
        "bs" | "backspace" => "bs",
        "del" | "delete" => "del",
        "lt" => "<",
        "gt" => ">",
        "tab" | "space" | "up" | "down" | "left" | "right" | "pageup" | "pagedown" | "home"
        | "end" => lower.as_str(),
        f if f
            .strip_prefix('f')
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=12).contains(&n)) =>
        {
            f
        }
        _ => return None,
    };
    Some(named.to_owned())
}

/// Parses what is between `<` and `>`.
fn parse_bracket(token: &str) -> Option<Stroke> {
    let (mut ctrl, mut alt, mut shift) = (false, false, false);
    let mut rest = token;
    // A modifier needs a key after it, so `<C-->` is control and minus.
    while rest.len() > 2 {
        match rest.get(..2)? {
            "C-" | "c-" => ctrl = true,
            "A-" | "a-" | "M-" | "m-" => alt = true,
            "S-" | "s-" => shift = true,
            _ => break,
        }
        rest = &rest[2..];
    }
    let mut key = canonical_key(rest)?;
    if key.chars().count() == 1 {
        if ctrl || alt {
            key = key.to_lowercase();
        } else if shift {
            // `<S-g>` is `G`, as typed.
            key = key.to_uppercase();
            shift = false;
        }
    }
    Some(Stroke {
        key,
        ctrl,
        alt,
        shift,
    })
}

/// Parses a binding such as `gg`, `<C-d>`, `<S-g>` or `g<S-c>`.
pub fn parse_sequence(text: &str) -> Result<Vec<Stroke>, String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let bracket = (c == '<')
            .then(|| {
                rest[1..]
                    .find('>')
                    .map(|end| (end, parse_bracket(&rest[1..=end])))
            })
            .flatten();
        match bracket {
            Some((end, Some(stroke))) => {
                out.push(stroke);
                rest = &rest[end + 2..];
            }
            Some((_, None)) if rest.len() > 1 => return Err(format!("unknown key in \"{text}\"")),
            _ => {
                out.push(Stroke::from_char(c));
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    if out.is_empty() {
        Err("empty key binding".to_owned())
    } else {
        Ok(out)
    }
}

/// What feeding a stroke to a [`Keymap`] gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feed<A> {
    /// A whole binding was typed.
    Fire(A),
    /// The keys typed so far start a longer binding.
    Wait,
    /// Nothing is bound to these keys.
    None,
}

/// Key sequences bound to actions, and the keys typed so far.
#[derive(Debug)]
pub struct Keymap<A> {
    bindings: Vec<(Vec<Stroke>, A)>,
    pending: Vec<Stroke>,
}

impl<A: Copy + PartialEq> Keymap<A> {
    pub fn new() -> Self {
        Self {
            bindings: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// Binds every sequence in `keys` to `action`; later bindings win over earlier ones.
    pub fn bind(&mut self, keys: &[Vec<Stroke>], action: A) {
        for seq in keys {
            self.bindings.retain(|(s, _)| s != seq);
            self.bindings.push((seq.clone(), action));
        }
    }

    /// The action bound to this one stroke alone, ignoring the keys typed so far.
    pub fn single(&self, stroke: &Stroke) -> Option<A> {
        self.bindings
            .iter()
            .rev()
            .find(|(s, _)| s.len() == 1 && s[0] == *stroke)
            .map(|(_, a)| *a)
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub fn feed(&mut self, stroke: Stroke) -> Feed<A> {
        self.pending.push(stroke.clone());
        match self.lookup() {
            Feed::None if self.pending.len() > 1 => {
                // The earlier keys led nowhere: start again from this one.
                self.pending = vec![stroke];
                let feed = self.lookup();
                if feed == Feed::None {
                    self.pending.clear();
                }
                feed
            }
            Feed::None => {
                self.pending.clear();
                Feed::None
            }
            feed => feed,
        }
    }

    fn lookup(&mut self) -> Feed<A> {
        let longer = self
            .bindings
            .iter()
            .any(|(s, _)| s.len() > self.pending.len() && s.starts_with(&self.pending));
        if let Some(action) = self
            .bindings
            .iter()
            .rev()
            .find(|(s, _)| *s == self.pending)
            .map(|(_, a)| *a)
        {
            // An exact binding fires even if a longer one shares its start.
            self.pending.clear();
            return Feed::Fire(action);
        }
        if longer { Feed::Wait } else { Feed::None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(s: &str) -> Vec<Stroke> {
        parse_sequence(s).unwrap()
    }

    #[test]
    fn parses_notation() {
        assert_eq!(seq("K"), vec![Stroke::plain("K")]);
        assert_eq!(
            seq("<A-x>"),
            vec![Stroke {
                key: "x".into(),
                ctrl: false,
                alt: true,
                shift: false
            }]
        );
        assert_eq!(seq("<M-X>"), seq("<A-x>"));
        assert!(seq("<C-c>")[0].ctrl);
        assert_eq!(seq("<space>"), vec![Stroke::plain("space")]);
        assert_eq!(seq(" "), vec![Stroke::plain("space")]);
        assert_eq!(seq("<Esc>"), vec![Stroke::plain("esc")]);
        assert_eq!(seq("<S-g>"), vec![Stroke::plain("G")]);
        assert!(seq("<S-Tab>")[0].shift);
        assert_eq!(seq("zq").len(), 2);
        assert_eq!(seq("<C-->")[0].key, "-");
        assert!(parse_sequence("<nope>").is_err());
        assert!(parse_sequence("").is_err());
    }

    #[test]
    fn event_matches_notation() {
        let none = Modifiers::default();
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            Stroke::from_event(Keysym::K, &shift),
            Some(seq("K")[0].clone())
        );
        assert_eq!(
            Stroke::from_event(Keysym::x, &alt),
            Some(seq("<A-x>")[0].clone())
        );
        assert_eq!(
            Stroke::from_event(Keysym::c, &ctrl),
            Some(seq("<C-c>")[0].clone())
        );
        assert_eq!(
            Stroke::from_event(Keysym::space, &none),
            Some(seq("<space>")[0].clone())
        );
        assert_eq!(
            Stroke::from_event(Keysym::dollar, &shift),
            Some(seq("$")[0].clone())
        );
        assert_eq!(
            Stroke::from_event(Keysym::Escape, &none),
            Some(seq("<esc>")[0].clone())
        );
        assert_eq!(
            Stroke::from_event(Keysym::k, &shift),
            Some(seq("K")[0].clone())
        );
        assert_eq!(Stroke::from_event(Keysym::Shift_L, &shift), None);
    }

    #[test]
    fn sequences() {
        let mut map = Keymap::new();
        map.bind(&[seq("zq")], 1);
        map.bind(&[seq("q")], 2);
        map.bind(&[seq("z")], 3);
        assert_eq!(map.feed(Stroke::plain("q")), Feed::Fire(2));
        // An exact match fires at once, even when a longer binding starts the same way.
        assert_eq!(map.feed(Stroke::plain("z")), Feed::Fire(3));
        let mut map = Keymap::new();
        map.bind(&[seq("zq")], 1);
        map.bind(&[seq("q")], 2);
        assert_eq!(map.feed(Stroke::plain("z")), Feed::Wait);
        assert_eq!(map.feed(Stroke::plain("q")), Feed::Fire(1));
        assert_eq!(map.feed(Stroke::plain("z")), Feed::Wait);
        assert_eq!(map.feed(Stroke::plain("x")), Feed::None);
        assert_eq!(map.feed(Stroke::plain("q")), Feed::Fire(2));
    }
}
