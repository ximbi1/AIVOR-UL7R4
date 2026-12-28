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
            ConnectionExt as _, EventMask, ImageFormat, ImageOrder, KEY_PRESS_EVENT,
            KEY_RELEASE_EVENT, KeyButMask, MOTION_NOTIFY_EVENT, MapState, VisualClass,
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
    //
    // Drive 1.2a: generalized from a single `Option` to a small, bounded collection —
    // a key combination can leave MULTIPLE physical inputs retained at once (e.g. a
    // combo that fails mid-sequence, or simply a modifier held while its final key is
    // about to be pressed), where a click only ever retains one button. Bounded by
    // `MAX_HELD` (never more than `keysyms::MAX_COMBO_LEN`, since that's the most any
    // single combo can press); `act_click`/`act_move`/`act_key` all still refuse to
    // START while this is non-empty, exactly as the old `is_some()` check did.
    held: Vec<HeldEntry>,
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
    // Drive 1.2a, test-only seam: same shape and purpose as `mid_click_gate`, but for
    // `act_key` — paused right after its FIRST key press lands (see
    // `test_key_checkpoint`'s own doc comment).
    #[cfg(test)]
    mid_key_gate:
        std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    // Drive 1.2b, test-only seam: same shape and purpose as `mid_key_gate`, but for
    // `act_type` — paused right after a character has been fully pressed, released, and
    // confirmed (see `test_type_checkpoint`'s own doc comment).
    #[cfg(test)]
    mid_type_gate:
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

    fn to_uncertain(self) -> Held {
        Held::Uncertain(self.code())
    }
}

// Drive 1.2a: which physical input class a `HeldEntry` represents — a button and a key
// never share a code space, so this also disambiguates which XTest release event
// (`BUTTON_RELEASE_EVENT` vs `KEY_RELEASE_EVENT`) a given entry needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HeldKind {
    Button,
    Key,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct HeldEntry {
    kind: HeldKind,
    held: Held,
    owner: String,
}

