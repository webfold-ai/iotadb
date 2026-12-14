//! A deterministic pseudo-random generator.
//!
//! The simulation's whole point is that a failure is reproducible from a **seed**, so the
//! generator is part of the contract: it must not depend on the platform, the clock, the address
//! space or any dependency's version. It is therefore written out here — xorshift64\* seeded
//! through splitmix64 — rather than pulled from a crate whose algorithm could change under us.
//!
//! The same seed produces the same sequence on every machine, every run. That is what makes a
//! failing seed worth keeping.

/// A deterministic generator.
///
/// xorshift64\* over a splitmix64-expanded seed.
#[derive(Clone, Debug)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// A generator for `seed`. The seed is expanded with splitmix64 first, so that small seeds
    /// (`0`, `1`, `2`, ...) still produce well-separated streams.
    #[must_use]
    pub fn new(seed: u64) -> Rng {
        Rng {
            state: splitmix64(seed),
        }
    }

    /// The next 64 bits.
    pub fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value in `0..n` (`0` when `n == 0`). The modulo bias is below 2^-64 for any `n` this
    /// simulation uses, and the bias is constant for a given seed, so it cannot make a failure
    /// irreproducible.
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next_u64() % n
        }
    }

    /// A value in `lo..=hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.below(hi - lo + 1)
    }

    /// A uniform element of `items` (`None` when empty).
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            None
        } else {
            let i = self.below(items.len() as u64) as usize;
            Some(&items[i])
        }
    }

    /// `true` with probability `num / den`.
    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        if den == 0 {
            return false;
        }
        self.below(den) < num
    }
}

/// splitmix64 — used only to expand a seed into a well-mixed xorshift state.
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A stable 64-bit seed from a name (FNV-1a). The same scenario name always yields the same
/// seed, on every machine, so a scenario file can be committed and replayed by anyone.
#[must_use]
pub fn seed_from_name(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_gives_the_same_sequence() {
        let a: Vec<u64> = (0..16)
            .scan(Rng::new(42), |r, _| Some(r.next_u64()))
            .collect();
        let b: Vec<u64> = (0..16)
            .scan(Rng::new(42), |r, _| Some(r.next_u64()))
            .collect();
        assert_eq!(a, b);
    }

    #[test]
    fn different_seeds_give_different_sequences() {
        let a: Vec<u64> = (0..16)
            .scan(Rng::new(1), |r, _| Some(r.next_u64()))
            .collect();
        let b: Vec<u64> = (0..16)
            .scan(Rng::new(2), |r, _| Some(r.next_u64()))
            .collect();
        assert_ne!(a, b);
    }

    #[test]
    fn near_seeds_are_not_correlated() {
        // splitmix64's job: seed 1 and seed 2 must not produce neighbouring streams.
        let a: Vec<u64> = (0..8)
            .scan(Rng::new(1), |r, _| Some(r.next_u64()))
            .collect();
        let b: Vec<u64> = (0..8)
            .scan(Rng::new(2), |r, _| Some(r.next_u64()))
            .collect();
        let same = a.iter().zip(&b).filter(|(x, y)| x == y).count();
        assert_eq!(same, 0);
    }

    #[test]
    fn below_stays_in_range() {
        let mut r = Rng::new(7);
        for _ in 0..1000 {
            let v = r.below(10);
            assert!(v < 10);
        }
        assert_eq!(r.below(0), 0);
    }

    #[test]
    fn a_name_maps_to_a_stable_seed() {
        assert_eq!(
            seed_from_name("journal-crash"),
            seed_from_name("journal-crash")
        );
        assert_ne!(
            seed_from_name("journal-crash"),
            seed_from_name("journal-enospc")
        );
    }
}
