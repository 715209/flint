//! Screen capture over `wlr-screencopy`, on its own Wayland connection.

use std::io;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

/// A captured image: tightly packed RGBA rows, in physical pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shot {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Shot {
    /// The part of the image inside the given rectangle, clamped to the image.
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Shot {
        let x = x.min(self.width);
        let y = y.min(self.height);
        let width = width.min(self.width - x);
        let height = height.min(self.height - y);
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in y..y + height {
            let start = ((row * self.width + x) * 4) as usize;
            rgba.extend_from_slice(&self.rgba[start..start + (width * 4) as usize]);
        }
        Shot {
            width,
            height,
            rgba,
        }
    }

    /// Turns a frame in the output's native orientation the way it is shown on screen.
    fn oriented(self, transform: wl_output::Transform) -> Shot {
        use wl_output::Transform;
        let (turns, flip) = match transform {
            Transform::_90 => (3, false),
            Transform::_180 => (2, false),
            Transform::_270 => (1, false),
            Transform::Flipped => (0, true),
            Transform::Flipped90 => (1, true),
            Transform::Flipped180 => (2, true),
            Transform::Flipped270 => (3, true),
            _ => return self,
        };
        let (w, h) = (self.width, self.height);
        let (width, height) = if turns % 2 == 1 { (h, w) } else { (w, h) };
        let mut rgba = Vec::with_capacity(self.rgba.len());
        for y in 0..height {
            for x in 0..width {
                let (sx, sy) = match turns {
                    0 => (x, y),
                    1 => (w - 1 - y, x),
                    2 => (w - 1 - x, h - 1 - y),
                    _ => (y, h - 1 - x),
                };
                let sx = if flip { w - 1 - sx } else { sx };
                let at = ((sy * w + sx) * 4) as usize;
                rgba.extend_from_slice(&self.rgba[at..at + 4]);
            }
        }
        Shot {
            width,
            height,
            rgba,
        }
    }
}

/// Captures one output without the cursor: the one called `name`, or the first one.
/// Returns the name of the captured output with the image.
pub fn output(name: Option<&str>) -> io::Result<(String, Shot)> {
    let conn = Connection::connect_to_env().map_err(io::Error::other)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    // Globals, then the output names.
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    queue.roundtrip(&mut state).map_err(io::Error::other)?;

    let manager = state
        .manager
        .clone()
        .ok_or_else(|| unsupported("the compositor does not support wlr-screencopy"))?;
    let (output, output_name, transform) = state
        .outputs
        .iter()
        .find(|(_, n, _)| name.is_none() || n.as_deref() == name)
        .or(state.outputs.first())
        .map(|(o, n, t)| (o.clone(), n.clone().unwrap_or_default(), *t))
        .ok_or_else(|| io::Error::other("no outputs"))?;

    manager.capture_output(0, &output, &qh, ());
    while state.result.is_none() {
        queue
            .blocking_dispatch(&mut state)
            .map_err(io::Error::other)?;
    }
    let shot = state.result.take().unwrap()?;
    Ok((output_name, shot.oriented(transform)))
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    manager: Option<ZwlrScreencopyManagerV1>,
    /// Each output with its name and how the compositor rotates it.
    outputs: Vec<(wl_output::WlOutput, Option<String>, wl_output::Transform)>,
    /// The shm buffer layout the compositor asked for.
    layout: Option<Layout>,
    buffer: Option<(wl_buffer::WlBuffer, memmap2::MmapMut)>,
    y_invert: bool,
    result: Option<io::Result<Shot>>,
}

#[derive(Clone, Copy)]
struct Layout {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

impl State {
    /// Allocates the shm buffer and asks the compositor to fill it.
    fn copy(&mut self, frame: &ZwlrScreencopyFrameV1, qh: &QueueHandle<Self>) {
        if self.buffer.is_some() {
            return;
        }
        let allocated = (|| {
            let layout = self
                .layout
                .ok_or_else(|| unsupported("no shm buffer offered"))?;
            let shm = self.shm.as_ref().ok_or_else(|| unsupported("no wl_shm"))?;
            let size = layout.stride as usize * layout.height as usize;
            let fd = memfd()?;
            std::fs::File::from(fd.try_clone()?).set_len(size as u64)?;
            let map = unsafe { memmap2::MmapMut::map_mut(&fd)? };
            let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
            let buffer = pool.create_buffer(
                0,
                layout.width as i32,
                layout.height as i32,
                layout.stride as i32,
                layout.format,
                qh,
                (),
            );
            pool.destroy();
            Ok::<_, io::Error>((buffer, map))
        })();
        match allocated {
            Ok((buffer, map)) => {
                frame.copy(&buffer);
                self.buffer = Some((buffer, map));
            }
            Err(e) => self.result = Some(Err(e)),
        }
    }

