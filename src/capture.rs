//! Pictures of an output through wlr-screencopy: what `--pick` freezes and screenshot mode saves.
//!
//! Screenshots are copied through shared memory into an [`Image`]. `--pick` instead keeps the very
//! buffer the compositor filled, as a [`Picture`], and shows that: no pixel is copied by warpr. The
//! buffer is graphics memory where possible, which the compositor fills in a few milliseconds
//! rather than the tens it needs to read a whole output back into shared memory.
//!
//! A capture runs on an event queue of its own with a deadline, so a compositor that never
//! answers cannot leave warpr hanging on to the keyboard.

use std::cell::{OnceCell, RefCell};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use drm::buffer::{Buffer as _, DrmFourcc};
use drm::control::{Device as _, dumbbuffer::DumbMapping};
use smithay_client_toolkit::reexports::protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use smithay_client_toolkit::shm::{Shm, raw::RawPool};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, event_created_child,
    globals::GlobalList,
    protocol::{wl_buffer, wl_output, wl_output::Transform, wl_shm},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use crate::model::Area;

/// The longest to wait for the compositor to hand over a picture.
const TIMEOUT: Duration = Duration::from_secs(2);

const MISSING: &str = "the compositor has no wlr-screencopy (zwlr_screencopy_manager_v1), \
                       which --pick and screenshots need";

/// An upright, opaque picture: rows of B, G, R, A, as the overlay's buffers hold them.
#[derive(Debug, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Image {
    /// The part `area` of an output `width` by `height` logical pixels that this is a picture of,
    /// at the picture's own resolution. At least a pixel each way.
    pub fn crop(&self, area: Area, width: f64, height: f64) -> Image {
        let span = |start: f64, len: f64, logical: f64, pixels: u32| {
            let scale = pixels as f64 / logical.max(1.0);
            let a = ((start * scale).round().max(0.0) as u32).min(pixels.saturating_sub(1));
            let b = (((start + len) * scale).round().max(0.0) as u32).clamp(a + 1, pixels);
            (a as usize, b as usize)
        };
        let (x0, x1) = span(area.x, area.w, width, self.width);
        let (y0, y1) = span(area.y, area.h, height, self.height);
        let stride = self.width as usize * 4;
        let mut data = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
        for row in y0..y1 {
            data.extend_from_slice(&self.data[row * stride + x0 * 4..row * stride + x1 * 4]);
        }
        Image {
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
            data,
        }
    }

    pub fn png(mut self) -> Result<Vec<u8>> {
        for px in self.data.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let size = tiny_skia::IntSize::from_wh(self.width, self.height)
            .context("the picture has no size")?;
        tiny_skia::Pixmap::from_vec(self.data, size)
            .context("the picture does not match its size")?
            .encode_png()
            .context("encoding the PNG")
    }
}

