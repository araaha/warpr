//! The Wayland side: a full-screen layer-shell overlay that takes the keyboard, and a wlr
//! virtual pointer that moves, clicks and scrolls.
//!
//! The overlay itself is a single transparent pixel stretched over the output. What there is to see
//! is drawn on a subsurface no bigger than needed, as filling buffers the size of an output takes
//! tens of milliseconds that the user would spend waiting.
//!
//! `--pick` takes a picture of the output and shows that very buffer on the overlay, one buffer
//! pixel to one output pixel.
//! With one output the picture is taken before the overlay is up. With more, the overlay first
//! maps transparent to learn which one it is on.
//!
//! The overlay goes on whichever output the compositor gives it (the focused one). Its size,
//! scale and position in the layout are read from the compositor at runtime, so nothing depends
//! on output names, and it redraws when the scale changes.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use calloop::{EventLoop, LoopHandle};
use calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_subcompositor,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
    subcompositor::SubcompositorState,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_subsurface, wl_surface},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::capture::{self, Image, Picture};
use crate::config::{Config, Screenshot, expand_home};
use crate::model::{Area, Effect, Mode, Model, Start};
use crate::render::{Canvas, Damage, LazyFont, copy_area};

/// Absolute pointer positions are sent in units this many times finer than a logical pixel, so
/// slow movement on a scaled output is not rounded away.
const SUBPIXEL: f64 = 16.0;

/// How long to wait for the compositor to say where the pointer is before drawing at a guess.
const POINTER_WAIT: Duration = Duration::from_millis(100);

/// How long drawing may keep the keyboard from being set up.
const KEYBOARD_WAIT: Duration = Duration::from_millis(30);

/// From one part in this many of the canvas on, what is drawn goes in a buffer for all of it.
const WHOLE_SHARE: usize = 8;

/// The longest to wait for the compositor to show the cleared overlay before a screenshot.
const BLANK_WAIT: Duration = Duration::from_millis(150);

enum Done {
    Exit {
        code: i32,
        print: bool,
    },
    Capture(Area),
    /// The colour of this pixel of the frozen picture.
    Pick(u32, u32),
}

/// What is left to do once warpr has let go of the compositor.
enum Job {
    /// Run the configured screenshot command for this geometry.
    Command(Screenshot, String),
    /// Write the picture warpr took.
    Save(Screenshot, Image),
    /// Hand over a picked colour.
    Colour {
        value: String,
        notify: bool,
        print: bool,
    },
}

/// What an output looked like when its picture was taken.
type Shape = (wl_output::Transform, Option<(i32, i32)>, i32);

/// Pick mode's picture, which the overlay shows.
struct Frozen {
    picture: Picture,
    output: wl_output::WlOutput,
    shape: Option<Shape>,
}

/// A buffer for the whole canvas and the box of it that holds something.
struct Whole {
    buffer: Buffer,
    content: Option<Damage>,
}

/// The surface for all that warpr draws.
struct Marks {
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    viewport: WpViewport,
    /// A canvas for the whole output, of which only the part with something on it is ever handed
    /// to the compositor, or even touched.
    canvas: Vec<u8>,
    /// The canvas's size in pixels.
    size: (u32, u32),
    /// The box of what is on the canvas.
    on_canvas: Option<Damage>,
    /// The box of what the compositor has now.
    drawn: Option<Damage>,
    /// Buffers to use in turn while much of the canvas is drawn on. A buffer of just the right
    /// size would then be a new and large one each time that size changes.
    whole: Vec<Whole>,
    /// What the compositor has now is one of those.
    whole_shown: bool,
}

impl Marks {
    /// Hands over a buffer that holds the part `held` of the canvas, in which `damage` (also in
    /// the canvas's pixels) is new, to show at `x, y, w, h` on the overlay.
    fn show(
        &self,
        buffer: &Buffer,
        damage: Option<Damage>,
        held: Damage,
        (x, y, w, h): (i32, i32, i32, i32),
    ) -> Result<()> {
        self.subsurface.set_position(x, y);
        self.viewport.set_destination(w, h);
        if let Some(d) = damage {
            self.surface
                .damage_buffer(d.x0 - held.x0, d.y0 - held.y0, d.width(), d.height());
        }
        buffer
            .attach_to(&self.surface)
            .context("attaching the buffer")?;
        self.surface.commit();
        Ok(())
    }
}

struct App {
    globals: GlobalList,
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    compositor: CompositorState,
    shm: Shm,
    layer: LayerSurface,
    pool: SlotPool,
    pointer_device: ZwlrVirtualPointerV1,
    /// Shows a buffer of any size at the overlay's size.
    viewport: WpViewport,
    /// The overlay's size when it was last given a buffer.
    based: Option<(u32, u32)>,
    marks: Marks,
    /// The picture, if it was taken before the overlay was up.
    early: Option<(capture::Frozen, wl_output::WlOutput)>,
    frozen: Option<Frozen>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// A seat whose keyboard is still to be set up, once the picture is on its way.
    keyboard_seat: Option<wl_seat::WlSeat>,
    /// For the keyboard's key repeat timer.
    loop_handle: Option<LoopHandle<'static, App>>,
    pointer: Option<wl_pointer::WlPointer>,
    mods: Modifiers,

    config: Option<Config>,
    start: Start,
    oneshot: bool,
    font: LazyFont,
    model: Option<Model>,

