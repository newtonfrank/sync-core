#!/usr/bin/env bash
# bench/report.sh — emit the sync-core bench JSON envelope (see schema.json)
# plus a human-readable table. This is the reporter every `make bench-*`
# target pipes its result through; it does not measure anything itself,
# it only stamps auto-detected hardware and shapes the JSON contract.
#
# Usage:
#   bench/report.sh <metric> <value> <unit> <harness> <threshold> <pass>
#
# Milestone 0: callers pass value=0, pass=false as placeholders (no real
# benchmark exists yet). Milestone 6 wires real measurements + a real
# pass/threshold comparison.
set -euo pipefail

metric="${1:?usage: report.sh <metric> <value> <unit> <harness> <threshold> <pass>}"
value="${2:?usage: report.sh <metric> <value> <unit> <harness> <threshold> <pass>}"
unit="${3:?usage: report.sh <metric> <value> <unit> <harness> <threshold> <pass>}"
harness="${4:?usage: report.sh <metric> <value> <unit> <harness> <threshold> <pass>}"
threshold="${5:?usage: report.sh <metric> <value> <unit> <harness> <threshold> <pass>}"
pass="${6:?usage: report.sh <metric> <value> <unit> <harness> <threshold> <pass>}"

detect_hardware() {
  if command -v sysctl >/dev/null 2>&1 && sysctl -n machdep.cpu.brand_string >/dev/null 2>&1; then
    cpu="$(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)"
    cores="$(sysctl -n hw.ncpu 2>/dev/null || echo unknown)"
    echo "${cpu} (${cores} cores)"
  elif [ -r /proc/cpuinfo ]; then
    cpu="$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ *//')"
    cores="$(grep -c '^processor' /proc/cpuinfo)"
    echo "${cpu:-unknown} (${cores:-unknown} cores)"
  else
    echo "unknown"
  fi
}

hardware="$(detect_hardware)"

json=$(printf '{"metric":"%s","value":%s,"unit":"%s","hardware":"%s","harness":"%s","threshold":%s,"pass":%s}' \
  "${metric}" "${value}" "${unit}" "${hardware}" "${harness}" "${threshold}" "${pass}")

echo "${json}"
echo
printf '%-28s %10s  %-8s %10s  %-14s %s\n' "metric" "value" "unit" "threshold" "harness" "pass"
printf '%-28s %10s  %-8s %10s  %-14s %s\n' "${metric}" "${value}" "${unit}" "${threshold}" "${harness}" "${pass}"
