// SPDX-License-Identifier: GPL-3.0-only

//! Color temperature to gamma ramp conversion.

/// Color temperature, in kelvin, at which the display is left untinted.
pub const NEUTRAL_TEMPERATURE: u32 = 6500;

/// Approximate RGB white point of a black body at `kelvin`, unnormalized, in 0..=255.
///
/// Uses Tanner Helland's curve fit of the CIE 1964 10° black body color data, the
/// same approximation many night light tools use.
fn blackbody(kelvin: f64) -> [f64; 3] {
    let t = kelvin / 100.0;

    let red = if t <= 66.0 {
        255.0
    } else {
        329.698_727_446 * (t - 60.0).powf(-0.133_204_759_2)
    };

    let green = if t <= 66.0 {
        99.470_802_586_1 * t.ln() - 161.119_568_166_1
    } else {
        288.122_169_528_3 * (t - 60.0).powf(-0.075_514_849_2)
    };

    let blue = if t >= 66.0 {
        255.0
    } else if t <= 19.0 {
        0.0
    } else {
        138.517_731_223_1 * (t - 10.0).ln() - 305.044_792_730_7
    };

    [red, green, blue].map(|c| c.clamp(0.0, 255.0))
}

/// Per-channel multipliers in 0.0..=1.0 for `kelvin`, normalized so that
/// [`NEUTRAL_TEMPERATURE`] maps to white.
pub fn white_point(kelvin: u32) -> [f64; 3] {
    let neutral = blackbody(f64::from(NEUTRAL_TEMPERATURE));
    let color = blackbody(f64::from(kelvin));
    std::array::from_fn(|i| (color[i] / neutral[i]).clamp(0.0, 1.0))
}

/// Builds a linear gamma ramp of `size` entries per channel for `kelvin`, laid out as
/// the gamma-control protocol expects: all red values, then green, then blue.
pub fn gamma_ramp(kelvin: u32, size: usize) -> Vec<u16> {
    let white = white_point(kelvin);
    let mut ramp = Vec::with_capacity(size * 3);
    let last = size.saturating_sub(1).max(1) as f64;
    for channel in white {
        ramp.extend((0..size).map(|i| {
            let value = (i as f64 / last) * channel * f64::from(u16::MAX);
            value.round().clamp(0.0, f64::from(u16::MAX)) as u16
        }));
    }
    ramp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_is_white() {
        let [r, g, b] = white_point(NEUTRAL_TEMPERATURE);
        assert!((r - 1.0).abs() < 1e-9);
        assert!((g - 1.0).abs() < 1e-9);
        assert!((b - 1.0).abs() < 1e-9);
    }

    #[test]
    fn warmer_temperatures_reduce_blue() {
        let [r4, g4, b4] = white_point(4000);
        let [_, g2, b2] = white_point(2500);
        assert!((r4 - 1.0).abs() < 1e-9, "red stays full below 6600 K");
        assert!(b4 < 1.0 && g4 < 1.0);
        assert!(b4 < g4, "blue drops faster than green");
        assert!(b2 < b4 && g2 < g4, "lower temperatures are warmer");
        let [_, _, b1] = white_point(1000);
        assert_eq!(b1, 0.0);
    }

    #[test]
    fn ramp_layout() {
        let ramp = gamma_ramp(NEUTRAL_TEMPERATURE, 256);
        assert_eq!(ramp.len(), 768);
        for channel in ramp.chunks_exact(256) {
            assert_eq!(channel[0], 0);
            assert_eq!(channel[255], u16::MAX);
            assert!(channel.windows(2).all(|w| w[0] <= w[1]));
        }

        let warm = gamma_ramp(3000, 256);
        assert_eq!(warm[255], u16::MAX, "red top");
        assert!(
            warm[2 * 256 + 255] < u16::MAX / 2 + u16::MAX / 4,
            "blue top reduced"
        );
    }
}
