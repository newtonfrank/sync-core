//! Writes the recorded measurements into the table in the README.

use std::path::Path;
use std::{fs, process};

use bench::{results, Measurement};

const START: &str = "<!-- measurements: written by `make slo` -->\n";
const END: &str = "<!-- end of measurements -->";

/// Metric, what it means, and how its target reads.
const ROWS: [(&str, &str, &str); 4] = [
    ("sim_pass_rate", "Simulated runs in which every replica converges and recovers", "100%"),
    ("merge_p99", "Merging one remote op into a 10,000-op history, 99th percentile", "< 2 ms"),
    ("recover_1gb", "Opening a store with a 1 GB log and no snapshot", "< 5 s"),
    ("recover_keystrokes", "Opening a store with a million single-character edits and no snapshot", "< 5 s"),
];

fn table() -> Result<String, String> {
    let mut out = String::from("| What | Target | Measured | How |\n|---|---|---|---|\n");
    let mut hardware = Vec::new();
    for (metric, meaning, target) in ROWS {
        let path = results().join(format!("{metric}.json"));
        let json = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let m: Measurement =
            serde_json::from_str(&json).map_err(|e| format!("{}: {e}", path.display()))?;
        let verdict = if m.pass { "" } else { " **(missed)**" };
        let unit = if m.unit == "%" { "%".into() } else { format!(" {}", m.unit) };
        out += &format!("| {meaning} | {target} | {}{unit}{verdict} | {} |\n", m.value, m.harness);
        if !hardware.contains(&m.hardware) {
            hardware.push(m.hardware);
        }
    }
    Ok(format!("{out}\nMeasured on: {}.\n", hardware.join("; ")))
}

fn update(readme: &str, table: &str) -> Option<String> {
    let (before, rest) = readme.split_once(START)?;
    let (_, after) = rest.split_once(END)?;
    Some(format!("{before}{START}\n{table}\n{END}{after}"))
}

fn main() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../README.md");
    let result = table().and_then(|table| {
        let readme = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let updated = update(&readme, &table).ok_or("the README has no place for the table")?;
        fs::write(&path, updated).map_err(|e| e.to_string())?;
        print!("{table}");
        Ok(())
    });
    if let Err(e) = result {
        eprintln!("bench: {e}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_marked_part_changes() {
        let readme = format!("a\n{START}old{END}\nb");
        let once = update(&readme, "new\n").unwrap();
        assert_eq!(once, format!("a\n{START}\nnew\n\n{END}\nb"));
        assert_eq!(update(&once, "new\n").unwrap(), once);
        assert_eq!(update("no markers", "new"), None);
    }
}