    fn finish(&mut self) -> io::Result<Shot> {
        let layout = self.layout.ok_or_else(|| io::Error::other("no buffer"))?;
        let (buffer, map) = self
            .buffer
            .take()
            .ok_or_else(|| io::Error::other("no buffer"))?;
        buffer.destroy();
        let mut shot = to_rgba(&map, layout)?;
        if self.y_invert {
            let row = shot.width as usize * 4;
            let flipped: Vec<u8> = shot
                .rgba
                .chunks_exact(row)
                .rev()
                .flatten()
                .copied()
                .collect();
            shot.rgba = flipped;
        }
        Ok(shot)
    }
}

fn memfd() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::memfd_create(c"flint-capture".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn to_rgba(data: &[u8], layout: Layout) -> io::Result<Shot> {
    use wl_shm::Format;
    // Maps one little-endian pixel to RGB.
    let convert: fn(u32) -> [u8; 3] = match layout.format {
        Format::Argb8888 | Format::Xrgb8888 => |p| [(p >> 16) as u8, (p >> 8) as u8, p as u8],
        Format::Abgr8888 | Format::Xbgr8888 => |p| [p as u8, (p >> 8) as u8, (p >> 16) as u8],
        Format::Argb2101010 | Format::Xrgb2101010 => {
            |p| [(p >> 22) as u8, (p >> 12) as u8, (p >> 2) as u8]
        }
        Format::Abgr2101010 | Format::Xbgr2101010 => {
            |p| [(p >> 2) as u8, (p >> 12) as u8, (p >> 22) as u8]
        }
        other => return Err(unsupported(&format!("unsupported pixel format {other:?}"))),
    };
    let (width, height, stride) = (
        layout.width as usize,
        layout.height as usize,
        layout.stride as usize,
    );
    if stride < width * 4 || data.len() < stride * height {
        return Err(io::Error::other("buffer smaller than announced"));
    }
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in data.chunks_exact(stride).take(height) {
        for pixel in row[..width * 4].as_chunks::<4>().0 {
            let [r, g, b] = convert(u32::from_le_bytes(*pixel));
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    Ok(Shot {
        width: layout.width,
        height: layout.height,
        rgba,
    })
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            "wl_output" => {
                let index = state.outputs.len();
                state.outputs.push((
                    registry.bind(name, version.min(4), qh, index),
                    None,
                    wl_output::Transform::Normal,
                ));
            }
            "zwlr_screencopy_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Name { name } => state.outputs[*index].1 = Some(name),
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => state.outputs[*index].2 = transform,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        match event {
            Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                state.layout = Some(Layout {
                    format,
                    width,
                    height,
                    stride,
                });
                // Before version 3 there is no `buffer_done`; this event is the cue.
                if frame.version() < 3 {
                    state.copy(frame, qh);
                }
            }
            Event::BufferDone => state.copy(frame, qh),
            Event::Flags {
                flags: WEnum::Value(flags),
            } => state.y_invert = flags.contains(Flags::YInvert),
            Event::Ready { .. } => {
                state.result = Some(state.finish());
                frame.destroy();
            }
            Event::Failed => {
                state.result = Some(Err(io::Error::other("the compositor failed the capture")));
                frame.destroy();
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(format: wl_shm::Format, width: u32, height: u32, stride: u32) -> Layout {
        Layout {
            format,
            width,
            height,
            stride,
        }
    }

    #[test]
    fn converts_xrgb_and_skips_stride_padding() {
        // One pixel per row, stride 8: B G R X then padding.
        let data = [3, 2, 1, 0, 9, 9, 9, 9, 6, 5, 4, 0, 9, 9, 9, 9];
        let shot = to_rgba(&data, layout(wl_shm::Format::Xrgb8888, 1, 2, 8)).unwrap();
        assert_eq!(shot.rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn converts_xbgr_and_ten_bit() {
        let shot = to_rgba(&[1, 2, 3, 0], layout(wl_shm::Format::Xbgr8888, 1, 1, 4)).unwrap();
        assert_eq!(shot.rgba, [1, 2, 3, 255]);

        let pixel: u32 = (1023 << 20) | (512 << 10) | 4; // x:r:g:b
        let shot = to_rgba(
            &pixel.to_le_bytes(),
            layout(wl_shm::Format::Xrgb2101010, 1, 1, 4),
        )
        .unwrap();
        assert_eq!(shot.rgba, [255, 128, 1, 255]);
    }

    #[test]
    fn rejects_short_buffers_and_unknown_formats() {
        assert!(to_rgba(&[0; 4], layout(wl_shm::Format::Xrgb8888, 2, 1, 8)).is_err());
        assert!(to_rgba(&[0; 4], layout(wl_shm::Format::Nv12, 1, 1, 4)).is_err());
    }

    #[test]
    fn crop_clamps_to_the_image() {
        let shot = Shot {
            width: 3,
            height: 2,
            rgba: (0..24).collect(),
        };
        let cropped = shot.crop(1, 1, 10, 10);
        assert_eq!((cropped.width, cropped.height), (2, 1));
        assert_eq!(cropped.rgba, (16..24).collect::<Vec<u8>>());
        assert_eq!(shot.crop(5, 5, 1, 1).rgba, Vec::<u8>::new());
    }
}