/// How the compositor laid out the frame it copied.
#[derive(Clone, Copy, Debug)]
struct Frame {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

fn bytes_per_pixel(format: wl_shm::Format) -> Option<u32> {
    use wl_shm::Format as F;
    match format {
        F::Argb8888
        | F::Xrgb8888
        | F::Abgr8888
        | F::Xbgr8888
        | F::Argb2101010
        | F::Xrgb2101010
        | F::Abgr2101010
        | F::Xbgr2101010 => Some(4),
        F::Rgb888 | F::Bgr888 => Some(3),
        _ => None,
    }
}

/// One pixel of a format `bytes_per_pixel` knows, as B, G, R, A.
fn bgra(format: wl_shm::Format, p: &[u8]) -> [u8; 4] {
    use wl_shm::Format as F;
    let ten = |shift: u32| {
        let word = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
        ((word >> shift) >> 2) as u8
    };
    match format {
        F::Abgr8888 | F::Xbgr8888 | F::Bgr888 => [p[2], p[1], p[0], 255],
        F::Argb2101010 | F::Xrgb2101010 => [ten(0), ten(10), ten(20), 255],
        F::Abgr2101010 | F::Xbgr2101010 => [ten(20), ten(10), ten(0), 255],
        // Argb8888, Xrgb8888 and Rgb888 already start with blue.
        _ => [p[0], p[1], p[2], 255],
    }
}

/// Appends a row of 4-byte pixels to `out` as B, G, R, A. Kept free of per-pixel branches so that
/// it vectorises: a picture has millions of pixels and the user is waiting for it.
fn push_row(format: wl_shm::Format, row: &[u8], out: &mut Vec<u8>) {
    use wl_shm::Format as F;
    let pixels = row.as_chunks::<4>().0;
    match format {
        F::Argb8888 | F::Xrgb8888 => {
            out.extend(pixels.iter().flat_map(|&[b, g, r, _]| [b, g, r, 255]));
        }
        F::Abgr8888 | F::Xbgr8888 => {
            out.extend(pixels.iter().flat_map(|&[r, g, b, _]| [b, g, r, 255]));
        }
        _ => out.extend(pixels.iter().flat_map(|p| bgra(format, p))),
    }
}

/// Where the pixel `u, v` of the upright picture is in a frame `w` by `h` of an output with
/// `transform`; the directions are grim's.
fn source(
    transform: Transform,
    y_invert: bool,
    (w, h): (usize, usize),
    (u, v): (usize, usize),
) -> (usize, usize) {
    use Transform as T;
    let (x, y) = match transform {
        T::_90 => (v, h - 1 - u),
        T::_180 => (w - 1 - u, h - 1 - v),
        T::_270 => (w - 1 - v, u),
        T::Flipped => (w - 1 - u, v),
        T::Flipped90 => (v, u),
        T::Flipped180 => (u, h - 1 - v),
        T::Flipped270 => (w - 1 - v, h - 1 - u),
        _ => (u, v),
    };
    (x, if y_invert { h - 1 - y } else { y })
}

fn turned(transform: Transform) -> bool {
    use Transform as T;
    matches!(transform, T::_90 | T::_270 | T::Flipped90 | T::Flipped270)
}

/// The transform a frame of an output with `transform` has if its rows are also upside down.
fn with_y_invert(transform: Transform) -> Transform {
    use Transform as T;
    match transform {
        T::_90 => T::Flipped90,
        T::_180 => T::Flipped,
        T::_270 => T::Flipped270,
        T::Flipped => T::_180,
        T::Flipped90 => T::_90,
        T::Flipped180 => T::Normal,
        T::Flipped270 => T::_270,
        _ => T::Flipped180,
    }
}

/// Turns a copied frame into the picture as the user sees it on an output with `transform`.
fn convert(bytes: &[u8], frame: Frame, y_invert: bool, transform: Transform) -> Result<Image> {
    let Frame {
        format,
        width,
        height,
        stride,
    } = frame;
    let bpp = bytes_per_pixel(format)
        .with_context(|| format!("unsupported screencopy format {format:?}"))?
        as usize;
    let (w, h, stride) = (width as usize, height as usize, stride as usize);
    if w == 0 || h == 0 || stride < w * bpp || bytes.len() < stride * (h - 1) + w * bpp {
        bail!("the compositor sent a malformed frame ({width}×{height}, stride {stride})");
    }
    use Transform as T;
    let (out_w, out_h) = if turned(transform) { (h, w) } else { (w, h) };
    let mut data = Vec::with_capacity(out_w * out_h * 4);
    for v in 0..out_h {
        if transform == T::Normal && bpp == 4 {
            let start = if y_invert { h - 1 - v } else { v } * stride;
            push_row(format, &bytes[start..start + w * 4], &mut data);
            continue;
        }
        for u in 0..out_w {
            let (x, y) = source(transform, y_invert, (w, h), (u, v));
            data.extend_from_slice(&bgra(format, &bytes[y * stride + x * bpp..]));
        }
    }
    Ok(Image {
        width: out_w as u32,
        height: out_h as u32,
        data,
    })
}

/// Graphics memory that the compositor can fill and show, and warpr can read.
struct Dumb {
    map: DumbMapping<'static>,
    fd: OwnedFd,
    stride: u32,
    /// The compositor's drawing into it has finished.
    finished: OnceCell<()>,
}

/// A graphics card's node, for making a buffer on it.
struct Card(std::fs::File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for Card {}
impl drm::control::Device for Card {}

impl Dumb {
    /// Makes a linear buffer on the first card that lets warpr. These "dumb" buffers exist on every
    /// card that drives a display and, unlike libgbm's, need no graphics driver loaded first,
    /// which alone takes longer than a capture.
    fn new(width: u32, height: u32) -> Option<Self> {
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("card"))
            .map(|e| e.path())
            .collect();
        nodes.sort();
        nodes.iter().find_map(|node| {
            let file = std::fs::File::options()
                .read(true)
                .write(true)
                .open(node)
                .ok()?;
            let card = Card(file);
            // Opening a card that no compositor holds right now makes warpr its master, which could
            // keep one from taking it. Fails, as it should, when warpr is not.
            let _ = drm::Device::release_master_lock(&card);
            // The format is only noted down by the crate: all that counts is 32 bits a pixel.
            let buffer = card
                .create_dumb_buffer((width, height), DrmFourcc::Xrgb8888, 32)
                .ok()?;
            let stride = buffer.pitch();
            let fd = card
                .buffer_to_prime_fd(buffer.handle(), drm::CLOEXEC | drm::RDWR)
                .ok()?;
            // The mapping borrows this description, of a few bytes, for as long as it lives. The
            // card itself need not stay open.
            let map = card.map_dumb_buffer(Box::leak(Box::new(buffer))).ok()?;
            Some(Self {
                map,
                fd,
                stride,
                finished: OnceCell::new(),
            })
        })
    }

    fn bytes(&self) -> &[u8] {
        self.finished.get_or_init(|| {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            // The compositor reports a frame ready once the card has been told to draw it. The
            // buffer polls readable when that is done.
            let limit = Timespec {
                tv_sec: 0,
                tv_nsec: 500_000_000,
            };
            let _ = poll(&mut [PollFd::new(&self.fd, PollFlags::IN)], Some(&limit));
        });
        &self.map
    }
}

enum Memory {
    Shm(RefCell<RawPool>),
    Dumb(Dumb),
}

/// A frame as the compositor copied it, and the buffer it is in.
struct Raw {
    memory: Memory,
    buffer: wl_buffer::WlBuffer,
    frame: Frame,
    y_invert: bool,
}

impl Raw {
    fn read<T>(&self, f: impl FnOnce(&[u8]) -> T) -> T {
        match &self.memory {
            Memory::Shm(pool) => f(pool.borrow_mut().mmap()),
            Memory::Dumb(dumb) => f(dumb.bytes()),
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

/// An output frozen in the buffer the compositor copied it to, for showing as it is.
pub struct Picture {
    raw: Raw,
    transform: Transform,
    /// The size upright, in device pixels.
    pub width: u32,
    pub height: u32,
}

impl Picture {
    pub fn buffer(&self) -> &wl_buffer::WlBuffer {
        &self.raw.buffer
    }

    /// The transform that a surface showing the buffer must declare for it to be upright.
    pub fn buffer_transform(&self) -> Transform {
        if self.raw.y_invert {
            with_y_invert(self.transform)
        } else {
            self.transform
        }
    }

    /// The red, green and blue of the upright pixel at `x, y`, if that is inside the picture.
    pub fn rgb(&self, x: i64, y: i64) -> Option<(u8, u8, u8)> {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return None;
        }
        let Frame {
            format,
            width,
            height,
            stride,
        } = self.raw.frame;
        let (x, y) = source(
            self.transform,
            self.raw.y_invert,
            (width as usize, height as usize),
            (x as usize, y as usize),
        );
        let bpp = bytes_per_pixel(format)? as usize;
        let at = y * stride as usize + x * bpp;
        self.raw.read(|bytes| {
            let [b, g, r, _] = bgra(format, bytes.get(at..at + bpp)?);
            Some((r, g, b))
        })
    }
}

/// A capture for a [`Picture`], before its output's transform is known.
pub struct Frozen(Raw);

impl Frozen {
    /// The size as the output scans it out, before any transform.
    pub fn size(&self) -> (i32, i32) {
        (self.0.frame.width as i32, self.0.frame.height as i32)
    }

    pub fn upright(self, transform: Transform) -> Picture {
        let Frame { width, height, .. } = self.0.frame;
        let (width, height) = if turned(transform) {
            (height, width)
        } else {
            (width, height)
        };
        Picture {
            raw: self.0,
            transform,
            width,
            height,
        }
    }
}

struct State {
    /// The layout to use with shared memory.
    frame: Option<Frame>,
    /// The layout to use with graphics memory, its stride still to be found.
    dmabuf: Option<Frame>,
    /// Every layout has been offered.
    offered: bool,
    /// Whether the compositor took the graphics memory, once it has said.
    imported: Option<Option<wl_buffer::WlBuffer>>,
    y_invert: bool,
    /// Some once the capture has ended, well or not.
    result: Option<Result<()>>,
}

/// The 32-bit formats have the same codes in wl_shm and in DRM, all but the first two.
fn shm_format(fourcc: u32) -> Option<wl_shm::Format> {
    let format = match DrmFourcc::try_from(fourcc) {
        Ok(DrmFourcc::Argb8888) => wl_shm::Format::Argb8888,
        Ok(DrmFourcc::Xrgb8888) => wl_shm::Format::Xrgb8888,
        _ => wl_shm::Format::try_from(fourcc).ok()?,
    };
    (bytes_per_pixel(format) == Some(4)).then_some(format)
}

/// The DRM code of a format from `shm_format`.
fn fourcc(format: wl_shm::Format) -> u32 {
    match format {
        wl_shm::Format::Argb8888 => DrmFourcc::Argb8888 as u32,
        wl_shm::Format::Xrgb8888 => DrmFourcc::Xrgb8888 as u32,
        other => other.into(),
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: <ZwpLinuxDmabufV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_buffer_params_v1::Event;
        match event {
            Event::Created { buffer } => state.imported = Some(Some(buffer)),
            Event::Failed => state.imported = Some(None),
            _ => {}
        }
    }

    event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, ()),
    ]);
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrScreencopyManagerV1,
        _: <ZwlrScreencopyManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::{Event, Flags};
        match event {
            Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(format) = format
                    && bytes_per_pixel(format).is_some()
                    && state.frame.is_none()
                {
                    state.frame = Some(Frame {
                        format,
                        width,
                        height,
                        stride,
                    });
                }
                // Before version 3 this is the only offer.
                state.offered |= proxy.version() < 3;
            }
            Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                state.dmabuf = shm_format(format).map(|format| Frame {
                    format,
                    width,
                    height,
                    stride: 0,
                });
            }
            Event::BufferDone => state.offered = true,
            Event::Flags { flags } => {
                state.y_invert = matches!(flags, WEnum::Value(f) if f.contains(Flags::YInvert));
            }
            Event::Ready { .. } => state.result = Some(Ok(())),
            Event::Failed => {
                state.result = Some(Err(anyhow!("the compositor failed to capture the output")));
            }
            _ => {}
        }
    }
}