// A combo can press at most `keysyms::MAX_COMBO_LEN` keys; one extra slot of headroom
// costs nothing and avoids the bound being exactly as tight as the one thing that fills
// it.
const MAX_HELD: usize = crate::keysyms::MAX_COMBO_LEN + 1;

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
            held: Vec::new(),
            #[cfg(test)]
            force_send_failure_at: std::cell::Cell::new(0),
            #[cfg(test)]
            mid_click_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            mid_key_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            mid_type_gate: std::sync::Mutex::new(None),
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

    // Drive 1.2a, review condition 1: the window that currently has X11 input focus
    // must BE the bound window, or a descendant of it (a child widget, e.g. a GTK
    // `Entry`) — reuses `is_window_or_descendant` (already proven correct for the
    // click/move "effective receiver" check) in the opposite, but equally valid,
    // direction: "is the window that genuinely has focus us, or part of us". The
    // special focus values `None` (0) and `PointerRoot` (1), defined by the X11
    // protocol itself (the same two sentinel window IDs `SendEvent`'s destination
    // uses), can never be verified with confidence and are treated as a hard refusal,
    // never as "probably fine". A query failure is refused identically — this function
    // only ever answers "may we act", never "something went wrong, proceed anyway".
    fn focus_is_within_bound_window(&self, root: u32) -> Result<bool, &'static str> {
        let focus = self
            .conn
            .get_input_focus()
            .map_err(|_| "FOCUS_UNVERIFIABLE")?
            .reply()
            .map_err(|_| "FOCUS_UNVERIFIABLE")?
            .focus;
        if focus == 0 || focus == 1 {
            // None or PointerRoot.
            return Ok(false);
        }
        Ok(self.is_window_or_descendant(focus, root))
    }

    // Drive 1.2a, review condition 2: like `foreign_input_held`, but for `act_key` —
    // which, unlike click/move, legitimately holds entries in `self.held` WHILE still
    // composing a combo (a modifier already pressed, about to press the final key).
    // Those must never cause the combo to reject itself as "foreign". Deliberately does
    // NOT call `foreign_input_held` itself: that function's modifier bits (Shift,
    // Control, Mod1-5) reflect the exact same core keyboard state a modifier WE just
    // pressed would also set, with no way to tell "ours" from "real" at that
    // resolution — reusing it here would make a combo reject its own first modifier.
    // Buttons are checked directly (a key combo can never itself be holding a button —
    // `act_click`/`act_move` already require `held` to be empty to even start, so any
    // button bit here is unambiguously foreign); every key, modifier or not, is checked
    // via `query_keymap`'s full 256-keycode bitmap, excluding exactly the keycodes THIS
    // combo itself currently holds. A query failure refuses outright — ambiguity is
    // never treated as "clear".
    fn foreign_input_held_excluding_self(&self, root: u32) -> Result<bool, &'static str> {
        let button_mask = u16::from(
            self.conn
                .query_pointer(root)
                .map_err(|_| "INTERNAL")?
                .reply()
                .map_err(|_| "INTERNAL")?
                .mask,
        );
        let buttons = u16::from(KeyButMask::BUTTON1)
            | u16::from(KeyButMask::BUTTON2)
            | u16::from(KeyButMask::BUTTON3)
            | u16::from(KeyButMask::BUTTON4)
            | u16::from(KeyButMask::BUTTON5);
        if button_mask & buttons != 0 {
            return Ok(true);
        }
        let keymap = self
            .conn
            .query_keymap()
            .map_err(|_| "INTERNAL")?
            .reply()
            .map_err(|_| "INTERNAL")?
            .keys;
        // X11 keycodes start at 8; bit `keycode` of the 256-bit map (32 bytes) is set
        // while that key is physically down.
        for keycode in 8u16..256 {
            let byte = usize::from(keycode / 8);
            let bit = keycode % 8;
            if keymap[byte] & (1 << bit) == 0 {
                continue;
            }
            let code = keycode as u8;
            if self
                .held
                .iter()
                .any(|entry| entry.kind == HeldKind::Key && entry.held.code() == code)
            {
                continue; // ours — already accounted for, not foreign.
            }
            return Ok(true);
        }
        Ok(false)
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
        self.held.iter().any(|entry| entry.owner == owner)
    }

    // Test-only introspection: whether a KEY (not a button) is currently retained and
    // attributed to `owner`.
    #[cfg(test)]
    pub(crate) fn is_key_held_by(&self, owner: &str) -> bool {
        self.held
            .iter()
            .any(|entry| entry.kind == HeldKind::Key && entry.owner == owner)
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

    // Drive 1.2a, test-only seam: same shape as `arm_mid_click_gate`, for `act_key`'s
    // own checkpoint (see `test_key_checkpoint`'s own doc comment).
    #[cfg(test)]
    pub(crate) fn arm_mid_key_gate(
        &self,
    ) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        *self.mid_key_gate.lock().unwrap() = Some((arrived_tx, proceed_rx));
        (proceed_tx, arrived_rx)
    }

    #[cfg(test)]
    fn test_key_checkpoint(&self) {
        if let Some((arrived, proceed)) = self.mid_key_gate.lock().unwrap().take() {
            let _ = arrived.send(());
            let _ = proceed.recv();
        }
    }

    #[cfg(not(test))]
    fn test_key_checkpoint(&self) {}

    // Drive 1.2b, test-only seam: same shape as `arm_mid_key_gate`, for `act_type`'s own
    // checkpoint (see `test_type_checkpoint`'s own doc comment).
    #[cfg(test)]
    pub(crate) fn arm_mid_type_gate(
        &self,
    ) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        *self.mid_type_gate.lock().unwrap() = Some((arrived_tx, proceed_rx));
        (proceed_tx, arrived_rx)
    }

    #[cfg(test)]
    fn test_type_checkpoint(&self) {
        if let Some((arrived, proceed)) = self.mid_type_gate.lock().unwrap().take() {
            let _ = arrived.send(());
            let _ = proceed.recv();
        }
    }

    #[cfg(not(test))]
    fn test_type_checkpoint(&self) {}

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
        if !self.held.is_empty() {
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
        if !self.held.is_empty() {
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
        self.held.push(HeldEntry {
            kind: HeldKind::Button,
            held: Held::Uncertain(code),
            owner: owner.to_owned(),
        });
        if let Err(err) = self.send_event(BUTTON_PRESS_EVENT, code, root, x, y) {
            return Err(ActuationFailure {
                code: err,
                physical_effect: true,
            });
        }
        if let Some(entry) = self.held.last_mut() {
            entry.held = Held::Confirmed(code);
        }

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
                self.held.pop();
                Ok(())
            }
            Err(err) => {
                if let Some(entry) = self.held.last_mut() {
                    entry.held = Held::Uncertain(code);
                }
                Err(ActuationFailure {
                    code: err,
                    physical_effect: true,
                })
            }
        }
    }

    // Drive 1.2a: presses, then releases, a combination of named keys (e.g.
    // `["ctrl","c"]`) against the bound window. Mirrors `act_click`'s own discipline —
    // nothing physical happens until every pre-condition is verified, every event is
    // individually confirmed, and release is unconditional once the first key has
    // actually been pressed.
    pub fn act_key(
        &mut self,
        keys: &[String],
        owner: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        if !self.held.is_empty() {
            return Err("BUSY".into());
        }
        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        if !self.current() {
            return Err("TARGET_CHANGED".into());
        }
        let root = self.geometry().map_err(|_| "TARGET_CHANGED")?.root;

        // Review condition 4: the WHOLE combination is resolved and validated — shape,
        // duplicates, unknown/ambiguous names, and known global shortcuts — before any
        // physical event may be sent for it.
        let resolved = crate::keysyms::resolve_combo(&self.conn, keys)?;

        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        // Review condition 1: focus is checked BEFORE the very first press too, not
        // only before each subsequent one inside the loop below.
        if !self.focus_is_within_bound_window(root)? {
            return Err("FOCUS_UNVERIFIABLE".into());
        }
        if self.foreign_input_held_excluding_self(root)? {
            return Err("HELD_INPUT".into());
        }

        // Review condition 1: `press_error` captures the FIRST interruption (cancel,
        // focus loss, foreign input, a press send itself failing) without returning
        // immediately — every path below `break`s out of the loop instead, so the
        // unconditional release pass after it ALWAYS runs, even when the interruption
        // is "the focus moved away". Losing focus (or any other mid-combo
        // interruption) must never block releasing what was already genuinely
        // pressed.
        let mut press_error: Option<ActuationFailure> = None;
        for &code in &resolved {
            if cancel() {
                press_error = Some(ActuationFailure {
                    code: "ACTION_CANCELLED",
                    physical_effect: !self.held.is_empty(),
                });
                break;
            }
            // Review condition 1: re-verified before EVERY press, not just the first —
            // a focus change mid-combo must stop any FURTHER key from being pressed.
            match self.focus_is_within_bound_window(root) {
                Ok(true) => {}
                Ok(false) => {
                    press_error = Some(ActuationFailure {
                        code: "FOCUS_UNVERIFIABLE",
                        physical_effect: !self.held.is_empty(),
                    });
                    break;
                }
                Err(code) => {
                    press_error = Some(ActuationFailure {
                        code,
                        physical_effect: !self.held.is_empty(),
                    });
                    break;
                }
            }
            match self.foreign_input_held_excluding_self(root) {
                Ok(false) => {}
                Ok(true) => {
                    press_error = Some(ActuationFailure {
                        code: "HELD_INPUT",
                        physical_effect: !self.held.is_empty(),
                    });
                    break;
                }
                Err(code) => {
                    press_error = Some(ActuationFailure {
                        code,
                        physical_effect: !self.held.is_empty(),
                    });
                    break;
                }
            }
            // Review fix (round 2, finding 2): re-checked immediately after the
            // focus/foreign-input queries and before THIS key's own Press — mirrors
            // `act_click`'s own pattern of re-checking `cancel()` right before
            // BUTTON_PRESS, not only once at the top of the iteration.
            if cancel() {
                press_error = Some(ActuationFailure {
                    code: "ACTION_CANCELLED",
                    physical_effect: !self.held.is_empty(),
                });
                break;
            }
            self.held.push(HeldEntry {
                kind: HeldKind::Key,
                held: Held::Uncertain(code),
                owner: owner.to_owned(),
            });
            if self.held.len() > MAX_HELD {
                // Unreachable in practice (`resolve_combo` already bounds `keys` to
                // `MAX_COMBO_LEN`), kept as a hard backstop rather than trusting that
                // invariant silently forever.
                press_error = Some(ActuationFailure {
                    code: "COMBINATION_UNSUPPORTED",
                    physical_effect: true,
                });
                break;
            }
            if let Err(err) = self.send_event(KEY_PRESS_EVENT, code, root, 0, 0) {
                press_error = Some(ActuationFailure {
                    code: err,
                    physical_effect: true,
                });
                break;
            }
            if let Some(entry) = self.held.last_mut() {
                entry.held = Held::Confirmed(code);
            }
            // Drive 1.2a, test-only seam: a real integration test can pause here,
            // deterministically, right after the FIRST key of a combo has genuinely
            // landed — e.g. to change real X11 input focus away from the bound window
            // and confirm the combo's NEXT press is refused (review condition 1) while
            // what's already pressed still gets released defensively.
            self.test_key_checkpoint();
        }

        if let Some(err) = press_error {
            self.release_owned(|entry| entry.owner == owner);
            return Err(err);
        }

        // Release is unconditional and in REVERSE order from here (review condition 3)
        // — never gated by cancel or focus. A key left pressed is strictly worse than a
        // combo whose focus moved after the press.
        //
        // Review fix (round 2, finding 3): reuses `release_owned`, which attempts EVERY
        // one of this owner's entries (even after one fails), rather than stopping at
        // the first failure. A release failure on one key must never leave an EARLIER
        // (or later, since this iterates in reverse) key pressed unnecessarily just
        // because a different key's release didn't confirm — only the entries whose
        // release genuinely could not be confirmed remain, each still `Uncertain`.
        if !self.release_owned(|entry| entry.owner == owner) {
            return Err(ActuationFailure {
                code: "ACTION_UNCERTAIN",
                physical_effect: true,
            });
        }
        Ok(())
    }

    // Drive 1.2b: types `text` character by character against the bound window. Unlike
    // `act_key` (which holds a whole combination at once because that's what a
    // combination means), each character here is self-contained — pressed, released,
    // and confirmed before the next one starts — so `held` never carries more than
    // Shift plus one key at a time, and any interruption's blast radius is at most "this
    // one character never completed", never the whole string.
    pub fn act_type(
        &mut self,
        text: &str,
        owner: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        if !self.held.is_empty() {
            return Err("BUSY".into());
        }
        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        if !self.current() {
            return Err("TARGET_CHANGED".into());
        }
        let root = self.geometry().map_err(|_| "TARGET_CHANGED")?.root;

        // Review condition 3: the WHOLE string is resolved against a single coherent
        // keymap/state reading before any physical event may be sent for it. `snapshot`
        // is kept so every subsequent Press can confirm the live keymap hasn't changed
        // since (review finding: the XKB group/lock-state check alone never catches a
        // `ChangeKeyboardMapping` mid-string).
        let (snapshot, shift_keycode, resolved) = crate::keysyms::resolve_text(&self.conn, text)?;

        if cancel() {
            return Err("ACTION_CANCELLED".into());
        }
        if !self.focus_is_within_bound_window(root)? {
            return Err("FOCUS_UNVERIFIABLE".into());
        }
        if self.foreign_input_held_excluding_self(root)? {
            return Err("HELD_INPUT".into());
        }

        // Review condition 1: tracks whether ANY physical event has been sent across the
        // WHOLE string, not just the character currently in progress. A character that
        // completed and released cleanly still leaves `any_press_sent` true, because the
        // text was genuinely partially typed — `act_key` uses
        // `!self.held.is_empty()` for this same purpose, which is correct there (a combo
        // stays retained as a whole until the very end) but would be WRONG here, since
        // `act_type` releases each character before starting the next and `held` is
        // routinely empty between characters even after real, physical progress.
        let mut any_press_sent = false;
        let mut press_error: Option<ActuationFailure> = None;

        for (code, needs_shift) in resolved {
            if needs_shift {
                let shift_code = match shift_keycode {
                    Some(code) => code,
                    None => {
                        // Unreachable in practice (`resolve_text` only resolves this
                        // branch for a character that needed Shift after already
                        // resolving `shift_keycode` itself), kept as a defensive
                        // backstop rather than ever guessing a keycode.
                        press_error = Some(ActuationFailure {
                            code: "TEXT_UNSUPPORTED",
                            physical_effect: any_press_sent,
                        });
                        break;
                    }
                };
                match self.type_press(shift_code, owner, root, cancel, any_press_sent, &snapshot) {
                    Ok(()) => any_press_sent = true,
                    Err(err) => {
                        press_error = Some(err);
                        break;
                    }
                }
            }
            match self.type_press(code, owner, root, cancel, any_press_sent, &snapshot) {
                Ok(()) => any_press_sent = true,
                Err(err) => {
                    press_error = Some(err);
                    break;
                }
            }
            // Release THIS character's press(es) before moving to the next one (review
            // condition 1) — reuses `release_owned`, identical to `act_key`'s own final
            // release pass, just run once per character instead of once for the whole
            // combination. Returns directly on failure (unlike every other branch in
            // this loop, which sets `press_error` and `break`s): `release_owned` has
            // ALREADY made its one attempt at every one of this owner's entries here —
            // falling through to the defensive release after the loop would retry it a
            // second time and could silently succeed for real on that retry, masking a
            // release that could not be confirmed on its real attempt.
            if !self.release_owned(|entry| entry.owner == owner) {
                return Err(ActuationFailure {
                    code: "ACTION_UNCERTAIN",
                    physical_effect: true,
                });
            }
            // Drive 1.2b, test-only seam: a real integration test can pause here,
            // deterministically, right after a character has fully landed and been
            // released — e.g. to cancel mid-string and confirm exactly the already-typed
            // prefix survives, with nothing retained and nothing retried.
            self.test_type_checkpoint();
        }

        if let Some(err) = press_error {
            // Defensive release is never conditioned on anything above: whatever is
            // still in `held` for this owner (the in-progress character's Shift and/or
            // key, if the interruption landed mid-character) is released
            // unconditionally here — exactly like `act_key`'s own final release pass.
            self.release_owned(|entry| entry.owner == owner);
            return Err(err);
        }
        Ok(())
    }

    // Shared by `act_type`'s per-character loop: revalidates cancellation, focus,
    // foreign input, keyboard state, and the keymap itself (review conditions 2 and 3)
    // immediately before THIS specific Press — called once for Shift and once for the
    // character key, never just once per character — then pushes, sends, and confirms
    // it. `physical_effect` on any failure BEFORE the push reflects the operation's
    // cumulative `any_press_sent` (review condition 1), not just this character; a
    // failure on the send itself (or anything after the push) is always
    // `physical_effect: true`.
    fn type_press(
        &mut self,
        code: u8,
        owner: &str,
        root: u32,
        cancel: &dyn Fn() -> bool,
        any_press_sent: bool,
        snapshot: &crate::keysyms::KeymapSnapshot,
    ) -> Result<(), ActuationFailure> {
        if cancel() {
            return Err(ActuationFailure {
                code: "ACTION_CANCELLED",
                physical_effect: any_press_sent,
            });
        }
        match self.focus_is_within_bound_window(root) {
            Ok(true) => {}
            Ok(false) => {
                return Err(ActuationFailure {
                    code: "FOCUS_UNVERIFIABLE",
                    physical_effect: any_press_sent,
                });
            }
            Err(code) => {
                return Err(ActuationFailure {
                    code,
                    physical_effect: any_press_sent,
                });
            }
        }
        match self.foreign_input_held_excluding_self(root) {
            Ok(false) => {}
            Ok(true) => {
                return Err(ActuationFailure {
                    code: "HELD_INPUT",
                    physical_effect: any_press_sent,
                });
            }
            Err(code) => {
                return Err(ActuationFailure {
                    code,
                    physical_effect: any_press_sent,
                });
            }
        }
        // Review condition 3: repeated immediately before every single Press, not only
        // once up front — if the active layout or a lock/latch changes mid-string, stop
        // sending further characters rather than risk the wrong symbol.
        if crate::keysyms::keyboard_state_is_supported(&self.conn) != Some(true) {
            return Err(ActuationFailure {
                code: "KEYBOARD_STATE_UNSUPPORTED",
                physical_effect: any_press_sent,
            });
        }
        // Review fix: the XKB group/lock-state check above does not catch a keymap
        // CONTENT change (`ChangeKeyboardMapping`) with the group and lock state both
        // left unchanged — every keycode `resolve_text` already resolved would silently
        // stop meaning what it meant. Re-reads the live keymap and compares it against
        // the exact snapshot resolution used, immediately before every Press.
        if crate::keysyms::keymap_matches_live(&self.conn, snapshot) != Some(true) {
            return Err(ActuationFailure {
                code: "KEYMAP_CHANGED",
                physical_effect: any_press_sent,
            });
        }
        if cancel() {
            return Err(ActuationFailure {
                code: "ACTION_CANCELLED",
                physical_effect: any_press_sent,
            });
        }
        self.held.push(HeldEntry {
            kind: HeldKind::Key,
            held: Held::Uncertain(code),
            owner: owner.to_owned(),
        });
        if self.held.len() > MAX_HELD {
            // Unreachable in practice (`act_type` never holds more than Shift plus one
            // key at a time), kept as a hard backstop rather than trusting that
            // invariant silently forever.
            return Err(ActuationFailure {
                code: "TEXT_UNSUPPORTED",
                physical_effect: true,
            });
        }
        if let Err(err) = self.send_event(KEY_PRESS_EVENT, code, root, 0, 0) {
            return Err(ActuationFailure {
                code: err,
                physical_effect: true,
            });
        }
        if let Some(entry) = self.held.last_mut() {
            entry.held = Held::Confirmed(code);
        }
        Ok(())
    }

    // Best-effort, but never silently declares the actuator clean: only clears a `held`
    // entry when its release is actually sent and its own confirmation round-trip
    // succeeds. Review fix (session ownership): only releases entries this `owner`
    // session itself caused to be held — anything held by a DIFFERENT session (or
    // nothing at all) is left untouched (never reveals or touches another session's
    // state). Returns `false` if ANY of this owner's own entries could not be confirmed
    // released — the caller maps that to a non-retryable uncertain result.
    //
    // Drive 1.2a: generalized from a single button to the whole `held` collection —
    // released in REVERSE of the order they were acquired (review condition 3), covering
    // keys exactly like buttons. A failure on one entry never stops the attempt on the
    // others (best-effort covers as much as it genuinely can), but each entry's own
    // confirmation is independent: nothing is ever declared clean without it.
    pub fn release_all(&mut self, owner: &str) -> bool {
        self.release_owned(|entry| entry.owner == owner)
    }

    // Drive 1.1c: the global, ownership-agnostic twin of `release_all` — reserved
    // exclusively for the emergency-stop path (never exposed per-session over IPC; see
    // server.rs's `emergency` module). Releases whatever is currently retained
    // regardless of which session's id caused it, since an emergency stop does not know
    // or care which session is responsible — only that nothing stays physically pressed.
    // Same confirm-before-clearing contract as `release_all`: never declares the
    // actuator clean without an actual confirmed release. Drive 1.2a: now also covers
    // retained keys, not just buttons.
    pub fn emergency_release(&mut self) -> bool {
        self.release_owned(|_| true)
    }

    // Shared by `release_all`/`emergency_release`: releases every entry matching
    // `matches`, in reverse acquisition order, using the cached `root` (set once at
    // connect() time) rather than a fresh geometry() query — the whole point of this
    // path is to still work when the window itself may already be half-gone.
    fn release_owned(&mut self, matches: impl Fn(&HeldEntry) -> bool) -> bool {
        let mut all_ok = true;
        let mut index = self.held.len();
        while index > 0 {
            index -= 1;
            if !matches(&self.held[index]) {
                continue;
            }
            let entry = self.held[index].clone();
            let event = match entry.kind {
                HeldKind::Button => BUTTON_RELEASE_EVENT,
                HeldKind::Key => KEY_RELEASE_EVENT,
            };
            match self.send_event(event, entry.held.code(), self.root, 0, 0) {
                Ok(()) => {
                    self.held.remove(index);
                }
                Err(_) => {
                    self.held[index].held = entry.held.to_uncertain();
                    all_ok = false;
                }
            }
        }
        all_ok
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

        // Drive 1.2b: reads the next `{"text": ...}` line emitted by
        // `x11_type_fixture.py`'s `Gtk.Entry::changed` handler — the ACTUAL content a
        // real application ended up with, not merely that a request was accepted.
        fn next_text(&mut self) -> String {
            self.next_line()["text"].as_str().unwrap().to_string()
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
        x11.held.push(HeldEntry {
            kind: HeldKind::Button,
            held: Held::Confirmed(1),
            owner: "owner-a".to_owned(),
        });
        let pressed = x11.conn.query_pointer(root).unwrap().reply().unwrap().mask;
        assert_ne!(
            u16::from(pressed) & u16::from(KeyButMask::BUTTON1),
            0,
            "the real X server must show button 1 as physically down after a real press"
        );

        assert!(x11.release_all("owner-a"));
        assert!(x11.held.is_empty());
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
        x11.held.push(HeldEntry {
            kind: HeldKind::Button,
            held: Held::Confirmed(1),
            owner: "owner-a".to_owned(),
        });

        assert!(
            x11.release_all("owner-b"),
            "a session releasing resources it never held must see a no-op success, never a failure"
        );
        assert_eq!(
            x11.held,
            vec![HeldEntry {
                kind: HeldKind::Button,
                held: Held::Confirmed(1),
                owner: "owner-a".to_owned()
            }],
            "owner-a's retained button must be untouched by owner-b's release_all"
        );

        assert!(x11.release_all("owner-a"));
        assert!(x11.held.is_empty());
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
            vec![HeldEntry {
                kind: HeldKind::Button,
                held: Held::Uncertain(1),
                owner: "owner-a".to_owned()
            }],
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
        assert!(x11.held.is_empty());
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
            vec![HeldEntry {
                kind: HeldKind::Button,
                held: Held::Uncertain(1),
                owner: "owner-a".to_owned()
            }],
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
        assert!(x11.held.is_empty());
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
        assert!(x11.held.is_empty(), "nothing of ours was ever touched");

        // Cleanup: release the raw, foreign-simulated press directly (not through
        // release_all, which only ever touches state WE caused to be held).
        x11.conn
            .xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, root_x, root_y, 0)
            .unwrap()
            .check()
            .unwrap();
    }

    // Drive 1.2a: real Xvfb/GTK regressions for the keyboard-combo actuation backend —
    // same conventions as the click/move tests above (in-process, never through IPC).
    mod act_key_tests {
        use super::*;
        use std::thread;
        use x11rb::protocol::xproto::InputFocus;

        fn set_focus(conn: &RustConnection, window: u32) {
            conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        }

        fn ctrl_k() -> Vec<String> {
            vec!["ctrl".to_string(), "k".to_string()]
        }

        #[test]
        fn a_real_key_combo_succeeds_and_the_application_observes_it() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            x11.act_key(&ctrl_k(), "owner-a", &|| false)
                .expect("a real ctrl+k combo against a focused window must succeed");

            let combo = fixture.next_line();
            assert_eq!(
                combo["combo"], 1,
                "the GTK entry's own key handler must have actually fired — not merely that XTest accepted the request"
            );
            assert!(x11.held.is_empty());
        }

        // Review condition 2: a combo pressing TWO modifiers plus a final key must
        // never reject itself as "foreign input" just because it is, at that moment,
        // physically holding its own earlier modifiers down.
        #[test]
        fn a_combo_with_two_modifiers_does_not_reject_its_own_held_modifiers() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            // Not on the global-shortcut denylist, and not the fixture's own "ctrl+k"
            // trigger — this combo is only meaningful here to prove it is ACCEPTED end
            // to end despite holding two modifiers of its own simultaneously.
            let combo = vec!["ctrl".to_string(), "alt".to_string(), "k".to_string()];
            x11.act_key(&combo, "owner-a", &|| false).expect(
                "a combo must never reject its own already-held modifiers as foreign input",
            );
            assert!(x11.held.is_empty());
        }

        #[test]
        fn an_unverifiable_focus_refuses_the_combo_before_sending_anything() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            let mut decoy = Fixture::spawn("x11_fixture.py", &["200", "150", "decoy"]);
            let decoy_window = decoy.window();
            // Real X11 input focus is on the DECOY window, never the bound one.
            set_focus(&x11.conn, decoy_window);

            let result = x11.act_key(&ctrl_k(), "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "FOCUS_UNVERIFIABLE",
                    physical_effect: false,
                })
            );
            assert!(
                x11.held.is_empty(),
                "nothing must ever be sent without verified focus"
            );
        }

        // Review condition 1: focus is re-verified before EVERY press, not only the
        // first — losing it mid-combo must stop any further key from being pressed,
        // but must NEVER block releasing what was already genuinely pressed.
        #[test]
        fn losing_focus_mid_combo_refuses_the_next_press_but_still_releases_what_was_pressed() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);
            let mut decoy = Fixture::spawn("x11_fixture.py", &["200", "150", "decoy"]);
            let decoy_window = decoy.window();

            let (proceed, arrived) = x11.arm_mid_key_gate();
            let handle = thread::spawn(move || {
                let result = x11.act_key(&ctrl_k(), "owner-a", &|| false);
                (result, x11)
            });

            arrived
                .recv_timeout(Duration::from_secs(5))
                .expect("the first key (ctrl) must land before this timeout");

            // An INDEPENDENT connection — the other thread owns `x11`'s own connection
            // right now — shifts real X11 focus away from the bound window.
            let (focus_conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
            set_focus(&focus_conn, decoy_window);

            proceed.send(()).unwrap();
            let (result, x11) = handle.join().unwrap();

            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "FOCUS_UNVERIFIABLE",
                    physical_effect: true,
                }),
                "the second key (k) must never be pressed once focus moved away"
            );
            assert!(
                x11.held.is_empty(),
                "the modifier already pressed before the focus change must still be released defensively"
            );

            // The fixture's own combo handler must never have fired — 'k' was never
            // pressed.
            drop(fixture);
        }

        // Review fix (round 2, finding 2): a cancellation landing in the exact window
        // after the focus/foreign-input checks but before THIS key's own Press must
        // abort cleanly, with physical_effect: false — nothing has been sent yet for
        // this key, and (being the FIRST key) nothing was held from before either.
        #[test]
        fn a_cancellation_right_before_the_first_press_aborts_before_sending_anything() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            // `cancel()`'s call sequence inside `act_key`, for a 2-key combo, before any
            // key is pressed: (1) top-of-function, (2) post-resolve_combo, (3) loop-top
            // for the first key. Only the 4th call is the one THIS fix adds, right
            // before the first key's own Press — staying `false` through call 3 and
            // `true` from call 4 onward lands the cancellation in exactly that window.
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let cancel = || calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3;

            let result = x11.act_key(&ctrl_k(), "owner-a", &cancel);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "ACTION_CANCELLED",
                    physical_effect: false,
                }),
                "a cancellation before the first Press must report nothing was sent"
            );
            assert!(
                x11.held.is_empty(),
                "the first key must never have been pushed into `held` at all"
            );
            assert!(
                calls.load(std::sync::atomic::Ordering::SeqCst) >= 4,
                "sanity: the new cancel() check right before Press must actually have been reached"
            );
        }

        // Review condition 2: a REAL foreign key already physically held must block the
        // combo before anything of ours is sent — and must not be confused with a key
        // this combo itself is about to press.
        #[test]
        fn a_physically_held_foreign_key_blocks_the_combo_before_sending_anything() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            // A real foreign key (`a`, no relation to our combo) held down directly via
            // XTest on a SEPARATE connection — indistinguishable from genuine physical
            // input at the protocol level, exactly like the button-based foreign-input
            // tests above.
            let a_code = crate::keysyms::keycode_for_keysym(&x11.conn, u32::from(b'a'))
                .expect("the real keymap must be able to produce 'a'");
            x11.conn
                .xtest_fake_input(KEY_PRESS_EVENT, a_code, 0, x11.root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();

            let result = x11.act_key(&ctrl_k(), "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "HELD_INPUT",
                    physical_effect: false,
                })
            );
            assert!(x11.held.is_empty(), "nothing of ours was ever touched");

            x11.conn
                .xtest_fake_input(KEY_RELEASE_EVENT, a_code, 0, x11.root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        }

        // Review condition 3 / round 2 finding 3: a release failure on ONE key must
        // never leave ANOTHER key pressed unnecessarily just because of it —
        // `release_owned` attempts every one of this owner's entries regardless of an
        // earlier failure. Only the entry whose own release genuinely could not be
        // confirmed remains, `Uncertain`, blocking new actions until resolved.
        #[test]
        fn a_release_failure_on_one_key_never_leaves_another_key_pressed_unnecessarily() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let codes = crate::keysyms::resolve_combo(&x11.conn, &ctrl_k()).unwrap();
            let (ctrl_code, k_code) = (codes[0], codes[1]);

            // Event order for a 2-key combo: Press ctrl (1), Press k (2), Release k (3,
            // reverse order, synthetically FAILED), Release ctrl (4, real — must still
            // be attempted and must still succeed).
            x11.force_send_failure_in(3);
            let result = x11.act_key(&ctrl_k(), "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "ACTION_UNCERTAIN",
                    physical_effect: true,
                })
            );
            assert_eq!(
                x11.held.len(),
                1,
                "ctrl's release must have been attempted and confirmed despite k's failing — \
                 only k may remain"
            );
            assert_eq!(
                x11.held[0].held.code(),
                k_code,
                "the retained entry must be k, not ctrl"
            );
            assert_ne!(
                x11.held[0].held.code(),
                ctrl_code,
                "ctrl must never be left pressed just because k's release failed"
            );
            // Confirmed at the real X11 level too, not just our own bookkeeping.
            let keymap = x11.conn.query_keymap().unwrap().reply().unwrap().keys;
            let is_down = |code: u8| keymap[usize::from(code / 8)] & (1 << (code % 8)) != 0;
            assert!(
                !is_down(ctrl_code),
                "ctrl must be genuinely released on the real server"
            );
            assert!(
                is_down(k_code),
                "k's press was real and its failed release never landed"
            );

            // A pending retention must still block every new action.
            assert_eq!(
                x11.act_key(&ctrl_k(), "owner-a", &|| false),
                Err(ActuationFailure {
                    code: "BUSY",
                    physical_effect: false,
                })
            );

            // A real release_all (no synthetic failure armed anymore) must resolve it.
            assert!(x11.release_all("owner-a"));
            assert!(x11.held.is_empty());
        }

        // Review condition 3: the global, ownership-agnostic emergency release must
        // cover retained KEYS exactly like it already covers buttons — exercised here
        // against whatever a release failure leaves behind.
        #[test]
        fn emergency_release_also_releases_a_retained_key_regardless_of_owner() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_key_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            // Event order: Press ctrl (1), Press k (2), Release k (3, failed), Release
            // ctrl (4, real — succeeds, since `release_owned` tries every entry).
            x11.force_send_failure_in(3);
            let result = x11.act_key(&ctrl_k(), "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "ACTION_UNCERTAIN",
                    physical_effect: true,
                })
            );
            assert_eq!(x11.held.len(), 1, "only k should remain retained");
            assert!(x11.is_key_held_by("owner-a"));

            assert!(
                x11.emergency_release(),
                "emergency_release must cover retained keys, not just buttons"
            );
            assert!(x11.held.is_empty());
        }
    }

    // Drive 1.2b: real Xvfb/GTK regressions for the text-typing actuation backend —
    // same in-process conventions as `act_key_tests` above, observing the ACTUAL
    // content of a real `Gtk.Entry` rather than a boolean/counter signal.
    mod act_type_tests {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;
        use x11rb::protocol::xproto::InputFocus;

        const KEYSYM_CAPS_LOCK: u32 = 0xffe5;

        fn set_focus(conn: &RustConnection, window: u32) {
            conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        }

        // Review condition 4: sets the REAL, verified XKB layout identifier for the
        // whole Xvfb session — `es` for Spanish, `es` with variant `cat` for Catalan
        // (`setxkbmap -query` / `localectl list-x11-keymap-variants es` confirm `cat` is
        // a VARIANT of the Spanish layout, with effective identifier `es(cat)`; the
        // top-level XKB layout code `ca` is Canada, never Catalan — not assumed, not
        // used). Safe to mutate global session state here because this project's Xvfb
        // suite always runs with `--test-threads=1`.
        fn set_layout(display: &str, layout: &str, variant: Option<&str>) {
            let mut cmd = std::process::Command::new("setxkbmap");
            cmd.env("DISPLAY", display).arg("-layout").arg(layout);
            if let Some(variant) = variant {
                cmd.arg("-variant").arg(variant);
            }
            assert!(
                cmd.status().unwrap().success(),
                "setxkbmap must succeed under Xvfb"
            );
        }

        fn toggle_caps_lock(conn: &RustConnection, root: u32) {
            let code = crate::keysyms::keycode_for_keysym(conn, KEYSYM_CAPS_LOCK)
                .expect("the real keymap must be able to produce Caps_Lock");
            conn.xtest_fake_input(KEY_PRESS_EVENT, code, 0, root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
            conn.xtest_fake_input(KEY_RELEASE_EVENT, code, 0, root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        }

        // Review fix (round 3): captures a single keycode's EXACT original row — its
        // width (`keysyms_per_keycode`) AND every one of its keysyms, never assumed to
        // be 1 — and restores it on `Drop`, which Rust runs during an unwinding panic
        // from a failed `assert!`/`assert_eq!` just as reliably as on a normal return.
        // Without this, a test that remaps a keycode and then panics on its own
        // assertion would leave the live keymap permanently corrupted for every Xvfb
        // test that runs afterward in the same process.
        struct RestoreKeycodeRow<'c> {
            conn: &'c RustConnection,
            keycode: u8,
            original_per: u8,
            original_keysyms: Vec<u32>,
        }

        impl<'c> RestoreKeycodeRow<'c> {
            fn capture(conn: &'c RustConnection, keycode: u8) -> Self {
                let reply = conn
                    .get_keyboard_mapping(keycode, 1)
                    .unwrap()
                    .reply()
                    .unwrap();
                Self {
                    conn,
                    keycode,
                    original_per: reply.keysyms_per_keycode,
                    original_keysyms: reply.keysyms,
                }
            }
        }

        impl Drop for RestoreKeycodeRow<'_> {
            fn drop(&mut self) {
                let Ok(cookie) = self.conn.change_keyboard_mapping(
                    1,
                    self.keycode,
                    self.original_per,
                    &self.original_keysyms,
                ) else {
                    return;
                };
                let _ = cookie.check();
            }
        }

        #[test]
        fn a_mixed_case_string_is_typed_and_the_application_observes_the_exact_content() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let text = "AivOr 42";
            x11.act_type(text, "owner-a", &|| false)
                .expect("a real mixed-case string against a focused window must succeed");

            let mut last = String::new();
            for _ in 0..text.chars().count() {
                last = fixture.next_text();
            }
            assert_eq!(
                last, text,
                "the GTK entry's own content must match character for character"
            );
            assert!(x11.held.is_empty());
        }

        // Review condition 4: verified against the REAL `es` XKB layout — `ñ`/`Ñ` have a
        // dedicated key (direct, no dead key) under `es(basic)`; `á` does not (it is
        // `dead_acute` + `a`) and must be rejected wholesale, before anything is sent.
        #[test]
        fn spanish_es_layout_types_n_tilde_directly_and_rejects_a_dead_key_accent() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            set_layout(&display, "es", None);
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let text = "Ñoño";
            x11.act_type(text, "owner-a", &|| false)
                .expect("ñ/Ñ must resolve directly under the real \"es\" XKB layout");
            let mut last = String::new();
            for _ in 0..text.chars().count() {
                last = fixture.next_text();
            }
            assert_eq!(last, text);
            assert!(x11.held.is_empty());

            let result = x11.act_type("á", "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "TEXT_UNSUPPORTED",
                    physical_effect: false,
                }),
                "á is a dead-key sequence (dead_acute + a) under \"es\" — never composed, \
                 rejected wholesale"
            );
            assert!(x11.held.is_empty());

            set_layout(&display, "us", None);
        }

        // Review condition 4: verified against the REAL `es(cat)` variant (Catalan is a
        // VARIANT of the Spanish layout, not its own top-level layout — `ca` is Canada).
        // `ç`/`Ç` and the inverted punctuation `¡`/`¿` are all direct keys inherited from
        // `es(basic)`.
        #[test]
        fn catalan_es_cat_variant_types_c_cedilla_and_inverted_punctuation_directly() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            set_layout(&display, "es", Some("cat"));
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            // Deliberately avoids any accented vowel (á/é/í/ó/ú) — those are dead-key
            // sequences inherited from `es(basic)`, same as plain "es" (see the Spanish
            // test above), and out of scope for this increment either way.
            let text = "¡Hola, çÇ?¿";
            x11.act_type(text, "owner-a", &|| false)
                .expect("ç/Ç and ¡/¿ must resolve directly under the real \"es(cat)\" XKB variant");
            let mut last = String::new();
            for _ in 0..text.chars().count() {
                last = fixture.next_text();
            }
            assert_eq!(last, text);
            assert!(x11.held.is_empty());

            set_layout(&display, "us", None);
        }

        #[test]
        fn an_unverifiable_focus_refuses_the_text_before_sending_anything() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            let mut decoy = Fixture::spawn("x11_fixture.py", &["200", "150", "decoy"]);
            let decoy_window = decoy.window();
            set_focus(&x11.conn, decoy_window);

            let result = x11.act_type("hola", "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "FOCUS_UNVERIFIABLE",
                    physical_effect: false,
                })
            );
            assert!(x11.held.is_empty());
        }

        // Review condition 2: focus is re-verified before EVERY Press, including the
        // character press that follows a Shift press within the SAME character — losing
        // focus mid-string must stop any further character, but never block releasing
        // whatever was already genuinely pressed.
        #[test]
        fn losing_focus_mid_string_stops_further_characters_but_releases_what_was_pressed() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);
            let mut decoy = Fixture::spawn("x11_fixture.py", &["200", "150", "decoy"]);
            let decoy_window = decoy.window();

            let (proceed, arrived) = x11.arm_mid_type_gate();
            let handle = thread::spawn(move || {
                let result = x11.act_type("ab", "owner-a", &|| false);
                (result, x11)
            });

            arrived
                .recv_timeout(Duration::from_secs(5))
                .expect("the first character ('a') must land before this timeout");

            let (focus_conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
            set_focus(&focus_conn, decoy_window);

            proceed.send(()).unwrap();
            let (result, x11) = handle.join().unwrap();

            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "FOCUS_UNVERIFIABLE",
                    physical_effect: true,
                }),
                "the second character must never be pressed once focus moved away, but the \
                 first one's own physical effect must still be reported"
            );
            assert!(
                x11.held.is_empty(),
                "the first character was already released before the checkpoint fired"
            );
            assert_eq!(
                fixture.next_text(),
                "a",
                "exactly the already-typed prefix must have landed, nothing more"
            );
        }

        // Review condition 1: a cancellation landing after SEVERAL characters have
        // already completed and been released must still report `physical_effect: true`
        // — `held` being empty between characters must never be mistaken for "nothing
        // happened yet". Also proves the exact written prefix and the absence of any
        // retry or duplication.
        #[test]
        fn a_cancellation_after_several_characters_reports_cumulative_physical_effect() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            // `cancel()`'s call sequence inside `act_type`, for "abc" (no character here
            // needs Shift): (1) top-of-function, (2) post-resolve_text, then per
            // character two calls inside `type_press` (one at its own top, one right
            // before the Press). Calls 1-6 cover the top-level checks plus both
            // characters 'a' and 'b' completing; call 7 is 'c's first check — landing
            // the cancellation there interrupts 'c' before anything of it is sent, with
            // 'a' and 'b' already typed and released.
            let calls = AtomicUsize::new(0);
            let cancel = || calls.fetch_add(1, Ordering::SeqCst) >= 6;

            let result = x11.act_type("abc", "owner-a", &cancel);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "ACTION_CANCELLED",
                    physical_effect: true,
                }),
                "two characters were already typed and released before this cancellation"
            );
            assert!(
                x11.held.is_empty(),
                "'c' must never have been pushed into `held` at all"
            );
            assert_eq!(fixture.next_text(), "a");
            assert_eq!(
                fixture.next_text(),
                "ab",
                "exactly the prefix that completed before cancellation — no retry, no \
                 duplication, and 'c' never arrived"
            );
        }

        // Review condition 2: a REAL foreign key already physically held must block
        // typing before anything of ours is sent.
        #[test]
        fn a_physically_held_foreign_key_blocks_typing_before_sending_anything() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let z_code = crate::keysyms::keycode_for_keysym(&x11.conn, u32::from(b'z'))
                .expect("the real keymap must be able to produce 'z'");
            x11.conn
                .xtest_fake_input(KEY_PRESS_EVENT, z_code, 0, x11.root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();

            let result = x11.act_type("ab", "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "HELD_INPUT",
                    physical_effect: false,
                })
            );
            assert!(x11.held.is_empty());

            x11.conn
                .xtest_fake_input(KEY_RELEASE_EVENT, z_code, 0, x11.root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        }

        // Review condition 1 / 3: a release failure on a character's key must report
        // `ACTION_UNCERTAIN` and never leave anything pressed unnecessarily —
        // `release_owned` attempts every one of this owner's entries regardless of an
        // earlier failure, confirmed here against the real X11 server via `QueryKeymap`.
        #[test]
        fn a_release_failure_reports_action_uncertain_and_leaves_nothing_pressed() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let a_code = crate::keysyms::keycode_for_keysym(&x11.conn, u32::from(b'a'))
                .expect("the real keymap must be able to produce 'a'");

            // Event order for a single lowercase character: Press 'a' (1), Release 'a'
            // (2, synthetically FAILED).
            x11.force_send_failure_in(2);
            let result = x11.act_type("a", "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "ACTION_UNCERTAIN",
                    physical_effect: true,
                })
            );
            assert_eq!(x11.held.len(), 1, "'a' must remain retained, Uncertain");
            assert_eq!(x11.held[0].held.code(), a_code);

            let keymap = x11.conn.query_keymap().unwrap().reply().unwrap().keys;
            let is_down = |code: u8| keymap[usize::from(code / 8)] & (1 << (code % 8)) != 0;
            assert!(
                is_down(a_code),
                "the press was real and its failed release never landed"
            );

            assert_eq!(
                x11.act_type("b", "owner-a", &|| false),
                Err(ActuationFailure {
                    code: "BUSY",
                    physical_effect: false,
                }),
                "a pending retention must still block every new action"
            );

            assert!(x11.release_all("owner-a"));
            assert!(x11.held.is_empty());
            assert_eq!(fixture.next_text(), "a");
        }

        // Review condition: the global, ownership-agnostic emergency release must cover
        // a key retained by `act_type` exactly like it already covers `act_key`'s.
        #[test]
        fn emergency_release_also_releases_a_key_retained_by_act_type() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            x11.force_send_failure_in(2);
            let result = x11.act_type("a", "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "ACTION_UNCERTAIN",
                    physical_effect: true,
                })
            );
            assert_eq!(x11.held.len(), 1);

            assert!(
                x11.emergency_release(),
                "emergency_release must cover a key retained by act_type, not just act_key"
            );
            assert!(x11.held.is_empty());
            assert_eq!(fixture.next_text(), "a");
        }

        // Review condition 3: a locked modifier (Caps Lock) is refused outright —
        // never modified or compensated for — before anything is sent.
        #[test]
        fn a_locked_caps_lock_is_rejected_before_sending_anything() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            toggle_caps_lock(&x11.conn, x11.root);

            let result = x11.act_type("abc", "owner-a", &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "KEYBOARD_STATE_UNSUPPORTED",
                    physical_effect: false,
                }),
                "Caps Lock locked must refuse the whole string before any Press"
            );
            assert!(x11.held.is_empty());

            toggle_caps_lock(&x11.conn, x11.root);
        }

        // Review condition 3: if the keyboard state changes MID-string (here, Caps Lock
        // toggled on between two characters — a real, reproducible proxy for "the
        // layout/state changed while typing", since forcing a genuine non-base XKB
        // GROUP switch isn't reliably reproducible under Xvfb, same limitation already
        // documented for Drive 1.2a's `active_group_is_base`), further characters must
        // stop, and the already-typed prefix must be reported as having had physical
        // effect.
        #[test]
        fn a_keyboard_state_change_mid_string_stops_further_characters() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);
            let root = x11.root;

            let (proceed, arrived) = x11.arm_mid_type_gate();
            let handle = thread::spawn(move || {
                let result = x11.act_type("ab", "owner-a", &|| false);
                (result, x11)
            });

            arrived
                .recv_timeout(Duration::from_secs(5))
                .expect("the first character ('a') must land before this timeout");

            let (state_conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
            toggle_caps_lock(&state_conn, root);

            proceed.send(()).unwrap();
            let (result, x11) = handle.join().unwrap();

            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "KEYBOARD_STATE_UNSUPPORTED",
                    physical_effect: true,
                }),
                "the second character must never be pressed once the state became \
                 untrusted, but the first one's own physical effect must still be reported"
            );
            assert!(x11.held.is_empty());
            assert_eq!(fixture.next_text(), "a");

            toggle_caps_lock(&x11.conn, x11.root);
        }

        // Review fix: the XKB group/lock-state check alone does not catch a keymap
        // CONTENT change (`ChangeKeyboardMapping`) mid-string — the active group and
        // lock state are both left unchanged here, only the mapping itself moves, on an
        // UNRELATED keycode ('z', never 'a' or 'b', the characters actually being
        // typed) — proving the detection compares the whole live keymap against the
        // exact snapshot `resolve_text` used, not just the group/lock state it was
        // already revalidating.
        #[test]
        fn a_keymap_content_change_mid_string_stops_further_characters_even_with_group_and_lock_state_unchanged()
         {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let z_code = crate::keysyms::keycode_for_keysym(&x11.conn, u32::from(b'z'))
                .expect("the real keymap must be able to produce 'z'");

            let (proceed, arrived) = x11.arm_mid_type_gate();
            let handle = thread::spawn(move || {
                let result = x11.act_type("ab", "owner-a", &|| false);
                (result, x11)
            });

            arrived
                .recv_timeout(Duration::from_secs(5))
                .expect("the first character ('a') must land before this timeout");

            let (state_conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
            // Captures the EXACT original row (width and every keysym) and restores it
            // on `Drop` — including if any assertion below panics — rather than a
            // manual restore that a panic would skip entirely.
            let restore = RestoreKeycodeRow::capture(&state_conn, z_code);
            state_conn
                .change_keyboard_mapping(1, z_code, 2, &[u32::from(b'y'), u32::from(b'z')])
                .unwrap()
                .check()
                .unwrap();

            proceed.send(()).unwrap();
            let (result, x11) = handle.join().unwrap();

            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "KEYMAP_CHANGED",
                    physical_effect: true,
                }),
                "the second character must never be pressed once the live keymap diverged \
                 from the one resolution used, but the first one's own physical effect \
                 must still be reported"
            );
            assert!(x11.held.is_empty());
            assert_eq!(fixture.next_text(), "a");

            drop(restore);
        }

        // Review: `MAX_TYPE_LEN` is only useful if it actually fits `actuate()`'s fixed
        // deadline (`wire::IO_TIMEOUT - 150ms`, see `server.rs`) with margin — exercised
        // here against the worst case (every character needs Shift).
        #[test]
        fn the_longest_admitted_string_completes_well_within_the_actuation_deadline() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn("x11_type_fixture.py", &["300", "100"]);
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            set_focus(&x11.conn, window);

            let text: String = "AB"
                .chars()
                .cycle()
                .take(crate::keysyms::MAX_TYPE_LEN)
                .collect();
            let started = Instant::now();
            x11.act_type(&text, "owner-a", &|| false)
                .expect("the longest admitted string must still succeed");
            let elapsed = started.elapsed();

            assert!(
                elapsed < Duration::from_millis(2500),
                "a {}-character all-Shift string took {:?}, leaving too little margin \
                 against actuate()'s ~2.85s budget",
                crate::keysyms::MAX_TYPE_LEN,
                elapsed
            );

            let mut last = String::new();
            for _ in 0..text.chars().count() {
                last = fixture.next_text();
            }
            assert_eq!(last, text);
            assert!(x11.held.is_empty());
        }
    }
}
