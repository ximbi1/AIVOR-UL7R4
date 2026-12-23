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
            AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux,
            ConnectionExt as _, EventMask, ImageFormat, ImageOrder, KeyButMask,
            MOTION_NOTIFY_EVENT, MapState, VisualClass,
        },
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{
    ActuationFailure, ActuationTarget, Button, Snapshot, atspi,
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
    // Drive 1.1b: cached once at connect() time from the same geometry() call that
    // already validates the window's screen — release_all() needs a root window id to
    // address the XTEST request even when a live geometry() query fails (window
    // half-destroyed, connection degrading), so this never depends on a fresh query.
    root: u32,
    pid_atom: u32,
    pid: u32,
    start: String,
    destroyed: bool,
    damage: Option<u32>,
    painted: bool,
    // Review fix: a tri-state, not a bare `Option<u8>` — `Confirmed` only once the
    // press/release's OWN round-trip (`.check()`) succeeded; `Uncertain` the instant we
    // decide to send a press (before knowing whether it landed) and again if a release
    // attempt itself fails to confirm. The actuator is considered "retained" (blocking
    // new actions, see act_click's own pre-check) for BOTH variants — the whole point is
    // that an unconfirmed state must never be treated as equivalent to "definitely
    // clear". `owner` is the session id that caused the hold, so release_all can refuse
    // to touch a button it didn't itself cause to be held by a DIFFERENT session.
    held: Option<(Held, String)>,
    // Test-only seam: when non-zero, counts down with every `send_event` call and
    // synthesizes a failure (without ever reaching the real X server) on the call where
    // it hits 1, then disarms itself. Lets tests deterministically fail a SPECIFIC event
    // in a sequence (e.g. the press or the release of a click, not just "the next send")
    // while every other event around it still exercises the real connection. Does not
    // exist in a binary anyone could run.
    #[cfg(test)]
    force_send_failure_at: std::cell::Cell<u32>,
    // Drive 1.1c, test-only seam: if armed, `act_click` announces arrival at its one
    // checkpoint (right after Motion lands, before the second revalidation/Press) on the
    // first channel, then blocks on the second until the test releases it — lets an
    // integration test deterministically know a REAL in-flight actuation is paused at a
    // known point (not just "probably by now"), exercise an emergency stop concurrently
    // with it, then resume and observe no further physical event was ever sent. Does not
    // exist in a binary anyone could run.
    #[cfg(test)]
    mid_click_gate:
        std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Held {
    Confirmed(u8),
    Uncertain(u8),
}

impl Held {
    fn code(self) -> u8 {
        match self {
            Held::Confirmed(code) | Held::Uncertain(code) => code,
        }
    }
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
            root: 0,
            pid_atom,
            pid,
            start,
            destroyed: false,
            damage: None,
            painted: false,
            held: None,
            #[cfg(test)]
            force_send_failure_at: std::cell::Cell::new(0),
            #[cfg(test)]
            mid_click_gate: std::sync::Mutex::new(None),
        };
        let root = backend.geometry()?.root;
        if root != backend.conn.setup().roots[screen].root || !backend.current() {
            return Err("window outside the selected X11 screen".into());
        }
        backend.root = root;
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
            window_rect: Some(geometry.rect),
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

    // --- Drive 1.1b: actuation --------------------------------------------------------
    //
    // Nothing here is reachable through the public IPC yet (server.rs's dispatch refuses
    // every act_* op unconditionally until Drive 1.1c's kill switch exists — see
    // Service::actuation_physically_available). These methods are exercised directly by
    // tests, bypassing IPC entirely, to prove the backend itself is correct in isolation.

    // Revalidates identity, geometry (zero tolerance against the frame's own capture-time
    // anchor), and the EFFECTIVE receiving window at the transformed point — not merely
    // that our bound window still exists, but that it is actually the window an XTest
    // event at these exact root coordinates would be delivered to right now. Returns the
    // root window and the root-coordinate point ready to feed to send_event. Never sends
    // any physical event itself.
    fn resolve_target(
        &mut self,
        target: &ActuationTarget,
    ) -> Result<(u32, i16, i16), &'static str> {
        if !self.current() {
            return Err("TARGET_CHANGED");
        }
        let geometry = self.geometry().map_err(|_| "TARGET_CHANGED")?;
        if geometry.rect != target.anchor_rect {
            return Err("TARGET_CHANGED");
        }
        let [frame_w, frame_h] = target.frame_size;
        let [fx, fy] = target.point;
        if frame_w == 0
            || frame_h == 0
            || fx < 0
            || fy < 0
            || fx >= frame_w as i64
            || fy >= frame_h as i64
        {
            return Err("BAD_REQUEST");
        }
        let [origin_x, origin_y, width, height] = geometry.rect;
        let window_x = fx * i64::from(width) / frame_w as i64;
        let window_y = fy * i64::from(height) / frame_h as i64;
        let root_x = i64::from(origin_x) + window_x;
        let root_y = i64::from(origin_y) + window_y;
        // Review fix: a query failure while resolving the effective receiver must never
        // be silently treated as "nothing covers this point" — that would let a click
        // through when we genuinely couldn't verify what's actually in front. It is
        // surfaced as its own, distinct, non-retryable refusal.
        match self.topmost_at(geometry.root, root_x as i32, root_y as i32)? {
            Some(candidate) if self.is_window_or_descendant(candidate, geometry.root) => {}
            _ => return Err("TARGET_OCCLUDED"),
        }
        let root_x = i16::try_from(root_x).map_err(|_| "BAD_REQUEST")?;
        let root_y = i16::try_from(root_y).map_err(|_| "BAD_REQUEST")?;
        Ok((geometry.root, root_x, root_y))
    }

    // Review fix: a TRUE recursive descent through the full window hierarchy — not just
    // `root`'s direct children. At each level, candidates are checked from the TOPMOST
    // window downward (X11 QueryTree lists children bottom-to-top in stacking order);
    // the first viewable match is the window actually in front at that point there, and
    // recursion then descends into exactly that match's own children to find the
    // innermost real receiver (handling reparenting window managers, popups, and nested
    // subwindows alike). A window's rect is widened by its own border on every side,
    // since the border is part of what visually/spatially occupies its parent's space.
    //
    // Returns `Ok(None)` when nothing covers the point at all, and `Err(_)` — a DISTINCT,
    // non-silent outcome — when a protocol query needed to determine that failed, so a
    // caller can never mistake "couldn't verify" for "verified clear".
    fn topmost_at(&self, window: u32, x: i32, y: i32) -> Result<Option<u32>, &'static str> {
        let tree = self
            .conn
            .query_tree(window)
            .map_err(|_| "TARGET_UNVERIFIABLE")?
            .reply()
            .map_err(|_| "TARGET_UNVERIFIABLE")?;
        for &child in tree.children.iter().rev() {
            let attrs = self
                .conn
                .get_window_attributes(child)
                .map_err(|_| "TARGET_UNVERIFIABLE")?
                .reply()
                .map_err(|_| "TARGET_UNVERIFIABLE")?;
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let geom = self
                .conn
                .get_geometry(child)
                .map_err(|_| "TARGET_UNVERIFIABLE")?
                .reply()
                .map_err(|_| "TARGET_UNVERIFIABLE")?;
            let border = i32::from(geom.border_width);
            let (gx, gy, gw, gh) = (
                i32::from(geom.x) - border,
                i32::from(geom.y) - border,
                i32::from(geom.width) + 2 * border,
                i32::from(geom.height) + 2 * border,
            );
            if x >= gx && x < gx + gw && y >= gy && y < gy + gh {
                let relative_x = x - i32::from(geom.x);
                let relative_y = y - i32::from(geom.y);
                if let Some(descendant) = self.topmost_at(child, relative_x, relative_y)? {
                    return Ok(Some(descendant));
                }
                return Ok(Some(child));
            }
        }
        Ok(None)
    }

    // Review fix: replaces the previous (backwards) ancestor-walk-from-our-window check,
    // which could wrongly accept an ancestor of our window as "receiving" even when an
    // unrelated SIBLING within the same parent was actually in front at that point. This
    // walks UP from the candidate that `topmost_at` actually found (the true, innermost
    // receiver) and asks whether it IS our bound window or a descendant of it — the
    // semantically correct direction: "is what's really receiving this event us, or part
    // of us". A query failure during the walk is treated as "not a descendant" (refuse) —
    // already fail-safe, since the caller's only use of this is to gate a refusal.
    fn is_window_or_descendant(&self, mut candidate: u32, root: u32) -> bool {
        for _ in 0..32 {
            if candidate == self.window {
                return true;
            }
            if candidate == root {
                return false;
            }
            match self
                .conn
                .query_tree(candidate)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(reply) if reply.parent != 0 => candidate = reply.parent,
                _ => return false,
            }
        }
        false
    }

    // Review fix: refuses to act on top of input a REAL user is already physically
    // holding — XTest has no way to distinguish synthetic from real input at the protocol
    // level, so the only signal available is the pointer's OWN reported state
    // immediately before we act. If our own bookkeeping (`self.held`) already explains a
    // held button (we are the one holding it), this is not "foreign" — but by
    // construction this is only ever called when `self.held` is `None`, so any relevant
    // bit set here can only be real, external input. Covers buttons 1-5 and the
    // modifiers that change click/drag semantics (Shift, Control, Mod1-5) — deliberately
    // NOT Lock (CapsLock), which is a toggle state commonly left on and not something a
    // user is transiently "holding" in the sense this guard cares about. A query failure
    // refuses outright (never proceeds blind).
    fn foreign_input_held(&self, root: u32) -> Result<bool, &'static str> {
        let mask = u16::from(
            self.conn
                .query_pointer(root)
                .map_err(|_| "INTERNAL")?
                .reply()
                .map_err(|_| "INTERNAL")?
                .mask,
        );
        let relevant = u16::from(KeyButMask::SHIFT)
            | u16::from(KeyButMask::CONTROL)
            | u16::from(KeyButMask::MOD1)
            | u16::from(KeyButMask::MOD2)
            | u16::from(KeyButMask::MOD3)
            | u16::from(KeyButMask::MOD4)
            | u16::from(KeyButMask::MOD5)
            | u16::from(KeyButMask::BUTTON1)
            | u16::from(KeyButMask::BUTTON2)
            | u16::from(KeyButMask::BUTTON3)
            | u16::from(KeyButMask::BUTTON4)
            | u16::from(KeyButMask::BUTTON5);
        Ok(mask & relevant != 0)
    }

    fn send_event(
        &self,
        kind: u8,
        detail: u8,
        root: u32,
        x: i16,
        y: i16,
    ) -> Result<(), &'static str> {
        #[cfg(test)]
        {
            let remaining = self.force_send_failure_at.get();
            if remaining == 1 {
                self.force_send_failure_at.set(0);
                return Err("INTERNAL");
            } else if remaining > 1 {
                self.force_send_failure_at.set(remaining - 1);
            }
        }
        let cookie = self
            .conn
            .xtest_fake_input(kind, detail, 0, root, x, y, 0)
            .map_err(|_| "INTERNAL")?;
        cookie.check().map_err(|_| "INTERNAL")
    }

    // Test-only seam (see `force_send_failure_at`'s own doc comment): arms the NEXT `n`th
    // upcoming `send_event` call to synthetically fail instead of reaching the X server —
    // e.g. `force_send_failure_in(2)` before an `act_click` call fails that click's press
    // (the 2nd event it sends, after the leading Motion) while letting the Motion
    // actually happen for real.
    #[cfg(test)]
    pub(crate) fn force_send_failure_in(&self, n: u32) {
        self.force_send_failure_at.set(n);
    }

    // Test-only introspection: whether a button is currently retained (Confirmed or
    // Uncertain) and attributed to `owner` — lets a test in another module (server.rs)
    // verify retention/release without the production code needing to expose `held`
    // itself.
    #[cfg(test)]
    pub(crate) fn is_held_by(&self, owner: &str) -> bool {
        matches!(&self.held, Some((_, held_owner)) if held_owner == owner)
    }

    // Drive 1.1c, test-only seam: arms `act_click`'s one checkpoint (see `mid_click_gate`'s
    // own doc comment). Returns `(proceed, arrived)`: the test calls `arrived.recv()` to
    // learn, deterministically, that the worker has genuinely reached the checkpoint and
    // is now paused there — not merely "probably by now" — then does whatever it needs to
    // concurrently (e.g. trigger an emergency stop) before calling `proceed.send(())` to
    // release it.
    #[cfg(test)]
    pub(crate) fn arm_mid_click_gate(
        &self,
    ) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        *self.mid_click_gate.lock().unwrap() = Some((arrived_tx, proceed_rx));
        (proceed_tx, arrived_rx)
    }

    // No-op unless armed by `arm_mid_click_gate` — a production build never constructs a
    // gate, so this is always a free, immediate return there.
    #[cfg(test)]
    fn test_checkpoint(&self) {
        if let Some((arrived, proceed)) = self.mid_click_gate.lock().unwrap().take() {
            let _ = arrived.send(());
            let _ = proceed.recv();
        }
    }

    #[cfg(not(test))]
    fn test_checkpoint(&self) {}

    fn button_code(button: Button) -> u8 {
        match button {
            Button::Left => 1,
            Button::Middle => 2,
            Button::Right => 3,
        }
    }

    // Drive 1.1b, review precision: `physical_effect` on an error distinguishes "nothing
    // was ever sent to the X server" (safe for a client to retry under a fresh
    // clientActionId) from "a physical event was sent, or its own delivery could not be
    // confirmed" (Uncertain — see server.rs's dedup classification). The rule is simply
    // "before vs. at-or-after the first send_event call": every early return via `?`
    // before that point converts through ActuationFailure's `From<&'static str>` (always
    // `physical_effect: false`); every point at or after it is marked explicitly `true`,
    // including the send_event call itself failing (its own success is unconfirmed, not
    // proven false).
    pub fn act_move(
        &mut self,
        target: ActuationTarget,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        if self.held.is_some() {
            // Review fix: a move while a button is left retained (Confirmed or
            // Uncertain, resolved or not) must be refused outright — moving the pointer
            // while a button is physically down could drag whatever that button is
            // pressed over, an effect this call's own caller never asked for. Nothing
            // sent yet, safe to reject.
            return Err("BUSY".into());
        }
        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        let (root, x, y) = self.resolve_target(&target)?;
        // Review fix: refuse to move the pointer while a real user already has a button
        // or relevant modifier down — synthesizing motion underneath that could itself
        // produce an unintended drag.
        if self.foreign_input_held(root)? {
            return Err("HELD_INPUT".into());
        }
        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        self.send_event(MOTION_NOTIFY_EVENT, 0, root, x, y)
            .map_err(|code| ActuationFailure {
                code,
                physical_effect: true,
            })
    }

    pub fn act_click(
        &mut self,
        target: ActuationTarget,
        button: Button,
        owner: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        if self.held.is_some() {
            // Review fix: this is no longer merely defensive — a button left in
            // `Uncertain` state (press/release send or confirmation failed) MUST block
            // every new action until it's resolved, by this or another session. Nothing
            // sent yet, so safe to reject outright.
            return Err("BUSY".into());
        }
        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        let (root, x, y) = self.resolve_target(&target)?;
        // Review fix: refuse to press on top of input a real user is already
        // physically holding down — our own bookkeeping is `None` here (checked above),
        // so any relevant bit on the real pointer can only be external, not ours.
        if self.foreign_input_held(root)? {
            return Err("HELD_INPUT".into());
        }
        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        self.send_event(MOTION_NOTIFY_EVENT, 0, root, x, y)
            .map_err(|code| ActuationFailure {
                code,
                physical_effect: true,
            })?;
        self.test_checkpoint();

        // From here on a physical event has already reached the X server (the motion
        // above) — every outcome below, success or failure, carries physical_effect:
        // true. Re-validate AFTER the pointer actually moved — hovering can itself
        // change the interface (tooltips, hover states, menus opening) enough to
        // invalidate the original target. Only geometry/identity/receiver are
        // re-checked here; the transformed coordinates themselves are a deterministic
        // function of the (anchor, frame size, point) already validated and cannot
        // change between calls.
        if cancel() {
            return Err(ActuationFailure {
                code: "ACTION_CANCELLED",
                physical_effect: true,
            });
        }
        self.resolve_target(&target)
            .map_err(|code| ActuationFailure {
                code,
                physical_effect: true,
            })?;

        // Review fix: re-check foreign input immediately before BUTTON_PRESS, not only
        // before the initial Motion — a real user could press a button or modifier
        // during the window between the two, and the Motion itself does not retain
        // anything that would make a stale check here safe to skip.
        if self
            .foreign_input_held(root)
            .map_err(|code| ActuationFailure {
                code,
                physical_effect: true,
            })?
        {
            return Err(ActuationFailure {
                code: "HELD_INPUT",
                physical_effect: true,
            });
        }

        if cancel() {
            return Err(ActuationFailure {
                code: "ACTION_CANCELLED",
                physical_effect: true,
            });
        }
        let code = Self::button_code(button);
        // Review fix: mark the actuator as (tentatively) retained BEFORE attempting the
        // press, not after a confirmed success — the moment we call send_event we no
        // longer know for certain the server didn't receive and act on it, even if the
        // call itself returns an error (e.g. a confirmation round-trip timeout). Only a
        // successful round-trip upgrades this to `Confirmed`; any failure here must leave
        // it `Uncertain` rather than rolling it back to `None`.
        self.held = Some((Held::Uncertain(code), owner.to_owned()));
        if let Err(err) = self.send_event(BUTTON_PRESS_EVENT, code, root, x, y) {
            return Err(ActuationFailure {
                code: err,
                physical_effect: true,
            });
        }
        self.held = Some((Held::Confirmed(code), owner.to_owned()));

        // Release is unconditional from this point on — never gated by cancel, geometry,
        // or receiver checks. A pressed-but-unreleased button is strictly worse than a
        // click whose target moved after the press; this is the one event in the whole
        // sequence that must always be attempted regardless of anything else. If it
        // fails, `held` must NOT be cleared — it downgrades back to `Uncertain` (consistent
        // with `release_all`'s own failure handling below): we no longer know for certain
        // whether the release itself landed, only that a press did at some point, so this
        // must be treated exactly like any other unconfirmed retention — never silently
        // left reporting `Confirmed` as if the release attempt had never happened.
        match self.send_event(BUTTON_RELEASE_EVENT, code, root, x, y) {
            Ok(()) => {
                self.held = None;
                Ok(())
            }
            Err(err) => {
                self.held = Some((Held::Uncertain(code), owner.to_owned()));
                Err(ActuationFailure {
                    code: err,
                    physical_effect: true,
                })
            }
        }
    }

    // Best-effort, but never silently declares the actuator clean: only clears `held`
    // when a release is actually sent and its own confirmation round-trip succeeds.
    // Review fix (session ownership): only releases state this `owner` session itself
    // caused to be held — a session with no retained button, or one held by a DIFFERENT
    // session, is a no-op success (never reveals or touches another session's state).
    // Returns `false` only when it WAS this session's own retained button but release
    // could not be confirmed — the caller maps that to a non-retryable uncertain result.
    pub fn release_all(&mut self, owner: &str) -> bool {
        let Some((held, held_owner)) = &self.held else {
            return true;
        };
        if held_owner != owner {
            return true;
        }
        let code = held.code();
        // Uses the cached `root` (set once at connect() time) rather than a fresh
        // geometry() query, since the whole point of this path is to still work when the
        // window itself may already be half-gone.
        match self.send_event(BUTTON_RELEASE_EVENT, code, self.root, 0, 0) {
            Ok(()) => {
                self.held = None;
                true
            }
            Err(_) => {
                self.held = Some((Held::Uncertain(code), owner.to_owned()));
                false
            }
        }
    }

    // Drive 1.1c: the global, ownership-agnostic twin of `release_all` — reserved
    // exclusively for the emergency-stop path (never exposed per-session over IPC; see
    // server.rs's `emergency` module). Releases whatever is currently retained
    // regardless of which session's id caused it, since an emergency stop does not know
    // or care which session is responsible — only that nothing stays physically pressed.
    // Same confirm-before-clearing contract as `release_all`: never declares the
    // actuator clean without an actual confirmed release.
    pub fn emergency_release(&mut self) -> bool {
        let Some((held, owner)) = &self.held else {
            return true;
        };
        let code = held.code();
        let owner = owner.clone();
        match self.send_event(BUTTON_RELEASE_EVENT, code, self.root, 0, 0) {
            Ok(()) => {
                self.held = None;
                true
            }
            Err(_) => {
                self.held = Some((Held::Uncertain(code), owner));
                false
            }
        }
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

// Drive 1.1b: real Xvfb/GTK regression for the X11 actuation backend — exercised
// directly, in-process, never through the IPC socket (there is no public op to reach
// yet; see server.rs's Service::actuation_physically_available). Mirrors the existing
// Vision 1-3 convention (docs/VISION-3.md): only runs under the AIVOR_TEST_XVFB=1
// wrapper (xvfb-run + dbus-run-session), skipping cleanly under plain `cargo test`.
#[cfg(test)]
mod xvfb_tests {
    use super::*;
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, ChildStdout, Command, Stdio},
        time::{Duration, Instant},
    };
    use x11rb::protocol::xproto::ConfigureWindowAux;

    fn xvfb_ready() -> Option<String> {
        if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
            return None;
        }
        std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
    }

    struct Fixture {
        child: Child,
        stdout: BufReader<ChildStdout>,
    }

    impl Fixture {
        fn spawn(script: &str, args: &[&str]) -> Self {
            let mut child = Command::new("python3")
                .arg(format!(
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/{}"),
                    script
                ))
                .args(args)
                .stdout(Stdio::piped())
                .spawn()
                .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
            let stdout = BufReader::new(child.stdout.take().unwrap());
            Self { child, stdout }
        }

        fn next_line(&mut self) -> Value {
            let mut line = String::new();
            self.stdout
                .read_line(&mut line)
                .expect("fixture stdout closed unexpectedly");
            assert!(!line.is_empty(), "fixture exited without producing output");
            serde_json::from_str(line.trim()).expect("fixture emitted invalid JSON")
        }

        fn window(&mut self) -> u32 {
            self.next_line()["window"].as_u64().unwrap() as u32
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn capture_once(x11: &mut X11) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(5);
        x11.capture(deadline, &|| true)
            .expect("capture must succeed against the real fixture window")
    }

    fn button_center(snapshot: &Snapshot) -> [i64; 2] {
        let perception = snapshot
            .perception
            .as_ref()
            .expect("X11 backend must report perception");
        let rect = perception["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "Click me")
            .expect("AT-SPI must expose the clickable button")["rect"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect::<Vec<_>>();
        let [x, y, w, h]: [i64; 4] = rect.try_into().unwrap();
        [x + w / 2, y + h / 2]
    }

    fn target_from(snapshot: &Snapshot, point: [i64; 2]) -> ActuationTarget {
        ActuationTarget {
            anchor_rect: snapshot.window_rect.unwrap(),
            frame_size: [snapshot.width, snapshot.height],
            point,
        }
    }

    #[test]
    fn real_click_on_a_gtk_button_actually_toggles_its_application_state() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);

        x11.act_click(target, Button::Left, "owner-a", &|| false)
            .expect("the click must be accepted against an unoccluded, unchanged target");

        let click = fixture.next_line();
        assert_eq!(
            click["clicked"], 1,
            "the GTK button's own click handler must have actually fired — not merely that XTest accepted the request"
        );
    }

    #[test]
    fn coordinates_still_land_correctly_when_the_frame_was_downscaled() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        // Large enough that capture's own divisor logic (capture/x11.rs's `capture()`)
        // downscales the frame — the transform in resolve_target must still land on the
        // real button through that scaling, not just at 1:1.
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["2200", "1300"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        assert!(
            snapshot.width < 2200,
            "this scenario requires the capture to have actually downscaled, got {}",
            snapshot.width
        );
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);

        x11.act_click(target, Button::Left, "owner-a", &|| false)
            .expect("the click must still land correctly through a downscaled frame");
        assert_eq!(fixture.next_line()["clicked"], 1);
    }

    #[test]
    fn an_occluding_window_refuses_the_click_before_sending_any_physical_event() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);

        // Same technique as the existing Vision 3 occlusion regression
        // (tests/xvfb_e2e.py): a second, larger window placed at the same origin, mapped
        // after the target, covers it at the X11 stacking level.
        let mut decoy = Fixture::spawn("x11_fixture.py", &["500", "300", "decoy"]);
        let _ = decoy.next_line(); // wait for its own announce — confirms it is mapped

        let result = x11.act_click(target, Button::Left, "owner-a", &|| false);
        assert_eq!(
            result,
            Err(ActuationFailure {
                code: "TARGET_OCCLUDED",
                physical_effect: false
            })
        );
    }

    #[test]
    fn a_geometry_change_since_capture_refuses_the_click() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);

        // Move the real window after the frame was captured — the stale anchor must be
        // rejected with zero tolerance, never "close enough".
        x11.conn
            .configure_window(window, &ConfigureWindowAux::new().x(220).y(180))
            .unwrap()
            .check()
            .unwrap();

        let result = x11.act_click(target, Button::Left, "owner-a", &|| false);
        assert_eq!(
            result,
            Err(ActuationFailure {
                code: "TARGET_CHANGED",
                physical_effect: false
            })
        );
    }

    #[test]
    fn release_all_actually_releases_a_physically_pressed_button() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);
        let (root, root_x, root_y) = x11.resolve_target(&target).unwrap();

        x11.send_event(BUTTON_PRESS_EVENT, 1, root, root_x, root_y)
            .unwrap();
        x11.held = Some((Held::Confirmed(1), "owner-a".to_owned()));
        let pressed = x11.conn.query_pointer(root).unwrap().reply().unwrap().mask;
        assert_ne!(
            u16::from(pressed) & u16::from(KeyButMask::BUTTON1),
            0,
            "the real X server must show button 1 as physically down after a real press"
        );

        assert!(x11.release_all("owner-a"));
        assert_eq!(x11.held, None);
        let released = x11.conn.query_pointer(root).unwrap().reply().unwrap().mask;
        assert_eq!(
            u16::from(released) & u16::from(KeyButMask::BUTTON1),
            0,
            "release_all must leave no button physically stuck down at the X11 level"
        );
    }

    #[test]
    fn release_all_does_not_touch_a_button_held_by_a_different_session() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);
        let (root, root_x, root_y) = x11.resolve_target(&target).unwrap();

        x11.send_event(BUTTON_PRESS_EVENT, 1, root, root_x, root_y)
            .unwrap();
        x11.held = Some((Held::Confirmed(1), "owner-a".to_owned()));

        assert!(
            x11.release_all("owner-b"),
            "a session releasing resources it never held must see a no-op success, never a failure"
        );
        assert_eq!(
            x11.held,
            Some((Held::Confirmed(1), "owner-a".to_owned())),
            "owner-a's retained button must be untouched by owner-b's release_all"
        );

        assert!(x11.release_all("owner-a"));
        assert_eq!(x11.held, None);
    }

    #[test]
    fn a_press_send_failure_leaves_the_actuator_uncertain_and_blocks_new_actions() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);

        // act_click's own event order is Motion (1st), then Press (2nd) — arming failure
        // #2 fails the press specifically, while the Motion still really happens.
        x11.force_send_failure_in(2);
        let result = x11.act_click(target, Button::Left, "owner-a", &|| false);
        assert_eq!(
            result,
            Err(ActuationFailure {
                code: "INTERNAL",
                physical_effect: true,
            }),
            "a failed press must be reported with physical_effect: true — its delivery is unconfirmed, never proven false"
        );
        assert_eq!(
            x11.held,
            Some((Held::Uncertain(1), "owner-a".to_owned())),
            "a press whose own send/confirm failed must retain Uncertain, never roll back to None"
        );

        // Review requirement: a pending (Confirmed OR Uncertain) retention must block
        // every new action until resolved.
        assert_eq!(
            x11.act_click(
                target_from(&snapshot, point),
                Button::Left,
                "owner-a",
                &|| false
            ),
            Err(ActuationFailure {
                code: "BUSY",
                physical_effect: false,
            })
        );
        assert_eq!(
            x11.act_move(target_from(&snapshot, point), &|| false),
            Err(ActuationFailure {
                code: "BUSY",
                physical_effect: false,
            })
        );

        // Cleanup: the real release attempt here is unforced and genuinely succeeds —
        // nothing was ever actually pressed on the real server (the synthetic failure
        // intercepted before reaching it), so this is a true no-op release, not a
        // physical button coming up.
        assert!(x11.release_all("owner-a"));
        assert_eq!(x11.held, None);
    }

    #[test]
    fn a_release_send_failure_after_a_confirmed_press_leaves_the_actuator_uncertain() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);
        let (root, _, _) = x11.resolve_target(&target).unwrap();

        // Event order: Motion (1st), Press (2nd, real — a physical press DOES land on
        // the server), Release (3rd, synthetically failed).
        x11.force_send_failure_in(3);
        let result = x11.act_click(target, Button::Left, "owner-a", &|| false);
        assert_eq!(
            result,
            Err(ActuationFailure {
                code: "INTERNAL",
                physical_effect: true,
            })
        );
        assert_eq!(
            x11.held,
            Some((Held::Uncertain(1), "owner-a".to_owned())),
            "a release whose own send/confirm failed must downgrade to Uncertain — never stay reported as a confirmed-but-untouched press, and never silently clear to None"
        );
        let pressed = x11.conn.query_pointer(root).unwrap().reply().unwrap().mask;
        assert_ne!(
            u16::from(pressed) & u16::from(KeyButMask::BUTTON1),
            0,
            "the press genuinely landed on the real X server before the release's own confirmation failed"
        );

        // A real release_all afterward (no synthetic failure armed anymore) must
        // actually clear the real, physically-pressed button.
        assert!(x11.release_all("owner-a"));
        assert_eq!(x11.held, None);
        let released = x11.conn.query_pointer(root).unwrap().reply().unwrap().mask;
        assert_eq!(u16::from(released) & u16::from(KeyButMask::BUTTON1), 0);
    }

    #[test]
    fn act_move_refuses_a_foreign_button_held_by_real_input() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let mut fixture = Fixture::spawn("x11_click_fixture.py", &["420", "270"]);
        let window = fixture.window();
        let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
        let snapshot = capture_once(&mut x11);
        let point = button_center(&snapshot);
        let target = target_from(&snapshot, point);
        let (root, root_x, root_y) = x11.resolve_target(&target).unwrap();

        // Simulate a REAL user's button, entirely outside this X11 instance's own
        // bookkeeping — a raw XTest press sent directly against the connection, which is
        // indistinguishable (by design — XTest has no "this is synthetic" flag at the
        // protocol level) from genuine physical input.
        x11.conn
            .xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, root, root_x, root_y, 0)
            .unwrap()
            .check()
            .unwrap();

        assert_eq!(
            x11.act_move(target, &|| false),
            Err(ActuationFailure {
                code: "HELD_INPUT",
                physical_effect: false,
            }),
            "must refuse to move the pointer while a real button is already down"
        );
        assert_eq!(x11.held, None, "nothing of ours was ever touched");

        // Cleanup: release the raw, foreign-simulated press directly (not through
        // release_all, which only ever touches state WE caused to be held).
        x11.conn
            .xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, root_x, root_y, 0)
            .unwrap()
            .check()
            .unwrap();
    }
}
