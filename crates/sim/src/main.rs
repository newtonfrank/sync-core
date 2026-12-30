//! `sim run` plays many seeds and stops at the first that breaks a property;
//! `sim replay` plays one and shows what happened.

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use bench::{Gate, Measurement};
use sim::{run, seed_at, Bug, Outcome, Profile, Stats};

const USAGE: &str = "usage:
  sim run [--count N] [--base N] [--jobs N] [--bug NAME] [--record]
  sim replay --seed HEX [--bug NAME] [--trace]

  --base   which sequence of seeds to play (default 0)
  --bug    break something on purpose: lying-disk, eager-gc or no-resend
  --record store the pass rate for the table in the README";

struct Args {
    command: String,
    count: u64,
    base: u64,
    jobs: usize,
    seed: Option<u128>,
    bug: Option<Bug>,
    trace: bool,
    record: bool,
}

fn parse() -> Result<Args, String> {
    let mut words = std::env::args().skip(1);
    let mut args = Args {
        command: words.next().ok_or("missing command")?,
        count: 10_000,
        base: 0,
        jobs: std::thread::available_parallelism().map_or(1, |n| n.get()),
        seed: None,
        bug: None,
        trace: false,
        record: false,
    };
    while let Some(flag) = words.next() {
        if flag == "--trace" {
            args.trace = true;
            continue;
        }
        if flag == "--record" {
            args.record = true;
            continue;
        }
        let value = words.next().ok_or(format!("{flag} needs a value"))?;
        let number = || value.parse::<u64>().map_err(|_| format!("bad number for {flag}: {value}"));
        match flag.as_str() {
            "--count" => args.count = number()?,
            "--base" => args.base = number()?,
            "--jobs" => args.jobs = number()?.max(1) as usize,
            "--seed" => {
                let hex = value.trim_start_matches("0x");
                let seed = u128::from_str_radix(hex, 16);
                args.seed = Some(seed.map_err(|_| format!("bad seed: {value}"))?);
            }
            "--bug" => {
                let known = Bug::ALL.iter().find(|(name, _)| *name == value);
                args.bug = Some(known.ok_or(format!("unknown bug: {value}"))?.1);
            }
            _ => return Err(format!("unknown option: {flag}")),
        }
    }
    Ok(args)
}

fn play(seed: u128, bug: Option<Bug>) -> Outcome {
    run(seed, &Profile { bug, ..Profile::from_seed(seed) })
}

/// Plays the seeds on several threads. Each run is single-threaded and
/// shares nothing, so this affects how long it takes and nothing else; the
/// failure reported is always the first in sequence.
fn soak(args: &Args) -> ExitCode {
    let next = AtomicU64::new(0);
    let first_bad = AtomicU64::new(u64::MAX);
    let results = Mutex::new((Stats::default(), 0u64, None::<(u64, Outcome)>));
    std::thread::scope(|s| {
        for _ in 0..args.jobs {
            s.spawn(|| {
                let (mut stats, mut passed) = (Stats::default(), 0);
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= args.count || n > first_bad.load(Ordering::Relaxed) {
                        break;
                    }
                    let outcome = play(seed_at(args.base, n), args.bug);
                    stats.add(&outcome.stats);
                    if outcome.violation.is_none() {
                        passed += 1;
                        continue;
                    }
                    first_bad.fetch_min(n, Ordering::Relaxed);
                    let bad = &mut results.lock().unwrap().2;
                    if bad.as_ref().map_or(true, |(earlier, _)| n < *earlier) {
                        *bad = Some((n, outcome));
                    }
                }
                let mut r = results.lock().unwrap();
                r.0.add(&stats);
                r.1 += passed;
            });
        }
    });
    let (stats, passed, bad) = results.into_inner().unwrap();

    if args.record {
        let played = passed + bad.is_some() as u64;
        let harness = format!(
            "{played} seeds; {} crashes, {} of them in the middle of a disk operation, and {} lost messages",
            stats.crashes, stats.crashes_mid_write, stats.dropped
        );
        let rate = 100.0 * passed as f64 / played as f64;
        Measurement::new("sim_pass_rate", rate, "%", Gate::AtLeast, 100.0, harness).record();
    }

    if let Some((n, outcome)) = bad {
        println!("FAILED at seed {} of {}", n + 1, args.count);
        report(&outcome, args.bug);
        return ExitCode::FAILURE;
    }
    println!("{passed} of {} seeds converged and recovered", args.count);
    println!("{stats:#?}");
    ExitCode::SUCCESS
}

fn report(outcome: &Outcome, bug: Option<Bug>) {
    println!("  seed         {:#034x}", outcome.seed);
    println!("  fingerprint  {:016x}", outcome.fingerprint());
    match &outcome.violation {
        None => println!("  every property held"),
        Some(v) => println!("  {}", v.to_string().replace('\n', "\n  ")),
    }
    let bug = Bug::ALL.iter().find(|(_, b)| Some(*b) == bug);
    let bug = bug.map_or(String::new(), |(name, _)| format!(" BUG={name}"));
    println!("  reproduce    make replay SEED={:#034x}{bug}", outcome.seed);
}

fn replay(args: &Args) -> Result<ExitCode, String> {
    let seed = args.seed.ok_or("replay needs --seed")?;
    let outcome = play(seed, args.bug);
    let events = outcome.trace.len();
    let shown = if args.trace { events } else { events.min(12) };
    if shown < events {
        println!("  … {} earlier events (TRACE=1 shows all)", events - shown);
    }
    for (at, event) in &outcome.trace[events - shown..] {
        println!("  t={at:<6} {event:?}");
    }
    report(&outcome, args.bug);
    Ok(if outcome.violation.is_some() { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

fn main() -> ExitCode {
    let result = parse().and_then(|args| match args.command.as_str() {
        "run" => Ok(soak(&args)),
        "replay" => replay(&args),
        other => Err(format!("unknown command: {other}")),
    });
    result.unwrap_or_else(|e| {
        eprintln!("sim: {e}\n\n{USAGE}");
        ExitCode::from(2)
    })
}
