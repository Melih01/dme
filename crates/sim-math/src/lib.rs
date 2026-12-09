//! Deterministic math layer.
//!
//! Simulation code must not call `std`'s float functions (`f32::sin` etc.): they go to
//! the platform's C library and the last bit can differ between x86 and ARM.
//! Every function here goes to the pure-Rust `libm` implementation; `+ - * / sqrt`
//! are already identical on every platform per IEEE 754.
//!
//! Vector types come from `glam`; the workspace builds `glam` with the `libm` and
//! `scalar-math` features, so calls like `Quat::from_rotation_y` are deterministic too.

#![forbid(unsafe_code)]

pub use glam::{Mat3, Mat4, Quat, Vec2, Vec3};

mod rng;
pub use rng::Rng;

/// Deterministic equivalents of scalar float functions.
pub mod scalar {
    pub const PI: f32 = core::f32::consts::PI;
    pub const TAU: f32 = core::f32::consts::TAU;

    #[inline]
    pub fn sin(x: f32) -> f32 {
        libm::sinf(x)
    }
    #[inline]
    pub fn cos(x: f32) -> f32 {
        libm::cosf(x)
    }
    #[inline]
    pub fn sin_cos(x: f32) -> (f32, f32) {
        (libm::sinf(x), libm::cosf(x))
    }
    #[inline]
    pub fn tan(x: f32) -> f32 {
        libm::tanf(x)
    }
    #[inline]
    pub fn asin(x: f32) -> f32 {
        libm::asinf(x)
    }
    #[inline]
    pub fn acos(x: f32) -> f32 {
        libm::acosf(x)
    }
    #[inline]
    pub fn atan(x: f32) -> f32 {
        libm::atanf(x)
    }
    #[inline]
    pub fn atan2(y: f32, x: f32) -> f32 {
        libm::atan2f(y, x)
    }
    #[inline]
    pub fn exp(x: f32) -> f32 {
        libm::expf(x)
    }
    #[inline]
    pub fn ln(x: f32) -> f32 {
        libm::logf(x)
    }
    #[inline]
    pub fn log2(x: f32) -> f32 {
        libm::log2f(x)
    }
    #[inline]
    pub fn powf(x: f32, y: f32) -> f32 {
        libm::powf(x, y)
    }
    #[inline]
    pub fn hypot(x: f32, y: f32) -> f32 {
        libm::hypotf(x, y)
    }
    #[inline]
    pub fn cbrt(x: f32) -> f32 {
        libm::cbrtf(x)
    }
    #[inline]
    pub fn tanh(x: f32) -> f32 {
        libm::tanhf(x)
    }
    /// IEEE 754 square root is correctly rounded on every platform; this is still the single entry point.
    #[inline]
    pub fn sqrt(x: f32) -> f32 {
        libm::sqrtf(x)
    }
    #[inline]
    pub fn floor(x: f32) -> f32 {
        libm::floorf(x)
    }
    #[inline]
    pub fn ceil(x: f32) -> f32 {
        libm::ceilf(x)
    }
    #[inline]
    pub fn round(x: f32) -> f32 {
        libm::roundf(x)
    }
    #[inline]
    pub fn abs(x: f32) -> f32 {
        libm::fabsf(x)
    }
    /// Returns `lo` for NaN input; does not depend on `f32::clamp`'s NaN behavior.
    #[inline]
    pub fn clamp(x: f32, lo: f32, hi: f32) -> f32 {
        if x > hi {
            hi
        } else if x >= lo {
            x
        } else {
            lo
        }
    }
    #[inline]
    pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
        a + (b - a) * t
    }
}

#[cfg(test)]
mod tests {
    use super::scalar::*;
    use super::*;
    use xxhash_rust::xxh3::Xxh3;

    /// Digest of the output bits of every function over a wide input set.
    /// This constant was generated on x86-64; the test must yield the same value on other architectures.
    const GOLDEN: u128 = 0xc5d45a511625aab6a453eb7dd1a034f0;

    fn digest() -> u128 {
        let mut h = Xxh3::new();
        let mut rng = Rng::new(0x5EED, 7);
        let mut feed = |f: f32| h.update(&f.to_bits().to_le_bytes());
        for i in 0..20_000u32 {
            let small = (rng.next_f32() - 0.5) * 20.0;
            let unit = rng.next_f32() * 2.0 - 1.0;
            let pos = rng.next_f32() * 1000.0 + 1.0e-3;
            let big = (i as f32 - 10_000.0) * 37.123;
            feed(sin(small));
            feed(cos(small));
            feed(sin(big));
            feed(cos(big));
            feed(tan(small));
            feed(asin(unit));
            feed(acos(unit));
            feed(atan(small));
            feed(atan2(small, unit));
            feed(exp(unit * 8.0));
            feed(ln(pos));
            feed(log2(pos));
            feed(powf(pos, unit * 3.0));
            feed(hypot(small, big));
            feed(cbrt(big));
            feed(tanh(small));
            feed(sqrt(pos));
            let q = Quat::from_euler(glam::EulerRot::YXZ, small, unit, small * 0.3);
            let v = q * Vec3::new(unit, small, 1.0);
            feed(v.x);
            feed(v.y);
            feed(v.z);
            feed(v.normalize_or_zero().length());
            let (axis, angle) = q.to_axis_angle();
            feed(axis.x);
            feed(angle);
        }
        h.digest128()
    }

    #[test]
    fn golden_bits() {
        let d = digest();
        assert_eq!(d, GOLDEN, "sim-math output changed: {d:#034x}");
    }

    #[test]
    fn clamp_is_total() {
        assert_eq!(clamp(f32::NAN, -1.0, 1.0), -1.0);
        assert_eq!(clamp(5.0, -1.0, 1.0), 1.0);
        assert_eq!(clamp(0.25, -1.0, 1.0), 0.25);
    }
}
