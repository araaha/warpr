//! Pictures of an output through wlr-screencopy: what `--pick` freezes and screenshot mode saves.
//!
//! A capture runs on an event queue of its own with a deadline, so a compositor that never
//! answers cannot leave warpr hanging on to the keyboard.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::GlobalList,
    protocol::{wl_output, wl_output::Transform, wl_shm},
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
    /// The red, green and blue of the pixel at `x, y`, if that is inside the picture.
    pub fn rgb(&self, x: i64, y: i64) -> Option<(u8, u8, u8)> {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return None;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        Some((self.data[i + 2], self.data[i + 1], self.data[i]))
    }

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
    let turned = matches!(transform, T::_90 | T::_270 | T::Flipped90 | T::Flipped270);
    let (out_w, out_h) = if turned { (h, w) } else { (w, h) };
    let mut data = Vec::with_capacity(out_w * out_h * 4);
    for v in 0..out_h {
        for u in 0..out_w {
            // Where the upright pixel (u, v) is in the frame; the directions are grim's.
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
            let row = if y_invert { h - 1 - y } else { y };
            data.extend_from_slice(&bgra(format, &bytes[row * stride + x * bpp..]));
        }
    }
    Ok(Image {
        width: out_w as u32,
        height: out_h as u32,
        data,
    })
}

struct State {
    shm_pool: SlotPool,
    buffer: Option<Buffer>,
    frame: Option<Frame>,
    y_invert: bool,
    /// Some once the capture has ended, well or not.
    result: Option<Result<()>>,
}

impl State {
    /// Asks for the frame to be copied into a buffer of the advertised shape.
    fn copy(&mut self, proxy: &ZwlrScreencopyFrameV1) {
        let Some(frame) = self.frame else {
            self.result = Some(Err(anyhow!(
                "the compositor offers no shared memory format warpr can read"
            )));
            return;
        };
        match self.shm_pool.create_buffer(
            frame.width as i32,
            frame.height as i32,
            frame.stride as i32,
            frame.format,
        ) {
            Ok((buffer, _)) => {
                proxy.copy(buffer.wl_buffer());
                self.buffer = Some(buffer);
            }
            Err(e) => self.result = Some(Err(anyhow!("allocating the capture buffer: {e}"))),
        }
    }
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
                if proxy.version() < 3 {
                    state.copy(proxy);
                }
            }
            Event::BufferDone => state.copy(proxy),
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
    let queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let manager: ZwlrScreencopyManagerV1 = globals.bind(&qh, 1..=3, ()).context(MISSING)?;
    let mut state = State {
        shm_pool: SlotPool::new(1 << 20, shm).context("creating the shared memory pool")?,
        buffer: None,
        frame: None,
        y_invert: false,
        result: None,
    };
    let mut event_loop: EventLoop<State> =
        EventLoop::try_new().context("creating the event loop")?;
    WaylandSource::new(conn.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow!("watching the Wayland socket: {}", e.error))?;
    let frame = manager.capture_output(0, output, &qh, ());
    let deadline = Instant::now() + TIMEOUT;
    while state.result.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        event_loop
            .dispatch(Some(left), &mut state)
            .context("Wayland connection")?;
    }
    frame.destroy();
    manager.destroy();
    state
        .result
        .take()
        .context("timed out waiting for the compositor to capture the output")??;
    let (Some(layout), Some(buffer)) = (state.frame, state.buffer.take()) else {
        bail!("the compositor reported a capture without one being made");
    };
    let bytes = buffer
        .canvas(&mut state.shm_pool)
        .context("reading the capture buffer")?;
    convert(bytes, layout, state.y_invert, transform)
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
            assert_eq!(image.rgb(0, 0), Some((0x11, 0x22, 0x33)));
            assert_eq!(image.rgb(1, 0), None);
            assert_eq!(image.rgb(0, -1), None);
        }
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
