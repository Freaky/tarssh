//! Non-cryptographic PRNG and endlessh-style random SSH banner line generator.
//!
//! NOT FOR CRYPTOGRAPHY. This generator exists solely to produce unpredictable,
//! non-fingerprinted printable ASCII pre-banner lines for the SSH tarpit without
//! pulling in external crates or opening files after Landlock is applied.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::{SystemTime, UNIX_EPOCH};

/// Minimum valid `--max-line-length` (1 printable ASCII byte + `"\r\n"`).
pub const MIN_LINE_LENGTH: u8 = 3;
/// Maximum valid `--max-line-length` (RFC 4253 line limit, including `"\r\n"`).
pub const MAX_LINE_LENGTH: u8 = 255;
/// Default `--max-line-length` (matches endlessh's default).
pub const DEFAULT_MAX_LINE_LENGTH: u8 = 32;

const ASCII_FIRST: u8 = 32; // ' '
const ASCII_LAST: u8 = 126; // '~'
const ASCII_COUNT: u64 = (ASCII_LAST - ASCII_FIRST) as u64 + 1; // 95

/// SplitMix64 non-cryptographic PRNG used to generate random banner lines.
///
/// Must be seeded once at start-up before privilege drop and sandboxing
/// (Landlock forbids opening files afterwards).
#[derive(Debug, Clone)]
pub struct RandomBanner {
    state: u64,
}

impl RandomBanner {
    /// Seed from OS randomness via `std::collections::hash_map::RandomState`,
    /// mixed with the current time and process ID.
    ///
    /// Call once at start-up before dropping privileges or applying Landlock.
    pub fn from_os_seed() -> Self {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = u64::from(std::process::id());

        let mut h1 = RandomState::new().build_hasher();
        h1.write_u128(now_nanos);
        h1.write_u64(pid);
        let a = h1.finish();

        let mut h2 = RandomState::new().build_hasher();
        h2.write_u64(a);
        h2.write_u128(now_nanos.rotate_left(37));
        let b = h2.finish();

        Self::from_seed(a ^ b.rotate_left(19))
    }

    /// Deterministic constructor from an explicit 64-bit seed (for tests).
    pub fn from_seed(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64-bit SplitMix64 output. Not cryptographically secure.
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform integer in `0..bound` using rejection sampling (no modulo bias).
    fn next_bounded(&mut self, bound: u64) -> u64 {
        debug_assert!(bound > 0);
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let v = self.next_u64();
            if v >= threshold {
                return v % bound;
            }
        }
    }

