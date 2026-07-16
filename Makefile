.PHONY: up demo sim replay bench-merge bench-recover test

# up: one-command bring-up of the local dev environment (relay + web app).
# Stubbed in Milestone 0; wired for real in Milestone 5/7.
up:
	@echo "make up: not implemented yet (lands with the relay + web app, Milestone 5)."

# demo: headless two-tab partition/heal demo script.
# Stubbed in Milestone 0; wired for real in Milestone 5.
demo:
	@echo "make demo: not implemented yet (lands with the two-tab convergence demo, Milestone 5)."

# sim: run the deterministic simulation harness over N seeds.
# Stubbed in Milestone 0; wired for real in Milestone 3.
sim:
	@echo "make sim: not implemented yet (lands with the sim harness, Milestone 3)."

# replay: replay a single seed produced by `make sim`.
# Usage: make replay SEED=0xdeadbeef
# Stubbed in Milestone 0; wired for real in Milestone 3.
replay:
	@echo "make replay: not implemented yet (lands with the sim harness, Milestone 3). SEED=$(SEED)"

# bench-merge: criterion bench of merge-core p99 latency over a 10k-op
# history. Gate: p99 < 2 ms/op. Stubbed in Milestone 0 — prints the JSON
# envelope with a value=0 / pass=false placeholder; real numbers land in
# Milestone 6.
bench-merge:
	@bash bench/report.sh merge_p99_latency 0 ms placeholder 2.0 false

# bench-recover: measure recover() wall time for a 1 GB log.
# Gate: < 5 s. Stubbed in Milestone 0 — prints the JSON envelope with a
# value=0 / pass=false placeholder; real numbers land in Milestone 6.
bench-recover:
	@bash bench/report.sh recover_1gb_wall_time 0 s placeholder 5.0 false

# test: run the full Rust workspace test suite.
test:
	cargo test --workspace