/// Fails, with the reason, if the compositor cannot take pictures.
pub fn require(globals: &GlobalList) -> Result<()> {
    let name = ZwlrScreencopyManagerV1::interface().name;
    let found = globals
        .contents()
        .with_list(|list| list.iter().any(|g| g.interface == name));
    if !found {
        bail!("{MISSING}");
    }
    Ok(())
}

/// Takes a picture of the whole of `output`, without the cursor.
pub fn output(
    conn: &Connection,
    globals: &GlobalList,
    shm: &Shm,
    output: &wl_output::WlOutput,
    transform: Transform,
) -> Result<Image> {
    let raw = capture(conn, globals, shm, output, false, Instant::now() + TIMEOUT)?;
    raw.read(|bytes| convert(bytes, raw.frame, raw.y_invert, transform))
}

/// Captures the whole of `output`, without the cursor, for showing it frozen.
pub fn freeze(
    conn: &Connection,
    globals: &GlobalList,
    shm: &Shm,
    output: &wl_output::WlOutput,
) -> Result<Frozen> {
    // Reading much of the graphics memory is slow, but here only a lens full is ever read.
    let deadline = Instant::now() + TIMEOUT;
    capture(conn, globals, shm, output, true, deadline)
        .or_else(|_| capture(conn, globals, shm, output, false, deadline))
        .map(Frozen)
}

