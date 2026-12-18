//! Exponential backoff with jitter for reconnects.
//!
//! The delay computation is a pure function of `(attempt, jitter_fraction)`
//! so it can be unit-tested exactly; [`Backoff`] wraps it with a small
//! xorshift PRNG (no extra dependency) for production use.

use std::time::Duration;

/// Reconnect policy: exponential growth from `initial`, capped at `max`,
/// with symmetric jitter of `jitter` (a fraction in `0.0..=1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackoffPolicy {
    /// Delay after the first failure.
    pub initial: Duration,
    /// Hard cap on any single delay (applied after jitter).
    pub max: Duration,
    /// Growth factor per attempt (e.g. `2.0` doubles each time).
    pub multiplier: f64,
    /// Jitter fraction: the actual delay is scaled by a factor in
    /// `[1 - jitter, 1 + jitter]`.
    pub jitter: f64,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        BackoffPolicy {
            initial: Duration::from_millis(200),
            max: Duration::from_secs(30),
            multiplier: 2.0,
            jitter: 0.2,
        }
    }
}

impl BackoffPolicy {
    /// Delay for `attempt` (0-based) given a random fraction in `[0, 1)`.
    ///
    /// `base = min(initial * multiplier^attempt, max)`, then scaled by
    /// `(1 - jitter) + 2 * jitter * jitter_fraction`, then capped at `max`
    /// again so jitter can never exceed the ceiling.
    #[must_use]
    pub fn delay(&self, attempt: u32, jitter_fraction: f64) -> Duration {
        let max_ms = self.max.as_secs_f64() * 1000.0;
        let base_ms = (self.initial.as_secs_f64()
            * 1000.0
            * self
                .multiplier
                .powi(i32::try_from(attempt).unwrap_or(i32::MAX)))
        .min(max_ms)
        .max(0.0);
        let jitter = self.jitter.clamp(0.0, 1.0);
        let fraction = if jitter_fraction.is_finite() {
            jitter_fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let factor = (1.0 - jitter) + 2.0 * jitter * fraction;
        let ms = (base_ms * factor).min(max_ms).max(0.0);
        Duration::from_secs_f64(ms / 1000.0)
    }
}

/// Stateful exponential backoff generator.
///
/// Holds the attempt counter and PRNG state; call [`Backoff::reset`] after
/// a successful connection.
#[derive(Debug, Clone)]
pub struct Backoff {
    policy: BackoffPolicy,
    attempt: u32,
    state: u64,
}

impl Backoff {
    /// Creates a generator with a fixed default seed.
    #[must_use]
    pub fn new(policy: BackoffPolicy) -> Self {
        Backoff::with_seed(policy, 0x9E37_79B9_7F4A_7C15)
    }

    /// Creates a generator with an explicit PRNG seed (for tests).
    #[must_use]
    pub fn with_seed(policy: BackoffPolicy, seed: u64) -> Self {
        Backoff {
            policy,
            attempt: 0,
            // xorshift cannot start at 0.
            state: if seed == 0 {
                0x2545_F491_4F6C_DD1D
            } else {
                seed
            },
        }
    }

    /// The policy this generator uses.
    #[must_use]
    pub fn policy(&self) -> BackoffPolicy {
        self.policy
    }

