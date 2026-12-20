//! What warpr does with keys, free of Wayland: the modes, the pointer physics and what to send.
//! Positions are surface-local logical pixels.

use std::collections::HashMap;

use anyhow::Result;

use crate::config::{Config, parse_list};
use crate::hints::{self, Hint};
use crate::keys::{Feed, Keymap, Stroke};

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;

/// Button `n` (1 left, 2 middle, 3 right) as a Linux input code.
pub fn button_code(n: u8) -> u32 {
    match n {
        2 => BTN_MIDDLE,
        3 => BTN_RIGHT,
        _ => BTN_LEFT,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Exit,
    Move(Dir),
    Top,
    Middle,
    Bottom,
    Center,
    Start,
    End,
    Accelerator,
    Decelerator,
    ScrollDown,
    ScrollUp,
    HalfPageDown,
    HalfPageUp,
    Button(u8),
    Oneshot(u8),
    Drag,
    Hover,
    Print,
    Hint,
    Grid,
    Activation,
    HintExit,
    HintUndo,
    GridCell(usize),
    GridExit,
    GridMove(Dir),
    GridCut(Dir),
    Capture,
    Swap,
}

impl Action {
    /// Actions that last while their key is held.
    fn held(self) -> bool {
        matches!(
            self,
            Action::Move(_)
                | Action::Accelerator
                | Action::Decelerator
                | Action::ScrollDown
                | Action::ScrollUp
        )
    }

    /// Actions that fire again on key repeat while their key is held.
    fn repeats(self) -> bool {
        matches!(
            self,
            Action::Swap
                | Action::HalfPageDown
                | Action::HalfPageUp
                | Action::GridCell(_)
                | Action::GridMove(_)
                | Action::GridCut(_)
        )
    }
}

/// The mode a session starts in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Normal,
    Hint,
    Grid,
    Screenshot,
}

/// The mode that hint and grid mode return to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    Normal,
    Screenshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Base,
    Hint,
    Grid,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// The pointer should go to the model's position.
    Move,
    Button {
        code: u32,
        pressed: bool,
    },
    /// Vertical scroll by this many units, positive down.
    Scroll(f64),
    /// Let the windows below see the pointer (and so hover) while it moves, or stop.
    Hover(bool),
    /// Print the pointer position.
    Print,
    /// Leave with this status, printing the position first if `print`.
    Exit {
        code: i32,
        print: bool,
    },
    /// Take a screenshot of this area and leave.
    Capture(Area),
    Redraw,
}

struct Maps {
    base: Keymap<Action>,
    hint: Keymap<Action>,
    grid: Keymap<Action>,
}

