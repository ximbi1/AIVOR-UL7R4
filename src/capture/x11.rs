// Adapted from Freefall clients/linux/src/x11.rs at 8fc22dd: visual format,
// drawable GetImage and RandR discovery. See licenses/Freefall-MIT.txt.
use std::{fs, io, os::unix::fs::MetadataExt, time::Instant};

use serde_json::json;
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        composite::{ConnectionExt as _, Redirect},
        damage::{ConnectionExt as _, ReportLevel},
        randr::ConnectionExt as _,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat,
            ImageOrder, MapState, VisualClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{
    Snapshot, atspi,
    pixels::{self, PixelFormat},
};

#[derive(PartialEq, Eq)]
struct Geometry {
    root: u32,
    visual: u32,
    depth: u8,
    border: u16,
    rect: [i32; 4],
}

pub struct X11 {
    conn: RustConnection,
    window: u32,
    pid_atom: u32,
    pid: u32,
    start: String,
    destroyed: bool,
    damage: Option<u32>,
    painted: bool,
}

impl X11 {
    pub fn open(display: &str, window: u32) -> io::Result<Self> {
        let local = display.strip_prefix(':').is_some_and(|tail| {
            let (display, screen) = tail.split_once('.').unwrap_or((tail, "0"));
            !display.is_empty()
                && !screen.is_empty()
                && display.bytes().all(|b| b.is_ascii_digit())
                && screen.bytes().all(|b| b.is_ascii_digit())
        });
        if !local || window == 0 {
            return Err(io::Error::other(
                "X11 requires an explicit local display :N and a client window XID",
            ));
        }
        Self::connect(display, window)
            .map_err(|_| io::Error::other("cannot bind the specified X11 window"))
    }

    fn connect(display: &str, window: u32) -> Result<Self, Box<dyn std::error::Error>> {
        let (conn, screen) = RustConnection::connect(Some(display))?;
        if conn.setup().roots.iter().any(|root| root.root == window) {
            return Err("root capture is outside this scope".into());
        }
        let pid_atom = conn.intern_atom(true, b"_NET_WM_PID")?.reply()?.atom;
        if pid_atom == 0 {
            return Err("missing PID atom".into());
        }
        conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
        let pid = window_pid(&conn, window, pid_atom).ok_or("missing window PID")?;
        let start = process_start(pid).ok_or("missing process identity")?;
        let mut backend = Self {
            conn,
            window,
            pid_atom,
            pid,
            start,
            destroyed: false,
            damage: None,
            painted: false,
        };
        if backend.geometry()?.root != backend.conn.setup().roots[screen].root || !backend.current()
        {
            return Err("window outside the selected X11 screen".into());
        }
        Ok(backend)
    }