    width: u32,
    height: u32,
    scale: i32,
    /// Whether `scale` is the output's and not a guess. Nothing is drawn at a guess, which would
    /// show as blurred until the right scale is known.
    scale_known: bool,
    output: Option<wl_output::WlOutput>,
    /// Where the real pointer was when it entered the overlay, before the model existed.
    entered_at: Option<(f64, f64)>,
    /// Pointer input now goes through the overlay to the windows below.
    passthrough: bool,
    /// From the first key on, warpr tracks the pointer itself and ignores the compositor's.
    tracking: bool,
    dirty: bool,
    frame_pending: bool,
    frames_requested: u64,
    frames_done: u64,
    /// When the first frame went up; from then on the compositor can report the pointer.
    mapped_at: Option<Instant>,
    /// Draw nothing: the overlay is being cleared off the screen for a screenshot.
    blank: bool,
    /// The real pointer must be moved to the model's, once the overlay's output (and so its place
    /// in the layout) is known.
    pending_warp: bool,
    epoch: Instant,
    last_tick: Instant,
    done: Option<Done>,
    error: Option<anyhow::Error>,
}

/// When warpr started, if `WARPR_DEBUG` is set.
fn debug_start() -> Option<Instant> {
    static START: std::sync::OnceLock<Option<Instant>> = std::sync::OnceLock::new();
    *START.get_or_init(|| std::env::var_os("WARPR_DEBUG").map(|_| Instant::now()))
}

