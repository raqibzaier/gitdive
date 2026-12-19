mod composite;

use std::{fs::File, os::unix::fs::FileExt};

use x11rb::{
    image::{Image, PixelLayout},
    protocol::{
        shm::{self, ConnectionExt as _},
        xproto::{Drawable, ImageFormat, ImageOrder, Visualtype},
    },
};

use super::*;

struct Segment {
    id: shm::Seg,
    file: File,
    bytes: u32,
}

impl Segment {
    // MIT-SHM 1.2 gives us an owned fd. Reading it at offset zero after the
    // GetImage reply avoids unsafe mappings and SysV segments left on crashes.
    fn create(conn: &RustConnection, bytes: u32) -> XResult<Self> {
        let id = conn.generate_id()?;
        let reply = conn.shm_create_segment(id, bytes, false)?.reply()?;
        Ok(Self {
            id,
            file: File::from(reply.shm_fd),
            bytes,
        })
    }

    fn read(&self, conn: &RustConnection, drawable: Drawable, b: Rect) -> XResult<Vec<u8>> {
        let reply = conn
            .shm_get_image(
                drawable,
                b.x.try_into()?,
                b.y.try_into()?,
                b.width.try_into()?,
                b.height.try_into()?,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.id,
                0,
            )?
            .reply()?;
        if reply.size > self.bytes {
            return Err("ShmGetImage.size".into());
        }
        let mut data = vec![0; reply.size as usize];
        self.file.read_exact_at(&mut data, 0)?;
        Ok(data)
    }
}

pub(super) struct Capture {
    key: ScreenKey,
    composite: Option<composite::CompositeCapture>,
    readback: Readback,
}

struct Readback {
    segment: Option<Segment>,
    visual: Visualtype,
    format: xproto::Format,
}

impl Capture {
    pub(super) fn new(conn: &RustConnection, screen: usize) -> XResult<Self> {
        let s = &conn.setup().roots[screen];
        let visual = *s
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == s.root_visual)
            .ok_or("root_visual")?;
        PixelLayout::from_visual_type(visual)?;
        let format = *conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == s.root_depth)
            .ok_or("root_depth")?;
        let segment = (|| -> XResult<_> {
            let version = conn.shm_query_version()?.reply()?;
            if (version.major_version, version.minor_version) < (1, 2) {
                return Err("MIT-SHM 1.2".into());
            }
            Segment::create(
                conn,
                u32::from(s.width_in_pixels)
                    .checked_mul(u32::from(s.height_in_pixels) * 4)
                    .ok_or("SHM size")?,
            )
        })()
        .ok();
        Ok(Self {
            key: ScreenKey::new(screen, s.root),
            composite: composite::CompositeCapture::new(conn, screen).ok(),
            readback: Readback {
                segment,
                visual,
                format,
            },
        })
    }

    pub(super) fn uses_shm(&self) -> bool {
        self.readback.segment.is_some()
    }

    pub(super) fn grab(&mut self, conn: &Arc<RustConnection>, b: Rect) -> XResult<RgbaImage> {
        // A worker can start, map or close during a readback. Retry with the
        // new set of surfaces, never publish a frame spanning the handover.
        for _ in 0..3 {
            let huds = self.key.huds();
            // During handover one owner's hide cannot cover the other
            // owner's windows, even on a display without a compositor.
            let guarded = huds
                .windows
                .iter()
                .any(|h| h.visible && (h.composited || huds.windows.len() > 1));
            let image = if guarded {
                match &mut self.composite {
                    Some(c) => c.capture(conn, &mut self.readback, &huds.windows, b),
                    None => Err("XComposite unavailable".into()),
                }
            } else {
                // Plain X11 Work pairs its own hide. Standalone observations
                // on uncomposited displays retain the raw screenshot contract.
                self.readback.read_drawable(conn, self.key.root, b)
            };
            if !huds.matches(&self.key.huds()) {
                continue;
            }
            if !guarded || image.is_ok() {
                return image;
            }
            tracing::debug!(error = ?image.err(), "X11 capture requires physical hide");
            if let Some(image) = self.grab_hidden(conn, b, &huds)? {
                return Ok(image);
            }
        }
        Err("HUD kept changing during capture".into())
    }

    fn grab_hidden(
        &mut self,
        conn: &RustConnection,
        b: Rect,
        huds: &HudSnapshot,
    ) -> XResult<Option<RgbaImage>> {
        // Each hook waits for unmap, sync and compositor settling. Restore
        // every worker even when a later hook or the root readback fails.
        // The outermost physical hide owns stacking, including any HUD that
        // was already hidden by Work before this readback began.
        let mut restore = Vec::new();
        let mut result = (|| -> XResult<_> {
            for hud in huds.windows.iter().filter(|h| h.visible) {
                restore.push(&hud.hook);
                (hud.hook)(true)?;
            }
            let hidden = self.key.huds();
            if hidden.windows.iter().any(|h| h.visible) {
                return Ok(None);
            }
            let image = self.readback.read_drawable(conn, self.key.root, b)?;
            Ok(hidden.matches(&self.key.huds()).then_some(image))
        })();
        for hook in restore {
            if let Err(error) = hook(false) {
                result = Err(error.into());
            }
        }
        // A retired worker's weak hook can fail before it acknowledges hide.
        // Our own hide/restore changes epochs, but never membership.
        if !huds.same_registrations(&self.key.huds()) {
            return Ok(None);
        }
        result
    }
}

impl Readback {
    /// SHM failure retries the very same drawable, including named and
    /// reconstructed pixmaps. Only the capture strategy may select the root.
    fn read_drawable(
        &mut self,
        conn: &RustConnection,
        drawable: Drawable,
        b: Rect,
    ) -> XResult<RgbaImage> {
        let width = b.width.try_into()?;
        let height = b.height.try_into()?;
        let mut data = if let Some(seg) = &self.segment
            && let Ok(data) = seg.read(conn, drawable, b)
        {
            data
        } else {
            if let Some(seg) = self.segment.take() {
                conn.shm_detach(seg.id)?.ignore_error();
            }
            conn.get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                b.x.try_into()?,
                b.y.try_into()?,
                width,
                height,
                !0,
            )?
            .reply()?
            .data
        };
        let order = conn.setup().image_byte_order;
        if self.format.bits_per_pixel == 32
            && order == ImageOrder::LSB_FIRST
            && (
                self.visual.red_mask,
                self.visual.green_mask,
                self.visual.blue_mask,
            ) == (0xff0000, 0xff00, 0xff)
        {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            return RgbaImage::from_raw(b.width, b.height, data)
                .ok_or_else(|| "GetImage.data".into());
        }

        // 16-bit roots, deep color and non-native byte order use the setup's
        // actual scanline padding and visual masks.
        let image = Image::new(
            width,
            height,
            self.format.scanline_pad.try_into()?,
            self.format.depth,
            self.format.bits_per_pixel.try_into()?,
            order.try_into()?,
            data.into(),
        )?;
        let layout = PixelLayout::from_visual_type(self.visual)?;
        Ok(RgbaImage::from_fn(b.width, b.height, |x, y| {
            let (r, g, b) = layout.decode(image.get_pixel(x as u16, y as u16));
            image::Rgba([(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8, 255])
        }))
    }
}
