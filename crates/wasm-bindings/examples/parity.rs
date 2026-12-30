//! Writes one op stream, and what the native build makes of it, for
//! `web/tests/parity.test.ts` to compare with the WASM build.
//!
//! Output, to stdout: the number of frames, each frame, the final state and
//! the final log; each of the last three length-prefixed (all `u32` LE).

use std::io::Write;

use wasm_bindings::Core;

fn main() {
    let seed = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1u64);
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut random = move |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };

    // Three authors edit concurrently and hear from each other at random.
    let mut authors: Vec<Core> = (1..=3).map(|n| Core::new(n * 0x1234_5678_9ABC_DEF1)).collect();
    let words = ["a", "héllo", "世界", "🦀🦀", "\n", "some longer text "];
    let mut frames: Vec<Vec<u8>> = Vec::new();
    for _ in 0..400 {
        let author = random(3);
        let at = random(authors[author].text().chars().count() + 1);
        authors[author].show();
        let change = authors[author].splice(at, random(4), words[random(words.len())]);
        frames.push(change.frame);
        for _ in 0..random(4) {
            let _ = authors[random(3)].apply_ops(&frames[random(frames.len())]);
        }
    }

    // The reader gets all of it, shuffled.
    for i in (1..frames.len()).rev() {
        frames.swap(i, random(i + 1));
    }
    let mut reader = Core::new(9);
    let mut log = Vec::new();
    for frame in &frames {
        let Ok(received) = reader.apply_ops(frame) else { unreachable!("frames are valid") };
        log.extend(received.records);
    }

    let mut out = std::io::stdout().lock();
    out.write_all(&(frames.len() as u32).to_le_bytes()).unwrap();
    for part in frames.iter().chain([&reader.export_state(), &log]) {
        out.write_all(&(part.len() as u32).to_le_bytes()).unwrap();
        out.write_all(part).unwrap();
    }
}