/// Captures into graphics memory, if `graphics` and that can be had, or shared memory.
fn capture(
    conn: &Connection,
    globals: &GlobalList,
    shm: &Shm,
    output: &wl_output::WlOutput,
    graphics: bool,
    deadline: Instant,
) -> Result<Raw> {
    let queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let manager: ZwlrScreencopyManagerV1 = globals.bind(&qh, 1..=3, ()).context(MISSING)?;
    let mut state = State {
        frame: None,
        dmabuf: None,
        offered: false,
        imported: None,
        y_invert: false,
        result: None,
    };
    let mut event_loop: EventLoop<State> =
        EventLoop::try_new().context("creating the event loop")?;
    WaylandSource::new(conn.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow!("watching the Wayland socket: {}", e.error))?;
    let mut wait = |state: &mut State, until: fn(&State) -> bool| -> Result<()> {
        while !until(state) {
            if let Some(Err(e)) = state.result.take_if(|r| r.is_err()) {
                return Err(e);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("timed out waiting for the compositor to capture the output");
            }
            event_loop
                .dispatch(Some(left), state)
                .context("Wayland connection")?;
        }
        Ok(())
    };

    let proxy = manager.capture_output(0, output, &qh, ());
    wait(&mut state, |s| s.offered)?;

    let mut target = None;
    if graphics
        && let Some(mut frame) = state.dmabuf
        && let Ok(linux_dmabuf) = globals.bind::<ZwpLinuxDmabufV1, _, _>(&qh, 2..=3, ())
        && let Some(dumb) = Dumb::new(frame.width, frame.height)
    {
        frame.stride = dumb.stride;
        let params = linux_dmabuf.create_params(&qh, ());
        // One plane from the start of the buffer, with the linear modifier, 0.
        params.add(dumb.fd.as_fd(), 0, 0, dumb.stride, 0, 0);
        params.create(
            frame.width as i32,
            frame.height as i32,
            fourcc(frame.format),
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        wait(&mut state, |s| s.imported.is_some())?;
        params.destroy();
        linux_dmabuf.destroy();
        if let Some(buffer) = state.imported.take().flatten() {
            target = Some((Memory::Dumb(dumb), buffer, frame));
        }
    }
    let (memory, buffer, frame) = match target {
        Some(target) => target,
        None => {
            let frame = state
                .frame
                .context("the compositor offers no shared memory format warpr can read")?;
            let size = frame.stride as usize * frame.height as usize;
            let mut pool = RawPool::new(size, shm).context("creating the shared memory pool")?;
            let buffer = pool.create_buffer(
                0,
                frame.width as i32,
                frame.height as i32,
                frame.stride as i32,
                frame.format,
                (),
                &qh,
            );
            (Memory::Shm(RefCell::new(pool)), buffer, frame)
        }
    };
    let mut raw = Raw {
        memory,
        buffer,
        frame,
        y_invert: false,
    };
    proxy.copy(&raw.buffer);
    wait(&mut state, |s| matches!(s.result, Some(Ok(()))))?;
    raw.y_invert = state.y_invert;
    proxy.destroy();
    manager.destroy();
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame whose pixels have the blue values `ids`, with `pad` bytes after each row.
    fn frame(ids: &[u8], width: u32, pad: usize) -> (Vec<u8>, Frame) {
        let height = ids.len() as u32 / width;
        let mut bytes = Vec::new();
        for row in ids.chunks(width as usize) {
            for id in row {
                bytes.extend_from_slice(&[*id, 0, 0, 0]);
            }
            bytes.extend(std::iter::repeat_n(0xee, pad));
        }
        let layout = Frame {
            format: wl_shm::Format::Xrgb8888,
            width,
            height,
            stride: width * 4 + pad as u32,
        };
        (bytes, layout)
    }

    fn ids(image: &Image) -> Vec<u8> {
        image.data.chunks(4).map(|p| p[0]).collect()
    }

    #[test]
    fn all_transforms_come_out_upright() {
        // 1 2 3
        // 4 5 6
        let (bytes, layout) = frame(&[1, 2, 3, 4, 5, 6], 3, 8);
        use Transform as T;
        for (transform, size, want) in [
            (T::Normal, (3, 2), [1, 2, 3, 4, 5, 6]),
            (T::_90, (2, 3), [4, 1, 5, 2, 6, 3]),
            (T::_180, (3, 2), [6, 5, 4, 3, 2, 1]),
            (T::_270, (2, 3), [3, 6, 2, 5, 1, 4]),
            (T::Flipped, (3, 2), [3, 2, 1, 6, 5, 4]),
            (T::Flipped90, (2, 3), [1, 4, 2, 5, 3, 6]),
            (T::Flipped180, (3, 2), [4, 5, 6, 1, 2, 3]),
            (T::Flipped270, (2, 3), [6, 3, 5, 2, 4, 1]),
        ] {
            let image = convert(&bytes, layout, false, transform).unwrap();
            assert_eq!((image.width, image.height), size, "{transform:?}");
            assert_eq!(ids(&image), want, "{transform:?}");
        }
    }

    #[test]
    fn y_invert_flips_the_frame_first() {
        let (bytes, layout) = frame(&[1, 2, 3, 4, 5, 6], 3, 0);
        let image = convert(&bytes, layout, true, Transform::Normal).unwrap();
        assert_eq!(ids(&image), [4, 5, 6, 1, 2, 3]);
        let image = convert(&bytes, layout, true, Transform::_90).unwrap();
        assert_eq!(ids(&image), [1, 4, 2, 5, 3, 6]);
    }

    #[test]
    fn formats_convert_to_opaque_bgra() {
        use wl_shm::Format as F;
        let ten = |a: u32, b: u32, c: u32| ((a << 20) | (b << 10) | c).to_le_bytes().to_vec();
        for (format, bytes) in [
            (F::Argb8888, vec![0x33, 0x22, 0x11, 0]),
            (F::Xrgb8888, vec![0x33, 0x22, 0x11, 0]),
            (F::Abgr8888, vec![0x11, 0x22, 0x33, 0]),
            (F::Xbgr8888, vec![0x11, 0x22, 0x33, 0]),
            (F::Rgb888, vec![0x33, 0x22, 0x11]),
            (F::Bgr888, vec![0x11, 0x22, 0x33]),
            (F::Xrgb2101010, ten(0x11 << 2, 0x22 << 2, 0x33 << 2)),
            (F::Xbgr2101010, ten(0x33 << 2, 0x22 << 2, 0x11 << 2)),
        ] {
            let layout = Frame {
                format,
                width: 1,
                height: 1,
                stride: bytes.len() as u32,
            };
            let image = convert(&bytes, layout, false, Transform::Normal).unwrap();
            assert_eq!(image.data, [0x33, 0x22, 0x11, 0xff], "{format:?}");
        }
    }

    #[test]
    fn whole_rows_convert_like_single_pixels() {
        use wl_shm::Format as F;
        let (w, h, stride) = (5usize, 3usize, 28usize);
        let bytes: Vec<u8> = (0..stride * h).map(|i| (i * 37 + 11) as u8).collect();
        for format in [
            F::Argb8888,
            F::Xrgb8888,
            F::Abgr8888,
            F::Xbgr8888,
            F::Argb2101010,
            F::Xrgb2101010,
            F::Abgr2101010,
            F::Xbgr2101010,
        ] {
            let layout = Frame {
                format,
                width: w as u32,
                height: h as u32,
                stride: stride as u32,
            };
            for y_invert in [false, true] {
                let mut want = Vec::new();
                for v in 0..h {
                    let y = if y_invert { h - 1 - v } else { v };
                    for x in 0..w {
                        want.extend(bgra(format, &bytes[y * stride + x * 4..]));
                    }
                }
                let image = convert(&bytes, layout, y_invert, Transform::Normal).unwrap();
                assert_eq!(image.data, want, "{format:?}, y_invert {y_invert}");
            }
        }
    }

    #[test]
    fn inverted_frames_are_another_transform() {
        use Transform as T;
        let size = (5, 3);
        for transform in [
            T::Normal,
            T::_90,
            T::_180,
            T::_270,
            T::Flipped,
            T::Flipped90,
            T::Flipped180,
            T::Flipped270,
        ] {
            let (w, h) = if turned(transform) { (3, 5) } else { size };
            for at in (0..h).flat_map(|v| (0..w).map(move |u| (u, v))) {
                assert_eq!(
                    source(transform, true, size, at),
                    source(with_y_invert(transform), false, size, at),
                    "{transform:?} at {at:?}"
                );
            }
        }
    }

    #[test]
    fn format_codes_go_both_ways() {
        for code in [
            DrmFourcc::Argb8888,
            DrmFourcc::Xrgb8888,
            DrmFourcc::Abgr8888,
            DrmFourcc::Xbgr8888,
            DrmFourcc::Xrgb2101010,
            DrmFourcc::Xbgr2101010,
        ] {
            assert_eq!(shm_format(code as u32).map(fourcc), Some(code as u32));
        }
        assert_eq!(shm_format(DrmFourcc::Rgb888 as u32), None);
        assert_eq!(shm_format(DrmFourcc::Nv12 as u32), None);
    }

    #[test]
    fn short_frames_are_refused() {
        let (bytes, mut layout) = frame(&[1, 2], 2, 0);
        layout.height = 2;
        assert!(convert(&bytes, layout, false, Transform::Normal).is_err());
    }

    #[test]
    fn crops_at_device_resolution() {
        let image = |w: u32, h: u32| Image {
            width: w,
            height: h,
            data: (0..w * h)
                .flat_map(|i| (i as u16).to_le_bytes().repeat(2))
                .collect(),
        };
        let area = |x, y, w, h| Area { x, y, w, h };
        // Scale 2.
        let c = image(20, 10).crop(area(1.0, 2.0, 3.0, 2.0), 10.0, 5.0);
        assert_eq!((c.width, c.height), (6, 4));
        assert_eq!(&c.data[..2], &(4u16 * 20 + 2).to_le_bytes());
        // Scale 1.5: edges round to whole device pixels, and the far edge is reached.
        let c = image(30, 15).crop(area(1.0, 1.0, 19.0, 9.0), 20.0, 10.0);
        assert_eq!((c.width, c.height), (28, 13));
        let c = image(30, 15).crop(area(0.0, 0.0, 20.0, 10.0), 20.0, 10.0);
        assert_eq!((c.width, c.height), (30, 15));
        // A sliver at the edge still has a pixel.
        let c = image(8, 8).crop(area(8.0, 8.0, 0.0, 0.0), 8.0, 8.0);
        assert_eq!((c.width, c.height), (1, 1));
    }

    #[test]
    fn png_is_rgb_and_opaque() {
        let image = Image {
            width: 1,
            height: 1,
            data: vec![0x33, 0x22, 0x11, 0xff],
        };
        let png = image.png().unwrap();
        let back = tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert_eq!(back.data(), [0x11, 0x22, 0x33, 0xff]);
    }
}
