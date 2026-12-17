use jpeg_encoder::{ColorType, Encoder};

pub const WIDTH: usize = 64;
pub const HEIGHT: usize = 48;
pub const FRAME_BYTES: usize = WIDTH * HEIGHT * 3;

pub fn capture() -> Vec<u8> {
    let mut pixels = Vec::with_capacity(FRAME_BYTES);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let color = match (x < WIDTH / 2, y < HEIGHT / 2) {
                (true, true) => [224, 52, 48],
                (false, true) => [52, 184, 76],
                (true, false) => [48, 80, 224],
                (false, false) => [236, 208, 64],
            };
            pixels.extend_from_slice(&color);
        }
    }
    pixels
}

#[derive(Clone, Copy)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Region {
    pub const FULL: Self = Self {
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
    };

    pub fn from_wire(values: [u64; 4]) -> Option<Self> {
        let [x, y, width, height] = values.map(|n| usize::try_from(n).ok());
        let region = Self {
            x: x?,
            y: y?,
            width: width?,
            height: height?,
        };
        (region.width > 0
            && region.height > 0
            && region.x.checked_add(region.width)? <= WIDTH
            && region.y.checked_add(region.height)? <= HEIGHT)
            .then_some(region)
    }

    pub fn jpeg(self, pixels: &[u8]) -> Result<Vec<u8>, jpeg_encoder::EncodingError> {
        let mut cropped = Vec::with_capacity(self.width * self.height * 3);
        for y in self.y..self.y + self.height {
            let start = (y * WIDTH + self.x) * 3;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_and_crops_are_deterministic() {
        let pixels = capture();
        assert_eq!(pixels.len(), FRAME_BYTES);
        assert_eq!(pixels, capture());
        let image = Region::FULL.jpeg(&pixels).unwrap();
        assert_eq!(image, Region::FULL.jpeg(&capture()).unwrap());
        assert_eq!(&image[..2], &[0xff, 0xd8]);
        let left = Region::from_wire([0, 0, 16, 16]).unwrap();
        let right = Region::from_wire([48, 0, 16, 16]).unwrap();
        assert_ne!(left.jpeg(&pixels).unwrap(), right.jpeg(&pixels).unwrap());
    }

    #[test]
    fn rejects_empty_out_of_bounds_and_overflowing_rectangles() {
        for region in [[0, 0, 0, 1], [64, 0, 1, 1], [1, 0, u64::MAX, 1]] {
            assert!(Region::from_wire(region).is_none());
        }
    }
}