fn build_maps(cfg: &Config, base: Base) -> Result<Maps> {
    let k = &cfg.keys;
    let mut b = Keymap::new();
    let bind =
        |map: &mut Keymap<Action>, name: &str, list: &[String], action: Action| -> Result<()> {
            map.bind(&parse_list(name, list)?, action);
            Ok(())
        };
    bind(&mut b, "left", &k.left, Action::Move(Dir::Left))?;
    bind(&mut b, "down", &k.down, Action::Move(Dir::Down))?;
    bind(&mut b, "up", &k.up, Action::Move(Dir::Up))?;
    bind(&mut b, "right", &k.right, Action::Move(Dir::Right))?;
    bind(&mut b, "top", &k.top, Action::Top)?;
    bind(&mut b, "middle", &k.middle, Action::Middle)?;
    bind(&mut b, "bottom", &k.bottom, Action::Bottom)?;
    bind(&mut b, "center", &k.center, Action::Center)?;
    bind(&mut b, "start", &k.start, Action::Start)?;
    bind(&mut b, "end", &k.end, Action::End)?;
    bind(&mut b, "accelerator", &k.accelerator, Action::Accelerator)?;
    bind(&mut b, "decelerator", &k.decelerator, Action::Decelerator)?;
    bind(&mut b, "hint", &k.hint, Action::Hint)?;
    bind(&mut b, "hint_activation", &k.hint_activation, Action::Hint)?;
    bind(&mut b, "grid", &k.grid, Action::Grid)?;
    let buttons = parse_list("buttons", &k.buttons)?;
    let oneshot = parse_list("oneshot_buttons", &k.oneshot_buttons)?;
    match base {
        Base::Normal => {
            // Not in screenshot mode: printing would garble the area --oneshot prints, and
            // scrolling would move what is being captured.
            bind(&mut b, "scroll_down", &k.scroll_down, Action::ScrollDown)?;
            bind(&mut b, "scroll_up", &k.scroll_up, Action::ScrollUp)?;
            bind(&mut b, "print", &k.print, Action::Print)?;
            bind(&mut b, "drag", &k.drag, Action::Drag)?;
            bind(&mut b, "hover", &k.hover, Action::Hover)?;
            for (i, seq) in buttons.iter().enumerate() {
                b.bind(std::slice::from_ref(seq), Action::Button(i as u8 + 1));
            }
            for (i, seq) in oneshot.iter().enumerate() {
                b.bind(std::slice::from_ref(seq), Action::Oneshot(i as u8 + 1));
            }
        }
        Base::Screenshot => {
            bind(
                &mut b,
                "screenshot_capture",
                &k.screenshot_capture,
                Action::Capture,
            )?;
            bind(&mut b, "screenshot_swap", &k.screenshot_swap, Action::Swap)?;
            bind(
                &mut b,
                "half_page_down",
                &k.half_page_down,
                Action::HalfPageDown,
            )?;
            bind(&mut b, "half_page_up", &k.half_page_up, Action::HalfPageUp)?;
        }
    }
    bind(&mut b, "exit", &k.exit, Action::Exit)?;

    let mut h = Keymap::new();
    bind(&mut h, "activation", &k.activation, Action::Activation)?;
    bind(&mut h, "hint_undo", &k.hint_undo, Action::HintUndo)?;
    bind(&mut h, "exit", &k.exit, Action::Exit)?;
    bind(&mut h, "hint_exit", &k.hint_exit, Action::HintExit)?;

    let mut g = Keymap::new();
    for (i, seq) in parse_list("grid_keys", &k.grid_keys)?.iter().enumerate() {
        g.bind(std::slice::from_ref(seq), Action::GridCell(i));
    }
    bind(&mut g, "grid_up", &k.grid_up, Action::GridMove(Dir::Up))?;
    bind(
        &mut g,
        "grid_down",
        &k.grid_down,
        Action::GridMove(Dir::Down),
    )?;
    bind(
        &mut g,
        "grid_left",
        &k.grid_left,
        Action::GridMove(Dir::Left),
    )?;
    bind(
        &mut g,
        "grid_right",
        &k.grid_right,
        Action::GridMove(Dir::Right),
    )?;
    bind(
        &mut g,
        "grid_cut_up",
        &k.grid_cut_up,
        Action::GridCut(Dir::Up),
    )?;
    bind(
        &mut g,
        "grid_cut_down",
        &k.grid_cut_down,
        Action::GridCut(Dir::Down),
    )?;
    bind(
        &mut g,
        "grid_cut_left",
        &k.grid_cut_left,
        Action::GridCut(Dir::Left),
    )?;
    bind(
        &mut g,
        "grid_cut_right",
        &k.grid_cut_right,
        Action::GridCut(Dir::Right),
    )?;
    if base == Base::Normal {
        for (i, seq) in buttons.iter().enumerate() {
            g.bind(std::slice::from_ref(seq), Action::Button(i as u8 + 1));
        }
        for (i, seq) in oneshot.iter().enumerate() {
            g.bind(std::slice::from_ref(seq), Action::Oneshot(i as u8 + 1));
        }
    } else {
        bind(
            &mut g,
            "screenshot_capture",
            &k.screenshot_capture,
            Action::Capture,
        )?;
    }
    bind(&mut g, "activation", &k.activation, Action::Activation)?;
    bind(&mut g, "exit", &k.exit, Action::Exit)?;
    bind(&mut g, "grid_exit", &k.grid_exit, Action::GridExit)?;
    Ok(Maps {
        base: b,
        hint: h,
        grid: g,
    })
}

pub struct Model {
    cfg: Config,
    maps: Maps,
    alphabet: Vec<char>,
    pub base: Base,
    pub mode: Mode,
    /// Hint or grid mode was the starting mode, so leaving it ends the session.
    started_in_overlay: bool,
    oneshot: bool,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    held: HashMap<u32, Action>,
    /// The key that last fired an action that its key repeat fires again.
    repeating: Option<(u32, Action)>,
    speed: f64,
    scroll_speed: f64,
    scroll_dir: f64,
    pub dragging: bool,
    /// The windows below get the pointer while it moves, so they show hover effects.
    pub hovering: bool,
    pub anchor: Option<(f64, f64)>,
    /// Whether `x, y` is where the pointer really is. Until the compositor says so (or warpr gives
    /// up waiting), nothing is drawn at the guessed position, so the cursor never visibly jumps.
    pub pointer_known: bool,
    pub hints: Vec<Hint>,
    pub typed: Vec<char>,
    pub grid: Area,
}