/// With `WARPR_DEBUG` set, prints how long after launch a step finished.
fn trace(step: &str) {
    if let Some(start) = debug_start() {
        eprintln!(
            "warpr: {:>7.1} ms  {step}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

pub fn run(config: Config, start: Start, oneshot: bool) -> Result<i32> {
    trace("start");
    let lock = single_instance()?;
    let font = LazyFont::spawn(config.hints.font.clone());
    let conn = Connection::connect_to_env().context("connecting to the Wayland compositor")?;
    let (globals, mut queue) =
        registry_queue_init::<App>(&conn).context("reading Wayland globals")?;
    let qh = queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor is missing")?;
    let layer_shell =
        LayerShell::bind(&globals, &qh).context("the compositor has no wlr-layer-shell")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm is missing")?;
    let manager: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .context("the compositor has no wlr-virtual-pointer")?;
    let seats = SeatState::new(&globals, &qh);
    let seat = seats.seats().next();
    let pointer_device = manager.create_virtual_pointer(seat.as_ref(), &qh, ());

    let native = match start {
        Start::Pick => true,
        Start::Screenshot => !oneshot && config.screenshot.command.is_empty(),
        _ => false,
    };
    if native {
        capture::require(&globals)?;
    }
    let viewporter: WpViewporter = globals
        .bind(&qh, 1..=1, ())
        .context("the compositor has no wp_viewporter")?;

    let surface = compositor.create_surface(&qh);
    let sub = SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh)
        .context("wl_subcompositor is missing")?;
    let (subsurface, over) = sub.create_subsurface(surface.clone(), &qh);
    // The pointer is always on the overlay itself.
    let empty = Region::new(&compositor).context("creating an input region")?;
    over.set_input_region(Some(empty.wl_region()));
    let marks = Marks {
        viewport: viewporter.get_viewport(&over, &qh, ()),
        surface: over,
        subsurface,
        canvas: Vec::new(),
        size: (0, 0),
        on_canvas: None,
        drawn: None,
        whole: Vec::new(),
        whole_shown: false,
    };
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("warpr"), None);
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    if start == Start::Pick {
        // Taking the pointer now would end hover effects before they are in the picture.
        let empty = Region::new(&compositor).context("creating an input region")?;
        layer.set_input_region(Some(empty.wl_region()));
    }
    // Bound before the commit, so that the outputs are known by the time the overlay has a size.
    let outputs = OutputState::new(&globals, &qh);
    trace("globals bound");

    let mut early = None;
    if start == Start::Pick {
        let mut all = outputs.outputs();
        if let (Some(only), None) = (all.next(), all.next()) {
            early = Some((capture::freeze(&conn, &globals, &shm, &only)?, only));
            trace("picture taken");
        }
    }

    layer.commit();
    trace("surface committed");

    let pool = SlotPool::new(1 << 20, &shm).context("creating the shared memory pool")?;
    let now = Instant::now();
    let registry = RegistryState::new(&globals);
    let mut app = App {
        globals,
        registry,
        seats,
        outputs,
        compositor,
        shm,
        layer,
        pool,
        pointer_device,
        viewport,
        based: None,
        marks,
        early,
        frozen: None,
        keyboard: None,
        keyboard_seat: None,
        loop_handle: None,
        pointer: None,
        mods: Modifiers::default(),
        config: Some(config),
        start,
        oneshot,
        font,
        model: None,
        width: 0,
        height: 0,
        scale: 1,
        scale_known: false,
        output: None,
        entered_at: None,
        passthrough: false,
        tracking: false,
        dirty: true,
        frame_pending: false,
        frames_requested: 0,
        frames_done: 0,
        mapped_at: None,
        blank: false,
        pending_warp: false,
        epoch: now,
        last_tick: now,
        done: None,
        error: None,
    };

    let mut event_loop: EventLoop<App> = EventLoop::try_new().context("creating the event loop")?;
    app.loop_handle = Some(event_loop.handle());
    // An early capture has read events meant for this queue off the socket. The event loop would
    // sleep on them, as it waits for the socket.
    queue
        .dispatch_pending(&mut app)
        .context("Wayland connection")?;
    app.step(&conn, &qh);
    WaylandSource::new(conn.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("watching the Wayland socket: {}", e.error))?;

    while app.done.is_none() && app.error.is_none() {
        let animate = app
            .model
            .as_ref()
            .is_some_and(Model::animating)
            .then(|| Duration::from_millis(4));
        let timeout = [animate, app.pointer_wait(), app.keyboard_wait()]
            .into_iter()
            .flatten()
            .min();
        event_loop
            .dispatch(timeout, &mut app)
            .context("Wayland connection")?;
        app.step(&conn, &qh);
    }
    if app.error.is_none() && matches!(app.done, Some(Done::Capture(_))) {
        app.blank_out(&mut event_loop, &qh)?;
    }
    if let Some(e) = app.error.take() {
        return Err(e);
    }
    let (code, job) = app.finish(&conn)?;
    // Let go of the compositor and the lock before a screenshot command that may run for long.
    drop(event_loop);
    drop(conn);
    drop(lock);
    match job {
        Some(Job::Command(shot, geometry)) => run_screenshot(&shot, &geometry)?,
        Some(Job::Save(shot, image)) => save_screenshot(&shot, image)?,
        Some(Job::Colour {
            value,
            notify,
            print,
        }) => hand_over(&value, notify, print)?,
        None => {}
    }
    Ok(code)
}

/// Holds `$XDG_RUNTIME_DIR/warpr.lock` so that a second warpr does not stack another overlay
/// that fights the first for the keyboard. The lock goes with the process.
fn single_instance() -> Result<Option<std::fs::File>> {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) else {
        return Ok(None);
    };
    let path = std::path::Path::new(&dir).join("warpr.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => bail!("warpr is already running"),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

impl App {
    fn time(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    /// The overlay's top-left corner in the compositor's layout.
    fn origin(&self) -> (f64, f64) {
        let pos = self
            .output
            .as_ref()
            .and_then(|o| self.outputs.info(o))
            .and_then(|i| i.logical_position);
        pos.map_or((0.0, 0.0), |(x, y)| (x as f64, y as f64))
    }

    /// The bounding box of every output, which absolute motion is relative to.
    fn layout_box(&self) -> (f64, f64, f64, f64) {
        let mut b: Option<(i32, i32, i32, i32)> = None;
        for o in self.outputs.outputs() {
            let Some(info) = self.outputs.info(&o) else {
                continue;
            };
            let (Some((x, y)), Some((w, h))) = (info.logical_position, info.logical_size) else {
                continue;
            };
            b = Some(match b {
                None => (x, y, x + w, y + h),
                Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x + w), y1.max(y + h)),
            });
        }
        let (x0, y0, x1, y1) = b.unwrap_or((0, 0, self.width as i32, self.height as i32));
        (
            x0 as f64,
            y0 as f64,
            (x1 - x0).max(1) as f64,
            (y1 - y0).max(1) as f64,
        )
    }

    fn global_point(&self) -> (i64, i64) {
        let (ox, oy) = self.origin();
        let m = self.model.as_ref().expect("a model exists once configured");
        ((ox + m.x).round() as i64, (oy + m.y).round() as i64)
    }

    fn send_motion(&self) {
        let Some(m) = &self.model else { return };
        let (ox, oy) = self.origin();
        let (bx, by, bw, bh) = self.layout_box();
        let x = ((ox + m.x - bx) * SUBPIXEL).clamp(0.0, bw * SUBPIXEL - 1.0) as u32;
        let y = ((oy + m.y - by) * SUBPIXEL).clamp(0.0, bh * SUBPIXEL - 1.0) as u32;
        let vp = &self.pointer_device;
        vp.motion_absolute(
            self.time(),
            x,
            y,
            (bw * SUBPIXEL) as u32,
            (bh * SUBPIXEL) as u32,
        );
        vp.frame();
    }

    /// Sends the startup pointer move if it is still waiting.
    fn flush_warp(&mut self) {
        if std::mem::take(&mut self.pending_warp) {
            self.send_motion();
        }
    }

    /// Lets pointer input fall through to the windows below, so clicks and scrolls reach them.
    /// Otherwise the overlay holds pointer focus, which keeps the cursor hidden.
    fn set_passthrough(&mut self, on: bool) {
        if self.passthrough == on {
            return;
        }
        self.passthrough = on;
        if on {
            match Region::new(&self.compositor) {
                Ok(empty) => self.layer.set_input_region(Some(empty.wl_region())),
                Err(e) => {
                    self.error = Some(anyhow::anyhow!("creating an input region: {e}"));
                    return;
                }
            }
        } else {
            self.layer.set_input_region(None);
        }
        self.layer.commit();
        // A motion makes the compositor look again at what is under the pointer.
        self.send_motion();
    }

    /// Takes pointer focus back, and so hides the cursor again, once no click, drag, hover or
    /// scroll needs the windows below.
    fn reclaim_pointer(&mut self) {
        if self.passthrough
            && self.done.is_none()
            && self
                .model
                .as_ref()
                .is_some_and(|m| !m.dragging && !m.hovering && !m.scrolling())
        {
            self.set_passthrough(false);
        }
    }

    /// A held key repeated; only some actions fire again.
    fn repeat(&mut self, event: KeyEvent) {
        if let Some(m) = &mut self.model {
            let effects = m.repeat(event.raw_code);
            self.apply(effects);
        }
    }

    fn apply(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Move => self.send_motion(),
                Effect::Button { code, pressed } => {
                    self.set_passthrough(true);
                    // The window under the pointer may have changed since the last motion.
                    self.send_motion();
                    let state = if pressed {
                        wl_pointer::ButtonState::Pressed
                    } else {
                        wl_pointer::ButtonState::Released
                    };
                    self.pointer_device.button(self.time(), code, state);
                    self.pointer_device.frame();
                }
                Effect::Scroll(amount) => {
                    self.set_passthrough(true);
                    let vp = &self.pointer_device;
                    vp.axis_source(wl_pointer::AxisSource::Continuous);
                    vp.axis(self.time(), wl_pointer::Axis::VerticalScroll, amount);
                    vp.frame();
                }
                Effect::Hover(on) => self.set_passthrough(on),
                Effect::Print => {
                    let (x, y) = self.global_point();
                    println!("{x} {y}");
                }
                Effect::Exit { code, print } => {
                    self.done.get_or_insert(Done::Exit { code, print });
                }
                Effect::Capture(area) => {
                    self.done.get_or_insert(Done::Capture(area));
                }
                Effect::Pick { x, y } => {
                    self.done.get_or_insert(Done::Pick(x, y));
                }
                Effect::Redraw => self.dirty = true,
            }
        }
    }

    /// How much longer to wait for the compositor to report the pointer, while waiting.
    fn pointer_wait(&self) -> Option<Duration> {
        let mapped = self.mapped_at?;
        self.model.as_ref().filter(|m| !m.pointer_known)?;
        Some(POINTER_WAIT.saturating_sub(mapped.elapsed()))
    }

    /// Commits an empty frame and waits until the compositor has shown it, so a screenshot taken
    /// next cannot catch the overlay.
    fn blank_out(&mut self, event_loop: &mut EventLoop<App>, qh: &QueueHandle<Self>) -> Result<()> {
        if self.mapped_at.is_none() {
            return Ok(());
        }
        self.blank = true;
        self.draw(qh);
        let deadline = Instant::now() + BLANK_WAIT;
        while self.frames_done < self.frames_requested && self.error.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            event_loop
                .dispatch(Some(left), self)
                .context("Wayland connection")?;
        }
        Ok(())
    }

    /// What follows every round of events.
    fn step(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        // What a handler just committed can be on its way while more is drawn. The event loop
        // reports any error.
        let _ = conn.flush();
        self.tick(qh);
        if self.wants_picture()
            && let Err(e) = self.freeze(conn, qh)
        {
            self.error = Some(e);
        }
        if self.keyboard_wait().is_some_and(|d| d.is_zero())
            && let Some(seat) = self.keyboard_seat.take()
        {
            // What was just drawn need not wait for this.
            if let Err(e) = conn.flush() {
                self.error = Some(anyhow::anyhow!("Wayland connection: {e}"));
            }
            self.set_up_keyboard(qh, &seat);
        }
    }

    /// How much longer to put off setting up the keyboard, while it is put off: until something
    /// is drawn, but not long, as the overlay already keeps keys from everything else.
    fn keyboard_wait(&self) -> Option<Duration> {
        self.keyboard_seat.as_ref()?;
        if self.marks.drawn.is_some() {
            return Some(Duration::ZERO);
        }
        Some(KEYBOARD_WAIT.saturating_sub(self.mapped_at?.elapsed()))
    }

    fn tick(&mut self, qh: &QueueHandle<Self>) {
        if self.pointer_wait().is_some_and(|d| d.is_zero())
            && let Some(m) = &mut self.model
        {
            // The compositor never said; the pointer is probably on another output.
            m.assume_pointer();
            self.dirty |= m.mode != Mode::Hint;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64().min(0.05);
        self.last_tick = now;
        if let Some(m) = self.model.as_mut().filter(|m| m.animating()) {
            let effects = m.tick(dt);
            self.apply(effects);
        }
        self.reclaim_pointer();
        if self.dirty && !self.frame_pending && self.done.is_none() {
            self.draw(qh);
        }
    }

    /// The overlay's output, or the only one there is.
    fn target_output(&self) -> Option<wl_output::WlOutput> {
        self.output.clone().or_else(|| {
            let mut outputs = self.outputs.outputs();
            match (outputs.next(), outputs.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        })
    }

    fn shape(&self, output: &wl_output::WlOutput) -> Option<Shape> {
        self.outputs
            .info(output)
            .map(|i| (i.transform, i.logical_size, i.scale_factor))
    }

    fn take_picture(&self, conn: &Connection, output: &wl_output::WlOutput) -> Result<Image> {
        let transform = self
            .shape(output)
            .map_or(wl_output::Transform::Normal, |s| s.0);
        capture::output(conn, &self.globals, &self.shm, output, transform)
    }

    /// Pick mode, its overlay ready for the picture, still lacks it.
    fn wants_picture(&self) -> bool {
        self.start == Start::Pick
            && self.frozen.is_none()
            && self.done.is_none()
            && self.error.is_none()
            && self.model.is_some()
            && (self.early.is_some() || self.mapped_at.is_some() && self.target_output().is_some())
    }

    /// Whether a picture is the size of its output's current mode, as far as that is known.
    fn fits(&self, raw: &capture::Frozen, output: &wl_output::WlOutput) -> bool {
        self.outputs
            .info(output)
            .and_then(|i| i.modes.iter().find(|m| m.current).map(|m| m.dimensions))
            .is_none_or(|mode| mode == raw.size())
    }

    /// Puts pick mode's picture on the overlay, taking it first if need be.
    fn freeze(&mut self, conn: &Connection, qh: &QueueHandle<Self>) -> Result<()> {
        let (raw, output) = match self.early.take() {
            Some((raw, output)) if self.fits(&raw, &output) => (raw, output),
            early => {
                // An early picture of an output that has since changed is no use. The overlay is
                // not up yet then, so another can be taken all the same.
                let output = early
                    .map(|(_, output)| output)
                    .or_else(|| self.target_output())
                    .context("no output to pick from")?;
                let raw = capture::freeze(conn, &self.globals, &self.shm, &output)?;
                trace("picture taken");
                (raw, output)
            }
        };
        let shape = self.shape(&output);
        let picture = raw.upright(shape.map_or(wl_output::Transform::Normal, |s| s.0));
        if let Some(m) = &mut self.model {
            m.set_pixels(picture.width, picture.height);
        }

        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(1);
        surface.set_buffer_transform(picture.buffer_transform());
        self.viewport
            .set_destination(self.width as i32, self.height as i32);
        surface.attach(Some(picture.buffer()), 0, 0);
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        // Whatever the picture's alpha channel holds, nothing below may show through.
        let all = Region::new(&self.compositor).context("creating an opaque region")?;
        all.add(0, 0, self.width as i32, self.height as i32);
        surface.set_opaque_region(Some(all.wl_region()));
        // Now the overlay may have the pointer.
        self.layer.set_input_region(None);

        self.output = Some(output.clone());
        self.frozen = Some(Frozen {
            picture,
            output,
            shape,
        });
        self.dirty = true;
        self.frame_pending = false;
        // The wait for the pointer starts here: the capture kept its report from being read.
        self.mapped_at = Some(Instant::now());
        // This commits the picture, and the frame callback it asks for also wakes the event loop
        // to handle whatever the capture read off the socket for it.
        self.tick(qh);
        self.find_pointer();
        Ok(())
    }

    /// Pick mode: has the compositor report where the pointer is, if it has not. A motion by
    /// nothing makes it look again at what is under the pointer.
    fn find_pointer(&self) {
        if self.frozen.is_some() && self.model.as_ref().is_some_and(|m| !m.pointer_known) {
            self.pointer_device.motion(self.time(), 0.0, 0.0);
            self.pointer_device.frame();
        }
    }

    fn set_up_keyboard(&mut self, qh: &QueueHandle<Self>, seat: &wl_seat::WlSeat) {
        let keyboard = match self.loop_handle.clone() {
            // Client-side key repeat: compositors seldom send repeats themselves.
            Some(handle) => self.seats.get_keyboard_with_repeat(
                qh,
                seat,
                None,
                handle,
                Box::new(|app: &mut App, _, event| app.repeat(event)),
            ),
            None => self.seats.get_keyboard(qh, seat, None),
        };
        match keyboard {
            Ok(k) => self.keyboard = Some(k),
            Err(e) => self.error = Some(anyhow::anyhow!("getting the keyboard: {e}")),
        }
    }

    /// The frozen picture no longer matches what is under the overlay.
    fn output_changed(&mut self) {
        self.error.get_or_insert_with(|| {
            anyhow::anyhow!("the output changed after its picture was taken")
        });
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        if self.model.is_none() || self.early.is_some() {
            return;
        }
        if self.frozen.is_none() && self.based != Some((self.width, self.height)) {
            if let Err(e) = self.draw_base() {
                self.error = Some(e);
                return;
            }
            if !self.blank {
                self.commit(qh);
                // The marks follow right behind, not held up by the wait for this frame.
                self.dirty = self.start != Start::Pick;
                self.frame_pending = false;
                return;
            }
        }
        if !self.scale_known && self.frozen.is_none() && !self.blank {
            return;
        }
        match self.draw_marks() {
            // Committing this would only make the first thing to draw, such as the cursor once the
            // pointer is reported, wait for a frame that shows nothing.
            Ok(false) if self.frozen.is_none() && !self.blank => self.dirty = false,
            Ok(_) => self.commit(qh),
            Err(e) => self.error = Some(e),
        }
    }

    /// Shows what was attached, and asks to hear when the next frame is due.
    fn commit(&mut self, qh: &QueueHandle<Self>) {
        let surface = self.layer.wl_surface();
        surface.frame(qh, surface.clone());
        self.layer.commit();
        trace("frame committed");
        self.dirty = false;
        self.frame_pending = true;
        self.frames_requested += 1;
        self.mapped_at.get_or_insert_with(Instant::now);
    }

    /// Puts the overlay up with nothing to see on it.
    fn draw_base(&mut self) -> Result<()> {
        let (buffer, bytes) = self
            .pool
            .create_buffer(1, 1, 4, wl_shm::Format::Argb8888)
            .context("allocating a buffer")?;
        bytes.fill(0);
        let surface = self.layer.wl_surface();
        self.viewport
            .set_destination(self.width as i32, self.height as i32);
        surface.damage_buffer(0, 0, 1, 1);
        buffer.attach_to(surface).context("attaching the buffer")?;
        self.based = Some((self.width, self.height));
        Ok(())
    }

    /// Draws all there is to see, which the overlay's next commit shows. False if there was
    /// nothing before and still is not.
    fn draw_marks(&mut self) -> Result<bool> {
        let Some(model) = &self.model else {
            return Ok(false);
        };
        let marks = &mut self.marks;
        let picture = self.frozen.as_ref().map(|f| &f.picture);
        let scale = self.scale.max(1) as u32;
        let (w, h) = picture.map_or((self.width * scale, self.height * scale), |p| {
            (p.width, p.height)
        });
        let logical = (self.width, self.height);
        let pixels = (w as i32, h as i32);
        let all = Damage {
            x0: 0,
            y0: 0,
            x1: pixels.0,
            y1: pixels.1,
        };
        let is_large = |area: Damage| area.pixels() * WHOLE_SHARE >= all.pixels();
        let row = w as usize * 4;
        if marks.size != (w, h) {
            // Fresh zeroed memory costs nothing until it is touched.
            marks.canvas = vec![0; row * h as usize];
            marks.on_canvas = None;
            marks.size = (w, h);
            marks.whole.clear();
            marks.whole_shown = false;
        }
        let density = w as f32 / logical.0.max(1) as f32;
        let (font, blank) = (&mut self.font, self.blank);
        // Draws on `bytes`, transparent but for `old`, and returns the box of what it then holds.
        let mut draw = |bytes: &mut [u8], old: Option<Damage>| -> Result<Option<Damage>> {
            let mut canvas = Canvas::new(bytes, w, h, density);
            if let Some(old) = old {
                canvas.clear(old);
            }
            canvas.assume_transparent();
            if !blank {
                crate::scene::draw(&mut canvas, font, model, picture)?;
            }
            Ok(canvas.drawn())
        };

        let before = marks.drawn.take();
        let free = marks
            .whole
            .iter()
            .position(|b| b.buffer.canvas(&mut self.pool).is_some());
        // With much on screen already there will be again: a buffer that is at hand is then drawn
        // on as it is, without the canvas and a copy.
        let index = if let Some(index) = free
            && marks.whole_shown
            && before.is_some_and(is_large)
        {
            let Whole { buffer, content } = &mut marks.whole[index];
            let bytes = buffer
                .canvas(&mut self.pool)
                .context("the buffer is in use")?;
            *content = draw(bytes, *content)?;
            marks.drawn = *content;
            index
        } else {
            marks.on_canvas = draw(&mut marks.canvas, marks.on_canvas)?;
            marks.drawn = marks.on_canvas;
            let Some(drawn) = marks.drawn else {
                if before.is_some() {
                    marks.whole_shown = false;
                    marks.surface.attach(None, 0, 0);
                    marks.surface.commit();
                }
                return Ok(before.is_some());
            };
            let Patch { area, x, y, w, h } = patch(drawn, pixels, logical);
            if !is_large(area) {
                let (buffer, bytes) = self
                    .pool
                    .create_buffer(
                        area.width(),
                        area.height(),
                        area.width() * 4,
                        wl_shm::Format::Argb8888,
                    )
                    .context("allocating a buffer")?;
                copy_area(&marks.canvas, row, area, bytes, area);
                marks.whole_shown = false;
                marks.show(&buffer, Some(area), area, (x, y, w, h))?;
                return Ok(true);
            }
            let index = match free {
                Some(index) => index,
                None => {
                    let (buffer, _) = self
                        .pool
                        .create_buffer(pixels.0, pixels.1, pixels.0 * 4, wl_shm::Format::Argb8888)
                        .context("allocating a buffer")?;
                    // Its memory may hold anything, so all of it is to be replaced.
                    marks.whole.push(Whole {
                        buffer,
                        content: Some(all),
                    });
                    marks.whole.len() - 1
                }
            };
            let Whole { buffer, content } = &mut marks.whole[index];
            let bytes = buffer
                .canvas(&mut self.pool)
                .context("the buffer is in use")?;
            if let Some(changed) = Damage::union(*content, Some(drawn)) {
                copy_area(&marks.canvas, row, changed, bytes, all);
            }
            *content = Some(drawn);
            index
        };
        // What was on screen before, and what is now.
        let damage = if marks.whole_shown {
            Damage::union(before, marks.drawn)
        } else {
            Some(all)
        };
        marks.whole_shown = true;
        let place = (0, 0, logical.0 as i32, logical.1 as i32);
        marks.show(&marks.whole[index].buffer, damage, all, place)?;
        Ok(true)
    }

    /// Takes the overlay off the screen and waits until the compositor has seen that.
    fn hide(&self, conn: &Connection) -> Result<()> {
        let surface = self.layer.wl_surface();
        surface.attach(None, 0, 0);
        surface.commit();
        conn.roundtrip().context("hiding the overlay")?;
        Ok(())
    }

    /// Ends the session: the exit code, and what is left to do, if anything.
    fn finish(self, conn: &Connection) -> Result<(i32, Option<Job>)> {
        match self.done {
            Some(Done::Exit { code, print }) => {
                if print {
                    let (x, y) = self.global_point();
                    println!("{x} {y}");
                }
                self.hide(conn)?;
                Ok((code, None))
            }
            Some(Done::Capture(area)) => {
                let (ox, oy) = self.origin();
                let geometry = format!(
                    "{},{} {}x{}",
                    (ox + area.x) as i64,
                    (oy + area.y) as i64,
                    area.w as i64,
                    area.h as i64
                );
                self.hide(conn)?;
                if self.oneshot {
                    println!("{geometry}");
                    return Ok((0, None));
                }
                let shot = self
                    .model
                    .as_ref()
                    .map(|m| m.config().screenshot.clone())
                    .unwrap_or_default();
                if !shot.command.is_empty() {
                    return Ok((0, Some(Job::Command(shot, geometry))));
                }
                // The overlay is off the screen by now.
                let output = self
                    .target_output()
                    .context("cannot tell which output the selection is on")?;
                let image = self.take_picture(conn, &output)?.crop(
                    area,
                    self.width as f64,
                    self.height as f64,
                );
                Ok((0, Some(Job::Save(shot, image))))
            }
            Some(Done::Pick(x, y)) => {
                self.hide(conn)?;
                let pick = self
                    .model
                    .as_ref()
                    .map(|m| m.config().pick.clone())
                    .unwrap_or_default();
                let rgb = self
                    .frozen
                    .as_ref()
                    .and_then(|f| f.picture.rgb(x as i64, y as i64))
                    .context("the picked pixel is outside the picture")?;
                let job = Job::Colour {
                    value: crate::pick::format(pick.format, rgb),
                    notify: pick.notify,
                    print: self.oneshot,
                };
                Ok((0, Some(job)))
            }
            None => Ok((0, None)),
        }
    }
}

/// A part of the picture in device pixels, and the same place on the overlay in logical ones.
#[derive(Debug, PartialEq)]
struct Patch {
    area: Damage,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// The part of a canvas of `pixels` to show for `drawn`, or all of it if that is not a whole number
/// of times the overlay's `logical` size.
///
/// It starts and ends on multiples of `ALIGN` with some room around `drawn`. A subsurface can only
/// be placed on whole logical pixels, and at a fractional scale most of those lie between two
/// pixels of the output, where the compositor would shift it or smear its edges.
fn patch(drawn: Damage, pixels: (i32, i32), logical: (u32, u32)) -> Patch {
    /// Whole output pixels at any scale in steps of a quarter, a fifth or a tenth.
    const ALIGN: i32 = 20;
    let logical = (logical.0.max(1) as i32, logical.1.max(1) as i32);
    let s = (pixels.0 / logical.0).max(1);
    let whole = (logical.0 * s, logical.1 * s) == pixels;
    let span = |from: i32, to: i32, end: i32| {
        if !whole {
            return (0, end);
        }
        let step = ALIGN * s;
        let first = (from - s).div_euclid(step) * ALIGN;
        let last = (to + s + step - 1).div_euclid(step) * ALIGN;
        (first.max(0), last.min(end))
    };
    let (x0, x1) = span(drawn.x0, drawn.x1, logical.0);
    let (y0, y1) = span(drawn.y0, drawn.y1, logical.1);
    let area = if whole {
        Damage {
            x0: x0 * s,
            y0: y0 * s,
            x1: x1 * s,
            y1: y1 * s,
        }
    } else {
        Damage {
            x0: 0,
            y0: 0,
            x1: pixels.0,
            y1: pixels.1,
        }
    };
    Patch {
        area,
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    }
}

/// Quotes a string for `sh`.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The name for a new screenshot, its directory made.
fn screenshot_file(shot: &Screenshot) -> Result<String> {
    let pattern = expand_home(&shot.file).to_string_lossy().into_owned();
    let mut file = String::new();
    // The pattern was checked when the config was read; this only guards against a panic.
    write!(file, "{}", chrono::Local::now().format(&pattern))
        .map_err(|_| anyhow::anyhow!("screenshot.file is not a valid strftime pattern"))?;
    if let Some(dir) = std::path::Path::new(&file).parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    Ok(file)
}

fn run_screenshot(shot: &Screenshot, geometry: &str) -> Result<()> {
    let file = screenshot_file(shot)?;
    let command = shot
        .command
        .replace("{geometry}", &quote(geometry))
        .replace("{file}", &quote(&file));
    let status = std::process::Command::new("sh")
        .args(["-c", &command])
        .status()
        .context("running the screenshot command")?;
    if !status.success() {
        bail!("screenshot command failed ({status}): {command}");
    }
    announce_screenshot(shot, &file);
    Ok(())
}

fn save_screenshot(shot: &Screenshot, image: Image) -> Result<()> {
    let file = screenshot_file(shot)?;
    std::fs::write(&file, image.png()?).with_context(|| format!("writing {file}"))?;
    announce_screenshot(shot, &file);
    Ok(())
}

fn announce_screenshot(shot: &Screenshot, file: &str) {
    if shot.notify {
        notify("1000", "Screenshot taken", file);
    }
    println!("{file}");
}

/// A desktop notification, if there is a notify-send to send it.
fn notify(millis: &str, summary: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args(["-t", millis, summary, body])
        .status();
}

/// Prints the picked colour, or puts it on the clipboard.
fn hand_over(value: &str, announce: bool, print: bool) -> Result<()> {
    if print {
        println!("{value}");
        return Ok(());
    }
    // wl-copy leaves a process behind to serve the clipboard. It must not hold our output open, or
    // a caller reading it would wait until the clipboard changes.
    let mut child = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("running wl-copy (from wl-clipboard) to copy {value}"))?;
    let written = child
        .stdin
        .take()
        .map(|mut stdin| std::io::Write::write_all(&mut stdin, value.as_bytes()));
    let status = child.wait().context("waiting for wl-copy")?;
    if !status.success() {
        bail!("wl-copy failed ({status}) to copy {value}");
    }
    if let Some(Err(e)) = written {
        return Err(e).with_context(|| format!("sending {value} to wl-copy"));
    }
    if announce {
        notify("2000", "Colour copied", value);
    }
    Ok(())
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if surface != self.layer.wl_surface() {
            return;
        }
        self.scale_known = true;
        if factor != self.scale {
            self.scale = factor;
            if self.frozen.is_some() {
                // The picture is drawn at its own size, whatever the scale.
                return;
            }
            self.dirty = true;
            self.frame_pending = false;
            self.tick(qh);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        self.frames_done += 1;
        // The compositor has had its chance to name another scale.
        self.scale_known = true;
        // The compositor may have looked before the picture was up: it first waits for the card to
        // finish drawing that. By now it is.
        self.find_pointer();
        if self.dirty && self.done.is_none() {
            self.draw(qh);
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if self.frozen.as_ref().is_some_and(|f| f.output != *output) {
            self.output_changed();
        }
        self.output = Some(output.clone());
        if !self.scale_known
            && let Some(info) = self.outputs.info(output)
        {
            self.scale = info.scale_factor;
            self.scale_known = true;
        }
        self.flush_warp();
        self.find_pointer();
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let shape = self.shape(&output);
        if self
            .frozen
            .as_ref()
            .is_some_and(|f| f.output == output && f.shape != shape)
        {
            self.output_changed();
        }
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.frozen.as_ref().is_some_and(|f| f.output == output) {
            self.output_changed();
        }
        if self.output.as_ref() == Some(&output) {
            self.output = None;
        }
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        // The compositor took the overlay away, for instance because its output went away.
        if self.frozen.is_some() {
            self.output_changed();
        }
        self.done.get_or_insert(Done::Exit {
            code: 0,
            print: false,
        });
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (w, h) = configure.new_size;
        trace("configured");
        if w == 0 || h == 0 {
            self.error = Some(anyhow::anyhow!("the compositor gave the overlay no size"));
            return;
        }
        if self.frozen.is_some() && (w, h) != (self.width, self.height) {
            self.output_changed();
            return;
        }
        if self.model.is_some() && (w, h) == (self.width, self.height) {
            // Compositors repeat themselves at startup, and each redraw would hold up the next.
            return;
        }
        (self.width, self.height) = (w, h);
        if !self.scale_known {
            // With one scale on every output, which one the overlay is on does not matter.
            let mut scales = self
                .outputs
                .outputs()
                .map(|o| self.outputs.info(&o).map(|i| i.scale_factor));
            if let Some(Some(first)) = scales.next()
                && scales.all(|s| s == Some(first))
            {
                self.scale = first;
                self.scale_known = true;
            }
        }
        match &mut self.model {
            Some(m) => m.resize(w as f64, h as f64),
            None => {
                let config = self.config.take().expect("the config is used once");
                match Model::new(
                    config,
                    self.start,
                    self.oneshot,
                    w as f64,
                    h as f64,
                    self.entered_at,
                ) {
                    Ok(m) => {
                        // Grid start puts the pointer in the middle. The compositor's reports of
                        // where the pointer was would only pull it back until the move lands.
                        self.pending_warp = self.start == Start::Grid;
                        self.tracking |= self.pending_warp;
                        self.model = Some(m);
                        // The move needs the overlay's place in the layout. With one output that
                        // is known now; otherwise it waits for surface enter.
                        if self.pending_warp && self.output.is_none() {
                            let mut outputs = self.outputs.outputs();
                            if let (Some(only), None) = (outputs.next(), outputs.next()) {
                                self.output = Some(only);
                            }
                        }
                        if self.output.is_some() {
                            self.flush_warp();
                        }
                    }
                    Err(e) => {
                        self.error = Some(e);
                        return;
                    }
                }
            }
        }
        self.dirty = true;
        self.frame_pending = false;
        self.tick(qh);
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            // Compiling the keymap takes several milliseconds; what there is to see goes first.
            self.keyboard_seat.get_or_insert_with(|| seat.clone());
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            // Only to learn where the real pointer is when the overlay appears.
            if let Ok(p) = self.seats.get_pointer(qh, &seat) {
                self.pointer = Some(p);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            self.keyboard_seat.take_if(|s| *s == seat);
        }
        if capability == Capability::Keyboard
            && let Some(k) = self.keyboard.take()
        {
            k.release();
        }
        if capability == Capability::Pointer
            && let Some(p) = self.pointer.take()
        {
            p.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        trace("keyboard focus");
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(m) = &mut self.model {
            m.release_all();
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let stroke = crate::keys::Stroke::from_event(event.keysym, &self.mods);
        if debug_start().is_some() {
            eprintln!(
                "warpr: key {:?} mods {:?} -> {stroke:?}",
                event.keysym, self.mods
            );
        }
        let Some(stroke) = stroke else { return };
        let Some(m) = &mut self.model else { return };
        if !m.ready() {
            // Only exiting works until the picture is there, and the pointer stays untracked.
            let effects = m.press(event.raw_code, stroke);
            self.apply(effects);
            self.tick(qh);
            return;
        }
        if !m.pointer_known {
            // A key before the compositor reported the pointer: go with the guess from here on.
            m.assume_pointer();
            self.dirty |= m.mode != Mode::Hint;
        }
        let was_idle = !m.animating();
        let effects = m.press(event.raw_code, stroke);
        if was_idle {
            // The time spent idle is not movement.
            self.last_tick = Instant::now();
        }
        self.tracking = true;
        // In case surface enter never came: the startup move goes out before the key's own.
        self.flush_warp();
        self.apply(effects);
        self.tick(qh);
    }

    /// A repeat the compositor sent itself (wl_keyboard v10).
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.repeat(event);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if let Some(m) = &mut self.model {
            m.release(event.raw_code);
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.mods = modifiers;
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            if let PointerEventKind::Enter { serial } = event.kind {
                // No cursor while the pointer is over the overlay: warpr draws its own marks.
                pointer.set_cursor(serial, None, 0, 0);
            }
            if self.tracking {
                continue;
            }
            if let PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } = event.kind {
                let (x, y) = event.position;
                match &mut self.model {
                    Some(m) => {
                        m.set_pointer(x, y);
                        // Hint labels do not depend on the pointer.
                        self.dirty |= m.mode != Mode::Hint;
                    }
                    None => self.entered_at = Some((x, y)),
                }
            }
        }
        self.tick(qh);
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerManagerV1,
        _: <ZwlrVirtualPointerManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerV1,
        _: <ZwlrVirtualPointerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: <WpViewporter as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: <WpViewport as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_subcompositor!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_layer!(App);
delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_are_aligned_with_room_around() {
        let at = |x0, y0, x1, y1| Damage { x0, y0, x1, y1 };
        let p = patch(at(83, 43, 118, 77), (2880, 1800), (1440, 900));
        assert_eq!((p.x, p.y, p.w, p.h), (40, 20, 20, 20));
        assert_eq!(p.area, at(80, 40, 120, 80));
        // What touches a multiple gets the next step too.
        let p = patch(at(80, 40, 120, 80), (2880, 1800), (1440, 900));
        assert_eq!((p.x, p.y, p.w, p.h), (20, 0, 60, 60));
        // The output's edges are the limit.
        let p = patch(at(0, 0, 1366, 768), (1366, 768), (1366, 768));
        assert_eq!((p.x, p.y, p.w, p.h), (0, 0, 1366, 768));
        assert_eq!(p.area, at(0, 0, 1366, 768));
    }

    #[test]
    fn a_patch_is_everything_at_a_fractional_scale() {
        let drawn = Damage {
            x0: 3,
            y0: 4,
            x1: 8,
            y1: 9,
        };
        let p = patch(drawn, (1920, 1080), (1280, 720));
        assert_eq!((p.x, p.y, p.w, p.h), (0, 0, 1280, 720));
        assert_eq!((p.area.width(), p.area.height()), (1920, 1080));
    }
}
