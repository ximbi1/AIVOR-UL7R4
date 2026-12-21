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
            }),
            Self::X11(backend) => backend.capture(deadline, allowed),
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