    /// Generate one random printable ASCII banner line into `buf` and return the
    /// populated slice.
    ///
    /// * Total length `L` is uniform in `3..=max_line_length` (including `"\r\n"`).
    /// * The first `L - 2` bytes are uniform in printable ASCII `32..=126`.
    /// * Terminated by `"\r\n"`.
    /// * Never starts with `"SSH-"` (regenerates if it does).
    ///
    /// Panics if `max_line_length < MIN_LINE_LENGTH`.
    pub fn next_line<'a>(
        &mut self,
        buf: &'a mut [u8; MAX_LINE_LENGTH as usize],
        max_line_length: u8,
    ) -> &'a [u8] {
        self.generate_line(buf, max_line_length, |rng, bound| rng.next_bounded(bound))
    }

    fn generate_line<'a, F>(
        &mut self,
        buf: &'a mut [u8; MAX_LINE_LENGTH as usize],
        max_line_length: u8,
        mut draw: F,
    ) -> &'a [u8]
    where
        F: FnMut(&mut Self, u64) -> u64,
    {
        assert!(
            max_line_length >= MIN_LINE_LENGTH,
            "max_line_length must be >= {}",
            MIN_LINE_LENGTH
        );
        let len_span = u64::from(max_line_length - MIN_LINE_LENGTH) + 1;
        loop {
            let len = usize::from(MIN_LINE_LENGTH) + draw(self, len_span) as usize;
            let payload_len = len - 2;
            for b in &mut buf[..payload_len] {
                *b = ASCII_FIRST + draw(self, ASCII_COUNT) as u8;
            }
            buf[payload_len] = b'\r';
            buf[payload_len + 1] = b'\n';
            if !buf[..len].starts_with(b"SSH-") {
                return &buf[..len];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quickcheck::quickcheck;

    fn assert_valid_line(line: &[u8], max_len: u8) {
        assert!(
            line.len() >= usize::from(MIN_LINE_LENGTH) && line.len() <= usize::from(max_len),
            "length {} outside {}..={}",
            line.len(),
            MIN_LINE_LENGTH,
            max_len
        );
        assert!(line.ends_with(b"\r\n"), "line does not end with CRLF");
        assert!(
            !line.starts_with(b"SSH-"),
            "line must never start with SSH-"
        );
        for &b in &line[..line.len() - 2] {
            assert!(
                (ASCII_FIRST..=ASCII_LAST).contains(&b),
                "byte {} outside printable ASCII 32..=126",
                b
            );
        }
    }

    quickcheck! {
        fn generated_lines_satisfy_invariants(seed: u64, raw_max: u8) -> bool {
            let max_len = MIN_LINE_LENGTH + (raw_max % (MAX_LINE_LENGTH - MIN_LINE_LENGTH + 1));
            let mut rng = RandomBanner::from_seed(seed);
            let mut buf = [0u8; MAX_LINE_LENGTH as usize];
            for _ in 0..64 {
                let line = rng.next_line(&mut buf, max_len);
                if line.len() < usize::from(MIN_LINE_LENGTH) || line.len() > usize::from(max_len) {
                    return false;
                }
                if !line.ends_with(b"\r\n") || line.starts_with(b"SSH-") {
                    return false;
                }
                if !line[..line.len() - 2].iter().all(|&b| (ASCII_FIRST..=ASCII_LAST).contains(&b)) {
                    return false;
                }
            }
            true
        }
    }

    #[test]
    fn min_and_max_line_lengths_work() {
        let mut buf = [0u8; MAX_LINE_LENGTH as usize];

        let mut rng_min = RandomBanner::from_seed(1);
        for _ in 0..500 {
            let line = rng_min.next_line(&mut buf, MIN_LINE_LENGTH);
            assert_eq!(line.len(), 3);
            assert_valid_line(line, MIN_LINE_LENGTH);
        }

        let mut rng_max = RandomBanner::from_seed(2);
        let mut saw_short = false;
        let mut saw_long = false;
        for _ in 0..5000 {
            let line = rng_max.next_line(&mut buf, MAX_LINE_LENGTH);
            assert_valid_line(line, MAX_LINE_LENGTH);
            if line.len() == usize::from(MIN_LINE_LENGTH) {
                saw_short = true;
            }
            if line.len() == usize::from(MAX_LINE_LENGTH) {
                saw_long = true;
            }
        }
        assert!(saw_short && saw_long, "expected full 3..=255 length range");
    }

    #[test]
    fn deterministic_for_fixed_seed() {
        let mut a = RandomBanner::from_seed(0xdead_beef_cafe_babe);
        let mut b = RandomBanner::from_seed(0xdead_beef_cafe_babe);
        let mut buf_a = [0u8; MAX_LINE_LENGTH as usize];
        let mut buf_b = [0u8; MAX_LINE_LENGTH as usize];

        for _ in 0..200 {
            let la = a.next_line(&mut buf_a, DEFAULT_MAX_LINE_LENGTH);
            let lb = b.next_line(&mut buf_b, DEFAULT_MAX_LINE_LENGTH);
            assert_eq!(la, lb);
        }
    }

    #[test]
    fn regenerates_if_line_starts_with_ssh_prefix() {
        let mut rng = RandomBanner::from_seed(42);
        let mut buf = [0u8; MAX_LINE_LENGTH as usize];
        // First attempt: length 6 (3 + 3), payload "SSH-".
        // Second attempt: length 6 (3 + 3), payload "ok!!".
        let scripted = [
            3,
            u64::from(b'S' - ASCII_FIRST),
            u64::from(b'S' - ASCII_FIRST),
            u64::from(b'H' - ASCII_FIRST),
            u64::from(b'-' - ASCII_FIRST),
            3,
            u64::from(b'o' - ASCII_FIRST),
            u64::from(b'k' - ASCII_FIRST),
            u64::from(b'!' - ASCII_FIRST),
            u64::from(b'!' - ASCII_FIRST),
        ];
        let mut idx = 0;
        let line = rng.generate_line(&mut buf, 32, |_, bound| {
            let v = scripted[idx];
            idx += 1;
            assert!(v < bound);
            v
        });
        assert_eq!(line, b"ok!!\r\n");
        assert_eq!(idx, scripted.len());
    }

    #[test]
    fn os_seed_produces_valid_lines() {
        let mut rng = RandomBanner::from_os_seed();
        let mut buf = [0u8; MAX_LINE_LENGTH as usize];
        for _ in 0..100 {
            let line = rng.next_line(&mut buf, DEFAULT_MAX_LINE_LENGTH);
            assert_valid_line(line, DEFAULT_MAX_LINE_LENGTH);
        }
    }
}