    fn current(&mut self) -> bool {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(Event::DestroyNotify(event))) if event.window == self.window => {
                    self.destroyed = true
                }
                Ok(Some(Event::DamageNotify(event))) if Some(event.damage) == self.damage => {
                    let area = event.area;
                    let g = event.geometry;
                    self.painted |= area.x <= 0
                        && area.y <= 0
                        && area.width >= g.width
                        && area.height >= g.height;
                }
                Ok(Some(
                    Event::ConfigureNotify(_) | Event::MapNotify(_) | Event::UnmapNotify(_),
                )) => self.painted = false,
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    self.destroyed = true;
                    break;
                }
            }
        }
        !self.destroyed
            && process_start(self.pid).as_ref() == Some(&self.start)
            && window_pid(&self.conn, self.window, self.pid_atom) == Some(self.pid)
    }

    fn geometry(&self) -> Result<Geometry, Box<dyn std::error::Error>> {
        let attrs = self.conn.get_window_attributes(self.window)?.reply()?;
        if attrs.map_state != MapState::VIEWABLE {
            return Err("window is unmapped".into());
        }
        let g = self.conn.get_geometry(self.window)?.reply()?;
        let origin = self
            .conn
            .translate_coordinates(self.window, g.root, 0, 0)?
            .reply()?;
        Ok(Geometry {
            root: g.root,
            visual: attrs.visual,
            depth: g.depth,
            border: g.border_width,
            rect: [
                origin.dst_x.into(),
                origin.dst_y.into(),
                g.width.into(),
                g.height.into(),
            ],
        })
    }

    pub fn capture(
        &mut self,
        deadline: Instant,
        allowed: &impl Fn() -> bool,
    ) -> Result<Snapshot, &'static str> {
        if !self.current() {
            return Err("CAPTURE_UNAVAILABLE");
        }
        let geometry = self.geometry().map_err(|_| "CAPTURE_UNAVAILABLE")?;
        let [_, _, w, h] = geometry.rect;
        if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) * 4 > 64 * 1024 * 1024 {
            return Err("LIMIT_EXCEEDED");
        }
        if self.damage.is_none() {
            if !allowed() {
                return Err("CAPTURE_NOT_AUTHORIZED");
            }
            self.track_repaint().map_err(|_| "CAPTURE_UNAVAILABLE")?;
        }
        let wait_until = deadline.min(Instant::now() + std::time::Duration::from_millis(900));
        while !self.painted {
            if !allowed() {
                return Err("CAPTURE_NOT_AUTHORIZED");
            }
            if !self.current() || Instant::now() >= wait_until {
                return Err("CAPTURE_UNAVAILABLE");
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if self.geometry().ok().as_ref() != Some(&geometry) {
            return Err("CAPTURE_UNAVAILABLE");
        }
        if !allowed() {
            return Err("CAPTURE_NOT_AUTHORIZED");
        }
        let mut rgb = self
            .read_window(&geometry)
            .map_err(|_| "CAPTURE_UNAVAILABLE")?;
        let monitors = self.monitors(geometry.root);
        // Never let an unavailable accessibility bus prevent the visual reply.
        if !allowed() {
            return Err("CAPTURE_NOT_AUTHORIZED");
        }
        let semantics = atspi::read(self.pid, geometry.rect, deadline);
        if !self.current() || !self.painted || self.geometry().ok().as_ref() != Some(&geometry) {
            return Err("CAPTURE_UNAVAILABLE");
        }
        if let Some(tree) = &semantics {
            for [x, y, width, height] in &tree.masks {
                for row in y - geometry.rect[1]..y - geometry.rect[1] + height {
                    let start = ((row * w + x - geometry.rect[0]) * 3) as usize;
                    rgb[start..start + (*width as usize * 3)].fill(0);
                }
            }
        }
        let divisor = (w as usize).div_ceil(1920).max((h as usize).div_ceil(1080));
        let width = (w as usize / divisor).max(1);
        let height = (h as usize / divisor).max(1);
        let pixels = if divisor == 1 {
            rgb
        } else {
            let mut scaled = Vec::with_capacity(width * height * 3);
            for y in 0..height {
                for x in 0..width {
                    let i = (y * divisor * w as usize + x * divisor) * 3;
                    scaled.extend_from_slice(&rgb[i..i + 3]);
                }
            }
            scaled
        };
        let elements: Vec<_> = semantics
            .as_ref()
            .into_iter()
            .flat_map(|tree| &tree.elements)
            .map(|element| {
                let rect = element.rect.map(|r| {
                    let [x, y, w, h] = r;
                    let [left, top, sw, sh] = geometry.rect;
                    let scaled =
                        |v, dest: usize, source| i64::from(v) * dest as i64 / i64::from(source);
                    let x1 = scaled(x - left, width, sw);
                    let y1 = scaled(y - top, height, sh);
                    [
                        x1,
                        y1,
                        scaled(x - left + w, width, sw) - x1,
                        scaled(y - top + h, height, sh) - y1,
                    ]
                });
                json!({"role":element.role,"name":element.name,"states":element.states,"rect":rect})
            })
            .collect();
        Ok(Snapshot {
            pixels,
            width,
            height,
            perception: Some(json!({
                "windowRect":geometry.rect,"monitors":monitors,"accessibility":if semantics.is_some() {"available"} else {"unavailable"},
                "elements":elements
            })),
        })
    }

    fn track_repaint(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.conn.damage_query_version(1, 1)?.reply()?;
        self.conn.composite_query_version(0, 4)?.reply()?;
        self.conn
            .composite_redirect_window(self.window, Redirect::AUTOMATIC)?
            .check()?;
        let damage = self.conn.generate_id()?;
        if let Err(error) = self
            .conn
            .damage_create(damage, self.window, ReportLevel::RAW_RECTANGLES)?
            .check()
        {
            let _ = self
                .conn
                .composite_unredirect_window(self.window, Redirect::AUTOMATIC);
            return Err(error.into());
        }
        // Discard the server's initial damage report, including any seed copy.
        // Only a later full repaint makes this pixmap eligible.
        self.conn.sync()?;
        if !self.current() {
            return Err("target was destroyed".into());
        }
        self.damage = Some(damage);
        Ok(())
    }

    fn read_window(&self, g: &Geometry) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let pixmap = self.conn.generate_id()?;
        self.conn
            .composite_name_window_pixmap(self.window, pixmap)?
            .check()?;
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                g.border as i16,
                g.border as i16,
                g.rect[2] as u16,
                g.rect[3] as u16,
                !0,
            )
            .map(|cookie| cookie.reply());
        let _ = self.conn.free_pixmap(pixmap);
        let image = reply??;
        if image.depth != g.depth {
            return Err("drawable changed depth".into());
        }
        let setup = self.conn.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == g.depth)
            .ok_or("unknown depth")?;
        let visual = setup
            .roots
            .iter()
            .flat_map(|s| &s.allowed_depths)
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == g.visual && v.class == VisualClass::TRUE_COLOR)
            .ok_or("unsupported visual")?;
        let layout = PixelFormat {
            bits_per_pixel: format.bits_per_pixel,
            red_mask: visual.red_mask,
            green_mask: visual.green_mask,
            blue_mask: visual.blue_mask,
            lsb_first: setup.image_byte_order == ImageOrder::LSB_FIRST,
        };
        let w = g.rect[2] as u32;
        let h = g.rect[3] as u32;
        Ok(pixels::to_rgb(
            &image.data,
            w,
            h,
            pixels::x11_stride(w, format.bits_per_pixel, format.scanline_pad),
            layout,
        )?)
    }

    fn monitors(&self, root: u32) -> Vec<[i32; 4]> {
        self.conn
            .randr_get_monitors(root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .take(16)
                    .map(|m| [m.x.into(), m.y.into(), m.width.into(), m.height.into()])
                    .collect()
            })
            .filter(|rs: &Vec<_>| !rs.is_empty())
            .or_else(|| {
                self.conn
                    .get_geometry(root)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|g| vec![[0, 0, g.width.into(), g.height.into()]])
            })
            .unwrap_or_default()
    }
}

fn window_pid(conn: &RustConnection, window: u32, atom: u32) -> Option<u32> {
    let reply = conn
        .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    if reply.bytes_after != 0 {
        return None;
    }
    reply.value32()?.next().filter(|pid| *pid != 0)
}

fn process_start(pid: u32) -> Option<String> {
    let path = format!("/proc/{pid}/stat");
    if fs::metadata(&path).ok()?.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    let stat = fs::read_to_string(path).ok()?;
    Some(stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.into())
}
