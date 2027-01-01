//! Deterministic property-test helpers shared across the crate's unit tests.
//! Each property runs against a seeded PRNG (biased toward boundary values) so
//! failures are reproducible without adding external dev-dependencies.
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

pub const CASES: usize = 256;

fn seed_for(name: &str) -> u64 {
    if let Ok(raw) = std::env::var("SPOTIFY_ENGINE_PROP_SEED") {
        return raw
            .parse::<u64>()
            .unwrap_or_else(|error| panic!("invalid SPOTIFY_ENGINE_PROP_SEED={raw:?}: {error}"));
    }
    // FNV-1a 64-bit hash so every property gets its own stable seed.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Prints the seed and failing case when a property panics while unwinding.
struct SeedGuard<'a> {
    name: &'a str,
    seed: u64,
    case: usize,
}

impl Drop for SeedGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "property `{}` failed on case {} (SPOTIFY_ENGINE_PROP_SEED={})",
                self.name, self.case, self.seed
            );
        }
    }
}

/// Runs `property` `CASES` times with a deterministic RNG for `name`.
pub fn check(name: &str, mut property: impl FnMut(&mut StdRng, usize)) {
    let seed = seed_for(name);
    let mut rng = StdRng::seed_from_u64(seed);
    let mut guard = SeedGuard {
        name,
        seed,
        case: 0,
    };
    for case in 0..CASES {
        guard.case = case;
        property(&mut rng, case);
    }
}

/// Runs an async `property` `cases` times with a deterministic RNG for `name`.
pub async fn check_async(
    name: &str,
    cases: usize,
    mut property: impl AsyncFnMut(&mut StdRng, usize),
) {
    let seed = seed_for(name);
    let mut rng = StdRng::seed_from_u64(seed);
    let mut guard = SeedGuard {
        name,
        seed,
        case: 0,
    };
    for case in 0..cases {
        guard.case = case;
        property(&mut rng, case).await;
    }
}

pub fn pick<'a, T>(rng: &mut StdRng, items: &'a [T]) -> &'a T {
    &items[rng.random_range(0..items.len())]
}

/// A `u64` biased toward zero, small counts, `i64::MAX`, and `u64::MAX`.
pub fn edge_u64(rng: &mut StdRng) -> u64 {
    const EDGES: &[u64] = &[
        0,
        1,
        2,
        59,
        60,
        61,
        86_400,
        u32::MAX as u64,
        i64::MAX as u64 - 1,
        i64::MAX as u64,
        i64::MAX as u64 + 1,
        u64::MAX - 1,
        u64::MAX,
    ];
    if rng.random_bool(0.35) {
        *pick(rng, EDGES)
    } else if rng.random_bool(0.5) {
        rng.random_range(0..10_000_000)
    } else {
        rng.random()
    }
}

/// An `i64` biased toward extremes, negatives, and small durations.
pub fn edge_i64(rng: &mut StdRng) -> i64 {
    const EDGES: &[i64] = &[
        i64::MIN,
        i64::MIN + 1,
        -1_000_000,
        -1_000,
        -1,
        0,
        1,
        1_000,
        60_000,
        i32::MAX as i64,
        i64::MAX - 1,
        i64::MAX,
    ];
    if rng.random_bool(0.35) {
        *pick(rng, EDGES)
    } else if rng.random_bool(0.5) {
        rng.random_range(-500_000..=500_000)
    } else {
        rng.random()
    }
}

/// An `f64` biased toward `NaN`, infinities, negative values, and unit range.
pub fn edge_f64(rng: &mut StdRng) -> f64 {
    const EDGES: &[f64] = &[
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -1e12,
        -1.0,
        -0.0,
        0.0,
        0.25,
        0.5,
        1.0,
        8.0,
        100.0,
        1e12,
    ];
    if rng.random_bool(0.4) {
        *pick(rng, EDGES)
    } else {
        rng.random_range(-10.0..110.0)
    }
}

/// A random string built from `alphabet` with length in `0..=max_len`.
pub fn string_from(rng: &mut StdRng, alphabet: &[char], max_len: usize) -> String {
    let len = rng.random_range(0..=max_len);
    (0..len).map(|_| *pick(rng, alphabet)).collect()
}

/// An arbitrary ASCII/UTF-8 string containing punctuation, delimiters,
/// multi-byte characters, and occasional control characters.
pub fn hostile_string(rng: &mut StdRng, max_len: usize) -> String {
    const CHARS: &[char] = &[
        'a', 'Z', '0', '9', ':', '/', '.', '&', '%', '+', '-', '_', ' ', '\t', '\n', '\0', '?',
        '#', '@', 'ą', 'ł', '🎵',
    ];
    string_from(rng, CHARS, max_len)
}

/// A valid-looking alphanumeric Spotify id of length `1..=max_len`.
pub fn spotify_id(rng: &mut StdRng, max_len: usize) -> String {
    const ALNUM: &[char] = &[
        'a', 'b', 'c', 'x', 'y', 'z', 'A', 'B', 'Z', '0', '1', '5', '9',
    ];
    let len = rng.random_range(1..=max_len);
    (0..len).map(|_| *pick(rng, ALNUM)).collect()
}
