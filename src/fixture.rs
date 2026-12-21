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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Region;

    #[test]
    fn fixture_and_crops_are_deterministic() {
        let pixels = capture();
        assert_eq!(pixels.len(), FRAME_BYTES);
        assert_eq!(pixels, capture());
        let image = Region::FULL.jpeg(&pixels, WIDTH).unwrap();
        assert_eq!(image, Region::FULL.jpeg(&capture(), WIDTH).unwrap());
        assert_eq!(&image[..2], &[0xff, 0xd8]);
        let left = Region::from_wire([0, 0, 16, 16], WIDTH, HEIGHT).unwrap();
        let right = Region::from_wire([48, 0, 16, 16], WIDTH, HEIGHT).unwrap();
        assert_ne!(
            left.jpeg(&pixels, WIDTH).unwrap(),
            right.jpeg(&pixels, WIDTH).unwrap()
        );
    }

    #[test]
    fn rejects_empty_out_of_bounds_and_overflowing_rectangles() {
        for region in [[0, 0, 0, 1], [64, 0, 1, 1], [1, 0, u64::MAX, 1]] {
            assert!(Region::from_wire(region, WIDTH, HEIGHT).is_none());
        }
    }
}
