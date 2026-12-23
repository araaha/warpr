//! The Wayland side: a full-screen layer-shell overlay that takes the keyboard, and a wlr
//! virtual pointer that moves, clicks and scrolls.
//!
//! For `--pick` the overlay first maps transparent, then takes a picture of its output and shows
//! that, one buffer pixel to one output pixel.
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
    delegate_registry, delegate_seat, delegate_shm,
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
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::capture::{self, Image};
use crate::config::{Config, Screenshot, expand_home};
use crate::model::{Area, Effect, Mode, Model, Start};
use crate::render::{Canvas, Damage, LazyFont};

/// Absolute pointer positions are sent in units this many times finer than a logical pixel, so
/// slow movement on a scaled output is not rounded away.
const SUBPIXEL: f64 = 16.0;

/// How long to wait for the compositor to say where the pointer is before drawing at a guess.
const POINTER_WAIT: Duration = Duration::from_millis(100);

/// The longest to wait for the compositor to show the cleared overlay before a screenshot.
const BLANK_WAIT: Duration = Duration::from_millis(150);

/// A shm buffer and the box of it that holds something other than transparency.
struct Slot {
    buffer: Buffer,
    content: Option<Damage>,
}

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
    image: Image,
    output: wl_output::WlOutput,
    shape: Option<Shape>,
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
    buffers: Vec<Slot>,
    /// What the buffer the compositor has now shows, for working out what the next one changes.
    shown: Option<Damage>,
    /// The next frame must be damaged whole (the first frame, or after a resize).
    full_damage: bool,
    pointer_device: ZwlrVirtualPointerV1,
    /// Pick mode only: shows a buffer of the picture's size at the surface's size.
    viewport: Option<WpViewport>,
    frozen: Option<Frozen>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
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
    let (globals, queue) = registry_queue_init::<App>(&conn).context("reading Wayland globals")?;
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
    let viewporter: Option<WpViewporter> = (start == Start::Pick)
        .then(|| globals.bind(&qh, 1..=1, ()))
        .transpose()
        .context("the compositor has no wp_viewporter, which --pick needs")?;

    let surface = compositor.create_surface(&qh);
    let viewport = viewporter.map(|v| v.get_viewport(&surface, &qh, ()));
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("warpr"), None);
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    if start == Start::Pick {
        // Taking the pointer now would end hover effects before they are in the picture.
        let empty = Region::new(&compositor).context("creating an input region")?;
        layer.set_input_region(Some(empty.wl_region()));
    }
    layer.commit();
    trace("globals bound, surface committed");

    let pool = SlotPool::new(1 << 20, &shm).context("creating the shared memory pool")?;
    let now = Instant::now();
    let registry = RegistryState::new(&globals);
    let outputs = OutputState::new(&globals, &qh);
    let mut app = App {
        globals,
        registry,
        seats,
        outputs,
        compositor,
        shm,
        layer,
        pool,
        buffers: Vec::new(),
        shown: None,
        full_damage: true,
        pointer_device,
        viewport,
        frozen: None,
        keyboard: None,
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
    WaylandSource::new(conn.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("watching the Wayland socket: {}", e.error))?;

    while app.done.is_none() && app.error.is_none() {
        let animate = app
            .model
            .as_ref()
            .is_some_and(Model::animating)
            .then(|| Duration::from_millis(4));
        let timeout = match (animate, app.pointer_wait()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        event_loop
            .dispatch(timeout, &mut app)
            .context("Wayland connection")?;
        app.tick(&qh);
        if app.wants_picture()
            && let Err(e) = app.freeze(&conn, &qh)
        {
            app.error = Some(e);
        }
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

    /// Pick mode, with its transparent frame up and its output known, still lacks the picture.
    fn wants_picture(&self) -> bool {
        self.start == Start::Pick
            && self.frozen.is_none()
            && self.done.is_none()
            && self.error.is_none()
            && self.mapped_at.is_some()
            && self.target_output().is_some()
    }

    /// Takes pick mode's picture and puts it on the overlay.
    fn freeze(&mut self, conn: &Connection, qh: &QueueHandle<Self>) -> Result<()> {
        let output = self.target_output().context("no output to pick from")?;
        let image = self.take_picture(conn, &output)?;
        trace("picture taken");
        if let Some(m) = &mut self.model {
            m.set_pixels(image.width, image.height);
        }
        let shape = self.shape(&output);
        self.output = Some(output.clone());
        self.frozen = Some(Frozen {
            image,
            output,
            shape,
        });
        // The transparent frame's buffers hold no background, whatever their size.
        self.buffers.clear();
        self.full_damage = true;
        self.dirty = true;
        self.frame_pending = false;
        // The wait for the pointer starts over: the capture kept its report from being read.
        self.mapped_at = Some(Instant::now());
        // Now the overlay may have the pointer; the draw's commit applies this.
        self.layer.set_input_region(None);
        // This draws, and the frame callback it asks for also wakes the event loop to handle
        // whatever the capture read off the socket for it.
        self.tick(qh);
        // A motion by nothing makes the compositor look again at what is under the pointer, and
        // so report where it is.
        self.pointer_device.motion(self.time(), 0.0, 0.0);
        self.pointer_device.frame();
        Ok(())
    }

    /// The frozen picture no longer matches what is under the overlay.
    fn output_changed(&mut self) {
        self.error.get_or_insert_with(|| {
            anyhow::anyhow!("the output changed after its picture was taken")
        });
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let Some(model) = &self.model else { return };
        // With a picture, the buffer is exactly its size and the viewport fits it to the surface.
        let (w, h, scale, density) = match &self.frozen {
            Some(f) => (
                f.image.width as i32,
                f.image.height as i32,
                1,
                f.image.width as f32 / self.width.max(1) as f32,
            ),
            None => {
                let scale = self.scale.max(1);
                (
                    self.width as i32 * scale,
                    self.height as i32 * scale,
                    scale,
                    scale as f32,
                )
            }
        };
        if w <= 0 || h <= 0 {
            return;
        }
        let background = self.frozen.as_ref().map(|f| &f.image);
        let stride = w * 4;
        if self
            .buffers
            .first()
            .is_some_and(|s| s.buffer.height() != h || s.buffer.stride() != stride)
        {
            self.buffers.clear();
            self.full_damage = true;
        }
        let free = self
            .buffers
            .iter()
            .position(|s| s.buffer.canvas(&mut self.pool).is_some());
        let index = match free {
            Some(i) => i,
            None => match self
                .pool
                .create_buffer(w, h, stride, wl_shm::Format::Argb8888)
            {
                Ok((buffer, bytes)) => {
                    // Pool memory may hold an old frame: fill or clear all of it the first time.
                    let content = match background {
                        Some(image) => {
                            bytes[..image.data.len()].copy_from_slice(&image.data);
                            None
                        }
                        None => Damage::full(w, h),
                    };
                    self.buffers.push(Slot { buffer, content });
                    self.buffers.len() - 1
                }
                Err(e) => {
                    self.error = Some(anyhow::anyhow!("allocating a {w}×{h} buffer: {e}"));
                    return;
                }
            },
        };
        let slot = &mut self.buffers[index];
        let Some(bytes) = slot.buffer.canvas(&mut self.pool) else {
            return;
        };
        let mut canvas = Canvas::new(bytes, w as u32, h as u32, density);
        match background {
            Some(image) => {
                if let Some(old) = slot.content {
                    canvas.restore(old, &image.data);
                }
            }
            None => {
                if let Some(old) = slot.content {
                    canvas.clear(old);
                }
                // Each buffer is cleared whole when it is made, and of what it showed before
                // each frame.
                canvas.assume_transparent();
            }
        }
        if !self.blank
            && let Err(e) = crate::scene::draw(&mut canvas, &mut self.font, model, background)
        {
            self.error = Some(e);
            return;
        }
        let drawn = canvas.drawn();
        slot.content = drawn;
        // What changed since the buffer on screen: what it showed and what this one shows.
        let damage = if self.full_damage {
            Damage::full(w, h)
        } else {
            Damage::union(self.shown, drawn)
        };

        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(scale);
        if self.frozen.is_some()
            && let Some(viewport) = &self.viewport
        {
            viewport.set_destination(self.width as i32, self.height as i32);
        }
        if let Some(d) = damage {
            surface.damage_buffer(d.x0, d.y0, d.width(), d.height());
        }
        surface.frame(qh, surface.clone());
        if let Err(e) = self.buffers[index].buffer.attach_to(surface) {
            self.error = Some(anyhow::anyhow!("attaching the buffer: {e}"));
            return;
        }
        self.layer.commit();
        trace("frame committed");
        self.shown = drawn;
        self.full_damage = false;
        self.dirty = false;
        self.frame_pending = true;
        self.frames_requested += 1;
        self.mapped_at.get_or_insert_with(Instant::now);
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
                    .and_then(|f| f.image.rgb(x as i64, y as i64))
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
        _: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if factor != self.scale {
            self.scale = factor;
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
        self.flush_warp();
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
        (self.width, self.height) = (w, h);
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
            let keyboard = match self.loop_handle.clone() {
                // Client-side key repeat: compositors seldom send repeats themselves.
                Some(handle) => self.seats.get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    handle,
                    Box::new(|app: &mut App, _, event| app.repeat(event)),
                ),
                None => self.seats.get_keyboard(qh, &seat, None),
            };
            match keyboard {
                Ok(k) => self.keyboard = Some(k),
                Err(e) => self.error = Some(anyhow::anyhow!("getting the keyboard: {e}")),
            }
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
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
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
