//! Where measurements go: one JSON file per metric in `bench/results`, in
//! the shape that `bench/schema.json` describes.

use std::path::{Path, PathBuf};
use std::{fs, thread};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub metric: String,
    pub value: f64,
    pub unit: String,
    /// Detected, never typed in.
    pub hardware: String,
    /// What was run, precisely enough to judge the number.
    pub harness: String,
    pub threshold: f64,
    pub pass: bool,
}

/// Whether a measurement has to stay under its threshold or reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Below,
    AtLeast,
}

impl Measurement {
    pub fn new(
        metric: &str,
        value: f64,
        unit: &str,
        gate: Gate,
        threshold: f64,
        harness: String,
    ) -> Self {
        let pass = match gate {
            Gate::Below => value < threshold,
            Gate::AtLeast => value >= threshold,
        };
        Measurement {
            metric: metric.into(),
            // Three significant digits; the rest is noise.
            value: format!("{value:.2e}").parse().expect("a number just printed"),
            unit: unit.into(),
            hardware: hardware(),
            harness,
            threshold,
            pass,
        }
    }

    /// Prints the measurement and stores it for `make slo`.
    pub fn record(&self) {
        let json = serde_json::to_string(self).expect("plain data");
        println!("{json}");
        fs::create_dir_all(results()).expect("bench/results can be created");
        fs::write(results().join(format!("{}.json", self.metric)), json + "\n")
            .expect("bench/results can be written");
    }
}

pub fn results() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("results")
}

fn hardware() -> String {
    let cpu = if cfg!(target_os = "macos") {
        std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        fs::read_to_string("/proc/cpuinfo").ok().and_then(|info| {
            let line = info.lines().find(|l| l.starts_with("model name"))?;
            Some(line.split(':').nth(1)?.trim().to_owned())
        })
    };
    let cores = thread::available_parallelism().map_or(0, |n| n.get());
    format!("{}, {cores} cores", cpu.filter(|c| !c.is_empty()).unwrap_or("unknown CPU".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_and_rounding() {
        let m = |value, gate| Measurement::new("m", value, "ms", gate, 2.0, "h".into());
        assert!(m(1.9999, Gate::Below).pass, "judged before rounding");
        assert!(!m(2.0, Gate::Below).pass);
        assert!(m(2.0, Gate::AtLeast).pass);
        assert_eq!(m(0.0123456, Gate::Below).value, 0.0123);
    }

    #[test]
    fn matches_the_published_schema() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../schema.json")).unwrap();
        let m = Measurement::new("m", 1.0, "ms", Gate::Below, 2.0, "h".into());
        let serde_json::Value::Object(m) = serde_json::to_value(m).unwrap() else { panic!() };
        let mut required: Vec<_> =
            schema["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        required.sort_unstable();
        assert_eq!(m.keys().map(String::as_str).collect::<Vec<_>>(), required);
        for (key, value) in &m {
            let want = schema["properties"][key]["type"].as_str().unwrap();
            let is = match value {
                serde_json::Value::String(_) => "string",
                serde_json::Value::Number(_) => "number",
                serde_json::Value::Bool(_) => "boolean",
                _ => "other",
            };
            assert_eq!(is, want, "{key}");
        }
    }
}
