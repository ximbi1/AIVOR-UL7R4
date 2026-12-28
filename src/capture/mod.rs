mod atspi;
mod pixels;
mod x11;

use jpeg_encoder::{ColorType, Encoder};
use serde_json::Value;

use crate::fixture;
pub use x11::X11;

#[derive(Default)]
pub enum Backend {
    #[default]
    Fixture,
    X11(Box<X11>),
}

pub struct Snapshot {
    pub pixels: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub perception: Option<Value>,
    // Drive 1.1b: the window's rect in root-window coordinates at the exact moment this
    // snapshot was captured — `None` for the fixture backend (no real window, no sensible
    // coordinate space to act on). This is the anchor a later act_click/act_move against
    // this same frame transforms its frame-pixel coordinates through, and re-validates
    // (zero tolerance) against the window's CURRENT geometry before sending anything.
    pub window_rect: Option<[i32; 4]>,
}

// Drive 1.1b: everything an actuation call against a specific, already-captured frame
// needs to transform frame-pixel coordinates into real root-window coordinates, and for
// the X11 backend to revalidate that the anchor still matches current geometry before
// acting. Fixture has no window at all, so it never constructs one of these for anything
// but immediate rejection.
pub struct ActuationTarget {
    pub anchor_rect: [i32; 4],
    pub frame_size: [usize; 2],
    pub point: [i64; 2],
}

#[derive(Clone, Copy)]
pub enum Button {
    Left,
    Middle,
    Right,
}

// Drive 1.1b: distinguishes "refused before touching hardware" from "a physical event
// was already sent (or its own confirmation failed) when this happened" — the exact
// distinction the dedup table needs to tell Rejected (safe to let a client retry with a
// fresh id) from Uncertain (never silently retried, by anyone). `physical_effect: false`
// is the default via the `From<&'static str>` conversion below, which every early,
// pre-flight `?`-propagated error uses — a call site must explicitly opt into `true` at
// the exact point a send_event call has been made or attempted.
#[derive(Debug, PartialEq, Eq)]
pub struct ActuationFailure {
    pub code: &'static str,
    pub physical_effect: bool,
}

impl From<&'static str> for ActuationFailure {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            physical_effect: false,
        }
    }
}

impl Backend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Fixture => "fixture",
            Self::X11(_) => "x11",
        }
    }

    pub fn capture(
        &mut self,
        deadline: std::time::Instant,
        allowed: &impl Fn() -> bool,
    ) -> Result<Snapshot, &'static str> {
        match self {
            Self::Fixture => Ok(Snapshot {
                pixels: fixture::capture(),
                width: fixture::WIDTH,
                height: fixture::HEIGHT,
                perception: None,
                window_rect: None,
            }),
            Self::X11(backend) => backend.capture(deadline, allowed),
        }
    }

    // Drive 1.1b: `cancel` is checked immediately before EVERY individual physical event
    // this call may send (motion, then press, then release for a click) — never only
    // once up front. It folds together the cooperative-stop flag, the actuation ticket's
    // own generation, and the client socket's liveness; the caller (server.rs) owns what
    // exactly that means, this layer only calls it at the right moments.
    pub fn act_move(
        &mut self,
        target: ActuationTarget,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        match self {
            Self::Fixture => Err("ACTUATION_UNSUPPORTED".into()),
            Self::X11(backend) => backend.act_move(target, cancel),
        }
    }

    pub fn act_click(
        &mut self,
        target: ActuationTarget,
        button: Button,
        owner: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        match self {
            Self::Fixture => Err("ACTUATION_UNSUPPORTED".into()),
            Self::X11(backend) => backend.act_click(target, button, owner, cancel),
        }
    }

    // Drive 1.2a: presses and releases a combination of named keys against the bound
    // window. See `X11::act_key`'s own doc comment for the full security design (focus
    // verification before every press, self-aware foreign-input guard, validate-then-act
    // for the whole combination).
    pub fn act_key(
        &mut self,
        keys: &[String],
        owner: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        match self {
            Self::Fixture => Err("ACTUATION_UNSUPPORTED".into()),
            Self::X11(backend) => backend.act_key(keys, owner, cancel),
        }
    }

    // Drive 1.2b: types a short string of text, character by character, against the
    // bound window. See `X11::act_type`'s own doc comment for the full security design
    // (whole-string resolution against one coherent keymap/state reading, per-character
    // self-containment, cumulative physical-effect tracking).
    pub fn act_type(
        &mut self,
        text: &str,
        owner: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), ActuationFailure> {
        match self {
            Self::Fixture => Err("ACTUATION_UNSUPPORTED".into()),
            Self::X11(backend) => backend.act_type(text, owner, cancel),
        }
    }

    // Best-effort, but never silently declares the actuator clean: releases only what
    // `owner`'s own session caused to be retained, and only reports `true` once a release
    // is actually confirmed by the server. A no-op (returns `true`) for the fixture
    // backend (it never holds anything) and for a session that holds nothing of its own.
    pub fn release_all(&mut self, owner: &str) -> bool {
        match self {
            Self::Fixture => true,
            Self::X11(backend) => backend.release_all(owner),
        }
    }

    // Drive 1.1c: the global, ownership-agnostic release reserved for the emergency-stop
    // path — see `X11::emergency_release`'s own doc comment. Never exposed per-session
    // over IPC.
    pub fn emergency_release(&mut self) -> bool {
        match self {
            Self::Fixture => true,
            Self::X11(backend) => backend.emergency_release(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Region {
    #[cfg(test)]
    pub const FULL: Self = Self {
        x: 0,
        y: 0,
        width: crate::fixture::WIDTH,
        height: crate::fixture::HEIGHT,
    };

    pub fn from_wire(values: [u64; 4], frame_width: usize, frame_height: usize) -> Option<Self> {
        let [x, y, width, height] = values.map(|n| usize::try_from(n).ok());
        let region = Self {
            x: x?,
            y: y?,
            width: width?,
            height: height?,
        };
        (region.width > 0
            && region.height > 0
            && region.x.checked_add(region.width)? <= frame_width
            && region.y.checked_add(region.height)? <= frame_height)
            .then_some(region)
    }

    pub fn jpeg(
        self,
        pixels: &[u8],
        frame_width: usize,
    ) -> Result<Vec<u8>, jpeg_encoder::EncodingError> {
        let mut cropped = Vec::with_capacity(self.width * self.height * 3);
        for y in self.y..self.y + self.height {
            let start = (y * frame_width + self.x) * 3;
            cropped.extend_from_slice(&pixels[start..start + self.width * 3]);
        }
        let mut jpeg = Vec::new();
        Encoder::new(&mut jpeg, 85).encode(
            &cropped,
            self.width as u16,
            self.height as u16,
            ColorType::Rgb,
        )?;
        Ok(jpeg)
    }
}