    /// Number of delays handed out since the last [`Backoff::reset`].
    #[must_use]
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Next delay, advancing the attempt counter and PRNG.
    pub fn next_delay(&mut self) -> Duration {
        // xorshift64*
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let mixed = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let fraction = (mixed >> 11) as f64 / (1u64 << 53) as f64;
        let delay = self.policy.delay(self.attempt, fraction);
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    /// Restarts the sequence (call after a successful connect).
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_exponentially_without_jitter() {
        let p = BackoffPolicy {
            initial: Duration::from_millis(100),
            max: Duration::from_secs(60),
            multiplier: 2.0,
            jitter: 0.0,
        };
        assert_eq!(p.delay(0, 0.5), Duration::from_millis(100));
        assert_eq!(p.delay(1, 0.5), Duration::from_millis(200));
        assert_eq!(p.delay(2, 0.5), Duration::from_millis(400));
        assert_eq!(p.delay(3, 0.5), Duration::from_millis(800));
    }

    #[test]
    fn delays_cap_at_max() {
        let p = BackoffPolicy::default();
        assert_eq!(p.delay(100, 0.5), Duration::from_secs(30));
        assert_eq!(p.delay(u32::MAX, 0.5), Duration::from_secs(30));
    }

    #[test]
    fn jitter_stays_within_bounds() {
        let p = BackoffPolicy {
            initial: Duration::from_millis(1000),
            max: Duration::from_secs(3600),
            multiplier: 1.0,
            jitter: 0.2,
        };
        // factor in [0.8, 1.2]
        assert_eq!(p.delay(0, 0.0), Duration::from_millis(800));
        assert_eq!(p.delay(0, 1.0), Duration::from_millis(1200));
        assert_eq!(p.delay(0, 0.5), Duration::from_millis(1000));
        // Out-of-range fractions are clamped, NaN treated as 0.5-ish→0.
        assert_eq!(p.delay(0, 2.0), Duration::from_millis(1200));
        assert_eq!(p.delay(0, -1.0), Duration::from_millis(800));
        assert!(p.delay(0, f64::NAN) <= Duration::from_millis(1200));
    }

    #[test]
    fn jitter_never_exceeds_max() {
        let p = BackoffPolicy {
            initial: Duration::from_millis(1000),
            max: Duration::from_millis(1500),
            multiplier: 2.0,
            jitter: 0.5,
        };
        for attempt in 0..20 {
            assert!(p.delay(attempt, 1.0) <= Duration::from_millis(1500));
        }
    }

    #[test]
    fn generator_advances_and_resets() {
        let policy = BackoffPolicy {
            initial: Duration::from_millis(10),
            max: Duration::from_secs(60),
            multiplier: 2.0,
            jitter: 0.0,
        };
        let mut b = Backoff::with_seed(policy, 42);
        assert_eq!(b.next_delay(), Duration::from_millis(10));
        assert_eq!(b.next_delay(), Duration::from_millis(20));
        assert_eq!(b.attempt(), 2);
        b.reset();
        assert_eq!(b.attempt(), 0);
        assert_eq!(b.next_delay(), Duration::from_millis(10));
    }

    #[test]
    fn generator_is_deterministic_per_seed() {
        let policy = BackoffPolicy::default();
        let mut a = Backoff::with_seed(policy, 7);
        let mut b = Backoff::with_seed(policy, 7);
        for _ in 0..16 {
            assert_eq!(a.next_delay(), b.next_delay());
        }
    }

    mod prop_tests {
        use super::*;
        use tear_pbt::prelude::*;

        #[test]
        fn delay_never_exceeds_max() {
            property(
                gens::tuple((
                    gens::u32_range(0..=9_999),
                    gens::f64().allow_nan(true).allow_infinity(true),
                    gens::u64_range(0..=9_999),
                    gens::u64_range(1..=99_999),
                    gens::f64_range(0.5..=4.0),
                    gens::f64_range(0.0..=2.0),
                )),
                |_cx,
                 (attempt, frac, initial_ms, max_ms, mult, jitter): (
                    u32,
                    f64,
                    u64,
                    u64,
                    f64,
                    f64,
                )| {
                    // Skip zero-max policies: the cap is then 0 and trivially holds;
                    // keep the property meaningful instead.
                    assume!(max_ms > 0);
                    let p = BackoffPolicy {
                        initial: Duration::from_millis(initial_ms),
                        max: Duration::from_millis(max_ms),
                        multiplier: mult,
                        jitter,
                    };
                    let d = p.delay(attempt, frac);
                    prop_assert!(d <= p.max, "delay {d:?} exceeded max {:?}", p.max);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn next_delay_never_panics() {
            property(gens::u64_range(u64::MIN..=u64::MAX), |_cx, seed: u64| {
                let mut b = Backoff::with_seed(BackoffPolicy::default(), seed);
                for _ in 0..32 {
                    let _ = b.next_delay();
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