impl Model {
    pub fn new(
        cfg: Config,
        start: Start,
        oneshot: bool,
        width: f64,
        height: f64,
        pointer: Option<(f64, f64)>,
    ) -> Result<Self> {
        let base = if start == Start::Screenshot {
            Base::Screenshot
        } else {
            Base::Normal
        };
        let maps = build_maps(&cfg, base)?;
        let alphabet = cfg.hints.alphabet.chars().collect();
        let (x, y) = pointer.unwrap_or((width / 2.0, height / 2.0));
        let speed = cfg.normal.speed;
        let mut model = Self {
            cfg,
            maps,
            alphabet,
            base,
            mode: Mode::Base,
            started_in_overlay: matches!(start, Start::Hint | Start::Grid),
            oneshot,
            x,
            y,
            width,
            height,
            held: HashMap::new(),
            repeating: None,
            speed,
            scroll_speed: 0.0,
            scroll_dir: 0.0,
            dragging: false,
            hovering: false,
            // Screenshot mode traces a rectangle from the starting point right away.
            anchor: (base == Base::Screenshot).then_some((x, y)),
            pointer_known: pointer.is_some(),
            hints: Vec::new(),
            typed: Vec::new(),
            grid: Area {
                x: 0.0,
                y: 0.0,
                w: width,
                h: height,
            },
        };
        let mut ignored = Vec::new();
        match start {
            Start::Hint => model.enter_hint(),
            Start::Grid => model.enter_grid(&mut ignored),
            _ => {}
        }
        Ok(model)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn alphabet(&self) -> &[char] {
        &self.alphabet
    }

    /// The surface changed size.
    pub fn resize(&mut self, width: f64, height: f64) {
        let (sx, sy) = (width / self.width.max(1.0), height / self.height.max(1.0));
        self.width = width;
        self.height = height;
        self.clamp();
        if self.mode == Mode::Hint {
            self.hints = hints::layout(&self.alphabet, width, height);
        }
        self.grid = Area {
            x: self.grid.x * sx,
            y: self.grid.y * sy,
            w: self.grid.w * sx,
            h: self.grid.h * sy,
        };
    }

    /// The real pointer position, learned from the compositor before any movement.
    pub fn set_pointer(&mut self, x: f64, y: f64) {
        self.x = x;
        self.y = y;
        self.clamp();
        if self.base == Base::Screenshot {
            self.anchor = Some((self.x, self.y));
        }
        self.pointer_known = true;
    }

    /// Stops waiting for the compositor to report the pointer and settles for the current guess.
    pub fn assume_pointer(&mut self) {
        self.pointer_known = true;
    }

    /// Keeps the pointer on the output. In screenshot mode it marks a corner between pixels, so it
    /// may sit on the far edge and a selection can include the last column and row.
    fn clamp(&mut self) {
        let inset = if self.base == Base::Screenshot {
            0.0
        } else {
            1.0
        };
        self.x = self.x.clamp(0.0, (self.width - inset).max(0.0));
        self.y = self.y.clamp(0.0, (self.height - inset).max(0.0));
    }

    fn warp(&mut self, x: f64, y: f64, out: &mut Vec<Effect>) {
        self.x = x;
        self.y = y;
        self.clamp();
        self.pointer_known = true;
        out.push(Effect::Move);
        out.push(Effect::Redraw);
    }

    /// Whether something moves without a key event: the pointer or a scroll still slowing down.
    pub fn animating(&self) -> bool {
        self.mode == Mode::Base && (self.direction() != (0.0, 0.0) || self.scroll_speed > 0.0)
    }

    /// Whether a scroll is still going, held or slowing down.
    pub fn scrolling(&self) -> bool {
        self.scroll_speed > 0.0
    }

    fn holding(&self, action: Action) -> bool {
        self.held.values().any(|a| *a == action)
    }

    fn direction(&self) -> (f64, f64) {
        let d = |a: Dir| {
            if self.holding(Action::Move(a)) {
                1.0
            } else {
                0.0
            }
        };
        (d(Dir::Right) - d(Dir::Left), d(Dir::Down) - d(Dir::Up))
    }

    /// A key was pressed; `code` identifies it so its release can be matched.
    pub fn press(&mut self, code: u32, stroke: Stroke) -> Vec<Effect> {
        let mut out = Vec::new();
        self.repeating = None;
        match self.mode {
            Mode::Base => {
                if let Some(action) = self.maps.base.single(&stroke).filter(|a| a.held()) {
                    self.maps.base.clear();
                    self.start_held(code, action);
                    return out;
                }
                if let Feed::Fire(action) = self.maps.base.feed(stroke) {
                    if action.repeats() {
                        self.repeating = Some((code, action));
                    }
                    self.base_action(action, &mut out);
                }
            }
            Mode::Hint => match self.maps.hint.feed(stroke.clone()) {
                Feed::Fire(action) => self.hint_action(action, &mut out),
                Feed::Wait => {}
                Feed::None => {
                    if let Some(c) = stroke.text() {
                        self.hint_char(c, &mut out);
                    }
                }
            },
            Mode::Grid => {
                if let Feed::Fire(action) = self.maps.grid.feed(stroke) {
                    if action.repeats() {
                        self.repeating = Some((code, action));
                    }
                    self.grid_action(action, &mut out);
                }
            }
        }
        out
    }

    /// The held key `code` repeated: an action that repeats fires again.
    pub fn repeat(&mut self, code: u32) -> Vec<Effect> {
        let mut out = Vec::new();
        if let Some((held, action)) = self.repeating
            && held == code
        {
            match self.mode {
                Mode::Base => self.base_action(action, &mut out),
                Mode::Grid => self.grid_action(action, &mut out),
                Mode::Hint => {}
            }
        }
        out
    }

    pub fn release(&mut self, code: u32) {
        self.held.remove(&code);
        if self.repeating.is_some_and(|(held, _)| held == code) {
            self.repeating = None;
        }
    }

    /// Focus was lost: nothing is held any more.
    pub fn release_all(&mut self) {
        self.held.clear();
        self.repeating = None;
    }

    fn start_held(&mut self, code: u32, action: Action) {
        if let Action::Move(_) = action
            && self.direction() == (0.0, 0.0)
        {
            self.speed = self.cfg.normal.speed;
        }
        let dir = match action {
            Action::ScrollDown => 1.0,
            Action::ScrollUp => -1.0,
            _ => 0.0,
        };
        if dir != 0.0 {
            if dir != self.scroll_dir {
                self.scroll_speed = 0.0;
            }
            self.scroll_dir = dir;
            self.scroll_speed = self.scroll_speed.max(self.cfg.scroll.speed);
        }
        self.held.insert(code, action);
    }

    /// Advances the physics by `dt` seconds.
    pub fn tick(&mut self, dt: f64) -> Vec<Effect> {
        let mut out = Vec::new();
        if self.mode != Mode::Base {
            return out;
        }
        let (dx, dy) = self.direction();
        if (dx, dy) != (0.0, 0.0) {
            let n = &self.cfg.normal;
            if self.holding(Action::Decelerator) {
                self.speed = n.decelerator_speed;
            } else {
                let a = if self.holding(Action::Accelerator) {
                    n.accelerator_acceleration
                } else {
                    n.acceleration
                };
                self.speed = (self.speed + a * dt).min(n.max_speed.max(n.speed));
            }
            let (x, y) = (self.x + dx * self.speed * dt, self.y + dy * self.speed * dt);
            self.warp(x, y, &mut out);
        }
        if self.scroll_speed > 0.0 {
            let s = &self.cfg.scroll;
            let scrolling = self.holding(Action::ScrollDown) || self.holding(Action::ScrollUp);
            if scrolling {
                self.scroll_speed =
                    (self.scroll_speed + s.acceleration * dt).min(s.max_speed.max(s.speed));
            } else {
                self.scroll_speed = (self.scroll_speed + s.deceleration.min(-1.0) * dt).max(0.0);
            }
            if self.scroll_speed > 0.0 {
                out.push(Effect::Scroll(self.scroll_dir * self.scroll_speed * dt));
            }
        }
        out
    }

    fn click(&mut self, n: u8, out: &mut Vec<Effect>) {
        if self.dragging {
            self.dragging = false;
            out.push(Effect::Button {
                code: BTN_LEFT,
                pressed: false,
            });
            return;
        }
        let code = button_code(n);
        out.push(Effect::Button {
            code,
            pressed: true,
        });
        out.push(Effect::Button {
            code,
            pressed: false,
        });
    }

    fn exit(&mut self, code: i32, print: bool, out: &mut Vec<Effect>) {
        if self.dragging {
            self.dragging = false;
            out.push(Effect::Button {
                code: BTN_LEFT,
                pressed: false,
            });
        }
        out.push(Effect::Exit { code, print });
    }

    fn base_action(&mut self, action: Action, out: &mut Vec<Effect>) {
        let (w, h) = (self.width, self.height);
        match action {
            Action::Exit => self.exit(0, false, out),
            Action::Top => self.warp(self.x, 0.0, out),
            Action::Middle => self.warp(self.x, h / 2.0, out),
            Action::Bottom => self.warp(self.x, h, out),
            Action::Center => self.warp(w / 2.0, h / 2.0, out),
            Action::Start => self.warp(0.0, self.y, out),
            Action::End => self.warp(w, self.y, out),
            Action::Button(n) if self.oneshot => self.exit(n as i32, true, out),
            Action::Button(n) => self.click(n, out),
            Action::Oneshot(n) => {
                self.click(n, out);
                self.exit(n as i32, false, out);
            }
            Action::Drag => {
                self.dragging = !self.dragging;
                out.push(Effect::Move);
                out.push(Effect::Button {
                    code: BTN_LEFT,
                    pressed: self.dragging,
                });
                out.push(Effect::Redraw);
            }
            Action::Hover => {
                self.hovering = !self.hovering;
                out.push(Effect::Hover(self.hovering));
                out.push(Effect::Redraw);
            }
            Action::HalfPageDown => self.warp(self.x, self.y + h / 2.0, out),
            Action::HalfPageUp => self.warp(self.x, self.y - h / 2.0, out),
            Action::Print => out.push(Effect::Print),
            Action::Hint => {
                self.enter_hint();
                out.push(Effect::Redraw);
            }
            Action::Grid => self.enter_grid(out),
            Action::Capture => {
                if let Some(area) = self.selection().filter(|a| a.w >= 1.0 && a.h >= 1.0) {
                    out.push(Effect::Capture(area));
                }
            }
            Action::Swap => {
                if let Some((ax, ay)) = self.anchor {
                    self.anchor = Some((self.x, self.y));
                    self.warp(ax, ay, out);
                }
            }
            _ => {}
        }
    }

    /// The area between the anchor and the pointer, in whole logical pixels.
    pub fn selection(&self) -> Option<Area> {
        let (ax, ay) = self.anchor?;
        let (x0, x1) = (ax.min(self.x).round(), ax.max(self.x).round());
        let (y0, y1) = (ay.min(self.y).round(), ay.max(self.y).round());
        Some(Area {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }

    fn enter_hint(&mut self) {
        self.held.clear();
        self.mode = Mode::Hint;
        self.typed.clear();
        self.maps.hint.clear();
        self.hints = hints::layout(&self.alphabet, self.width, self.height);
    }

    fn enter_grid(&mut self, out: &mut Vec<Effect>) {
        self.held.clear();
        self.mode = Mode::Grid;
        self.maps.grid.clear();
        self.grid = Area {
            x: 0.0,
            y: 0.0,
            w: self.width,
            h: self.height,
        };
        self.warp_grid(out);
    }

    fn warp_grid(&mut self, out: &mut Vec<Effect>) {
        let g = self.grid;
        self.warp(g.x + g.w / 2.0, g.y + g.h / 2.0, out);
    }

    /// Back to the base mode, or the end of the session if the overlay was where it started.
    fn leave_overlay(&mut self, out: &mut Vec<Effect>) {
        if self.started_in_overlay {
            self.exit(0, false, out);
        } else {
            self.return_to_base(out);
        }
    }

    fn return_to_base(&mut self, out: &mut Vec<Effect>) {
        self.mode = Mode::Base;
        self.started_in_overlay = false;
        self.maps.base.clear();
        out.push(Effect::Redraw);
    }

    fn hint_action(&mut self, action: Action, out: &mut Vec<Effect>) {
        match action {
            Action::Exit => self.exit(0, false, out),
            Action::HintExit => self.leave_overlay(out),
            Action::Activation => self.return_to_base(out),
            Action::HintUndo => {
                self.typed.pop();
                out.push(Effect::Redraw);
            }
            _ => {}
        }
    }

    fn hint_char(&mut self, c: char, out: &mut Vec<Effect>) {
        if !self.alphabet.contains(&c) {
            return;
        }
        self.typed.push(c);
        let (first, more) = {
            let mut matches = hints::matching(&self.hints, &self.typed);
            (matches.next().cloned(), matches.next().is_some())
        };
        match first {
            None => {
                self.typed.pop();
            }
            Some(hint) if !more && hint.label.len() == self.typed.len() => {
                self.typed.clear();
                self.warp(hint.x, hint.y, out);
                if self.oneshot && self.started_in_overlay {
                    self.exit(0, true, out);
                } else {
                    self.return_to_base(out);
                }
            }
            Some(_) => out.push(Effect::Redraw),
        }
    }

    fn grid_action(&mut self, action: Action, out: &mut Vec<Effect>) {
        let (rows, cols) = (self.cfg.grid.rows as f64, self.cfg.grid.cols as f64);
        let g = self.grid;
        match action {
            Action::Exit => self.exit(0, false, out),
            Action::GridExit => self.leave_overlay(out),
            Action::Activation => self.return_to_base(out),
            Action::GridCell(i) => {
                let (row, col) = (
                    (i / self.cfg.grid.cols as usize) as f64,
                    (i % self.cfg.grid.cols as usize) as f64,
                );
                let (w, h) = (g.w / cols, g.h / rows);
                self.grid = Area {
                    x: g.x + col * w,
                    y: g.y + row * h,
                    w,
                    h,
                };
                self.warp_grid(out);
            }
            Action::GridMove(d) => {
                let (dx, dy) = match d {
                    Dir::Up => (0.0, -g.h / 2.0),
                    Dir::Down => (0.0, g.h / 2.0),
                    Dir::Left => (-g.w / 2.0, 0.0),
                    Dir::Right => (g.w / 2.0, 0.0),
                };
                self.grid.x = (g.x + dx).clamp(0.0, (self.width - g.w).max(0.0));
                self.grid.y = (g.y + dy).clamp(0.0, (self.height - g.h).max(0.0));
                self.warp_grid(out);
            }
            Action::GridCut(d) => {
                self.grid = match d {
                    Dir::Up => Area { h: g.h / 2.0, ..g },
                    Dir::Down => Area {
                        y: g.y + g.h / 2.0,
                        h: g.h / 2.0,
                        ..g
                    },
                    Dir::Left => Area { w: g.w / 2.0, ..g },
                    Dir::Right => Area {
                        x: g.x + g.w / 2.0,
                        w: g.w / 2.0,
                        ..g
                    },
                };
                self.warp_grid(out);
            }
            Action::Button(n) if self.oneshot => self.exit(n as i32, true, out),
            Action::Button(n) => {
                self.click(n, out);
                self.return_to_base(out);
            }
            Action::Oneshot(n) => {
                self.click(n, out);
                self.exit(n as i32, false, out);
            }
            Action::Capture => {
                self.return_to_base(out);
                self.base_action(Action::Capture, out);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::from_str(
            &std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"))
                .unwrap(),
        )
        .unwrap()
    }

    fn key(c: &str) -> Stroke {
        crate::keys::parse_sequence(c).unwrap().remove(0)
    }

    fn model(start: Start, oneshot: bool) -> Model {
        Model::new(cfg(), start, oneshot, 1200.0, 1200.0, None).unwrap()
    }

    #[test]
    fn starts_at_pointer_or_centre() {
        assert_eq!(
            (model(Start::Normal, false).x, model(Start::Normal, false).y),
            (600.0, 600.0)
        );
        let m = Model::new(
            cfg(),
            Start::Normal,
            false,
            100.0,
            100.0,
            Some((10.0, 20.0)),
        )
        .unwrap();
        assert_eq!((m.x, m.y), (10.0, 20.0));
    }

    #[test]
    fn held_keys_accelerate() {
        let mut m = model(Start::Normal, false);
        m.press(1, key("l"));
        assert!(m.animating());
        m.tick(0.1);
        let first = m.x - 600.0;
        m.tick(0.1);
        assert!(m.x - 600.0 - first > first, "second step is longer");
        m.release(1);
        assert!(!m.animating());
    }

    #[test]
    fn edges_and_clicks() {
        let mut m = model(Start::Normal, false);
        m.press(1, key("K"));
        assert_eq!(m.y, 0.0);
        let fx = m.press(2, key("<space>"));
        assert_eq!(
            fx,
            vec![
                Effect::Button {
                    code: BTN_LEFT,
                    pressed: true
                },
                Effect::Button {
                    code: BTN_LEFT,
                    pressed: false
                }
            ]
        );
        assert_eq!(
            m.press(3, key("<C-c>")),
            vec![Effect::Exit {
                code: 0,
                print: false
            }]
        );
    }

    #[test]
    fn hover_toggles() {
        let mut m = model(Start::Normal, false);
        assert_eq!(
            m.press(1, key("o")),
            vec![Effect::Hover(true), Effect::Redraw]
        );
        assert!(m.hovering);
        assert_eq!(
            m.press(2, key("o")),
            vec![Effect::Hover(false), Effect::Redraw]
        );
        assert!(!m.hovering);
    }

    #[test]
    fn oneshot_buttons_print_instead_of_clicking() {
        let mut m = model(Start::Normal, true);
        assert_eq!(
            m.press(1, key(".")),
            vec![Effect::Exit {
                code: 3,
                print: true
            }]
        );
    }

    #[test]
    fn hint_selects_then_drops_to_normal() {
        let mut m = model(Start::Hint, false);
        assert_eq!(m.mode, Mode::Hint);
        m.press(1, key("w"));
        assert_eq!(m.typed, vec!['w']);
        m.press(2, key("e"));
        assert_eq!(m.mode, Mode::Base);
        assert_eq!((m.x, m.y), (150.0, 50.0));
    }

    #[test]
    fn hint_oneshot_exits() {
        let mut m = model(Start::Hint, true);
        m.press(1, key("w"));
        let fx = m.press(2, key("w"));
        assert!(fx.contains(&Effect::Exit {
            code: 0,
            print: true
        }));
    }

    #[test]
    fn hint_exit_from_normal_returns() {
        let mut m = model(Start::Normal, false);
        m.press(1, key("x"));
        assert_eq!(m.mode, Mode::Hint);
        m.press(2, key("<C-c>"));
        // C-c is both exit and hint_exit in the example; hint_exit is bound last and wins.
        assert_eq!(m.mode, Mode::Base);
    }

    #[test]
    fn grid_keys_are_bookwise() {
        let mut m = model(Start::Grid, false);
        assert_eq!((m.x, m.y), (600.0, 600.0));
        m.press(1, key("j")); // bottom right
        assert_eq!((m.x, m.y), (900.0, 900.0));
        m.press(2, key("k")); // top left of that
        assert_eq!((m.x, m.y), (750.0, 750.0));
    }

    #[test]
    fn holding_grid_keys_repeats() {
        let mut m = model(Start::Grid, false);
        m.press(1, key("k")); // top left quarter: 600×600 centred on 300,300
        m.press(2, key("d"));
        assert_eq!(m.x, 600.0);
        m.repeat(2);
        assert_eq!(m.x, 900.0, "holding the slide key repeats");
        m.release(2);
        assert!(m.repeat(2).is_empty(), "a released key stops repeating");
        m.press(3, key("W"));
        assert_eq!(m.grid.h, 300.0);
        m.repeat(3);
        assert_eq!(m.grid.h, 150.0, "holding the cut key repeats");
        m.press(4, key("k"));
        let (w, h) = (m.grid.w, m.grid.h);
        m.repeat(4);
        assert_eq!(
            (m.grid.w, m.grid.h),
            (w / 2.0, h / 2.0),
            "holding a cell key repeats"
        );
    }

    #[test]
    fn screenshot_reaches_the_far_edges() {
        let mut m = model(Start::Screenshot, false);
        m.press(1, key("H"));
        m.press(2, key("K"));
        m.anchor = Some((m.x, m.y));
        m.press(3, key("L"));
        m.press(4, key("J"));
        let mut out = Vec::new();
        m.base_action(Action::Capture, &mut out);
        assert!(out.iter().any(|e| matches!(e, Effect::Capture(a) if *a == Area { x: 0.0, y: 0.0, w: 1200.0, h: 1200.0 })));
        // The normal pointer stays on the last pixel.
        let mut n = model(Start::Normal, false);
        n.press(1, key("L"));
        assert_eq!(n.x, 1199.0);
    }

    #[test]
    fn screenshot_ignores_print_and_scroll() {
        let mut m = model(Start::Screenshot, false);
        for (code, k) in [(1, "p"), (2, "e"), (3, "r")] {
            let mut out = m.press(code, key(k));
            out.extend(m.tick(0.1));
            assert!(
                !out.iter()
                    .any(|e| matches!(e, Effect::Print | Effect::Scroll(_))),
                "{k}"
            );
        }
    }

    #[test]
    fn pointer_is_unknown_until_reported() {
        let mut m = model(Start::Normal, false);
        assert!(!m.pointer_known);
        m.set_pointer(10.0, 20.0);
        assert!(m.pointer_known);
        let mut m = model(Start::Normal, false);
        m.assume_pointer();
        assert!(m.pointer_known);
        assert_eq!((m.x, m.y), (600.0, 600.0));
    }

    #[test]
    fn screenshot_traces_from_the_start() {
        let mut m = model(Start::Screenshot, false);
        assert_eq!(m.anchor, Some((600.0, 600.0)));
        m.set_pointer(500.0, 500.0);
        assert_eq!(
            m.anchor,
            Some((500.0, 500.0)),
            "the real pointer position is the first corner"
        );
        // A zero-sized selection is ignored.
        assert!(m.press(1, key("y")).is_empty());
        m.press(2, key("H"));
        m.press(3, key("K"));
        let fx = m.press(4, key("Y"));
        assert_eq!(
            fx,
            vec![Effect::Capture(Area {
                x: 0.0,
                y: 0.0,
                w: 500.0,
                h: 500.0
            })]
        );
        assert!(
            m.press(5, key("<space>")).is_empty(),
            "space no longer marks"
        );
    }

    #[test]
    fn screenshot_swap_and_hints() {
        let mut m = model(Start::Screenshot, false);
        m.press(2, key("H"));
        m.press(3, key("o"));
        assert_eq!((m.x, m.anchor), (600.0, Some((0.0, 600.0))));
        m.press(4, key("x"));
        m.press(5, key("k"));
        m.press(6, key("k"));
        assert_eq!(m.mode, Mode::Base);
        assert_eq!(m.base, Base::Screenshot);
        assert!(
            m.anchor.is_some(),
            "jumping with a hint keeps the first corner"
        );
    }

    #[test]
    fn holding_swap_repeats() {
        let mut m = model(Start::Screenshot, false);
        m.press(2, key("H"));
        m.press(3, key("o"));
        assert_eq!((m.x, m.anchor), (600.0, Some((0.0, 600.0))));
        m.repeat(3);
        assert_eq!((m.x, m.anchor), (0.0, Some((600.0, 600.0))));
        m.repeat(3);
        assert_eq!((m.x, m.anchor), (600.0, Some((0.0, 600.0))));
        assert!(m.repeat(2).is_empty(), "other keys do not repeat");
        m.release(3);
        assert!(m.repeat(3).is_empty(), "a released key stops repeating");
    }

    #[test]
    fn half_page_moves_the_corner_in_screenshot_mode() {
        let mut m = model(Start::Screenshot, false);
        m.press(1, key("<C-d>"));
        assert_eq!((m.x, m.y), (600.0, 1200.0), "clamped to the far edge");
        m.release(1);
        m.press(2, key("<C-u>"));
        assert_eq!(m.y, 600.0);
        m.repeat(2);
        assert_eq!(m.y, 0.0, "holding the key repeats");
        assert_eq!(m.anchor, Some((600.0, 600.0)), "the first corner stays");
        let mut n = model(Start::Normal, false);
        assert!(
            n.press(1, key("<C-d>")).is_empty(),
            "not bound in normal mode"
        );
    }

    #[test]
    fn center_jumps_to_the_middle_of_the_output() {
        let mut m = model(Start::Normal, false);
        m.press(1, key("H"));
        m.release(1);
        assert_eq!(m.x, 0.0);
        m.press(3, key("C"));
        assert_eq!((m.x, m.y), (m.width / 2.0, m.height / 2.0));
    }

    #[test]
    fn scroll_slows_after_release() {
        let mut m = model(Start::Normal, false);
        m.press(1, key("e"));
        let fx = m.tick(0.01);
        assert!(matches!(fx[0], Effect::Scroll(v) if v > 0.0));
        m.release(1);
        assert!(m.animating());
        m.tick(1.0);
        assert!(!m.animating());
    }
}
