//! Mixed-fault soak. 1,000 seeds here; `make sim` runs 10,000 optimized.

use sim::{run, seed_at, Profile, Stats};

#[test]
fn soak_seeds_converge_and_recover() {
    let seeds: u64 = std::env::var("SOAK_SEEDS").map_or(1_000, |s| s.parse().unwrap());
    let mut total = Stats::default();
    for n in 0..seeds {
        let seed = seed_at(0, n);
        let outcome = run(seed, &Profile::from_seed(seed));
        if let Some(v) = outcome.violation {
            panic!("seed {seed:#034x}: {v}");
        }
        total.add(&outcome.stats);
    }
    println!("{total:?}");
}
