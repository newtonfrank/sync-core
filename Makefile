# Everything here works from a fresh clone with rustup and Node 20 or later.

.PHONY: up demo sim replay bench-merge bench-recover slo test test-rust test-web lint wasm web-deps relay

# Everything below expects the binaries here.
export CARGO_TARGET_DIR := $(CURDIR)/target

WEB = cd web &&
SIM = cargo run --quiet --release -p sim --

# The relay and the web app, until Ctrl-C.
up: wasm web-deps relay
	@echo "Open http://localhost:5173 in two tabs."
	@trap 'kill 0' INT TERM EXIT; target/release/relay & $(WEB) npm run --silent dev

# Two tabs part, edit and converge; then the relay is killed under them.
demo: wasm web-deps relay
	$(WEB) node node_modules/@playwright/test/cli.js install chromium
	$(WEB) npm run --silent e2e -- --project=chromium twotab

# make sim [COUNT=n] [BASE=n] [BUG=lying-disk|eager-gc|no-resend]
COUNT ?= 10000
BASE ?= 0
sim:
	@$(SIM) run --count $(COUNT) --base $(BASE) $(if $(BUG),--bug $(BUG),--record)

# make replay SEED=0x... [BUG=name] [TRACE=1]
replay:
	@$(SIM) replay --seed $(SEED) $(if $(BUG),--bug $(BUG)) $(if $(TRACE),--trace)

bench-merge:
	cargo bench -p merge-core --bench merge

# Needs 1 GB of disk and 2 GB of memory.
bench-recover:
	cargo bench -p log-store --bench recover

# Measures everything and rewrites the table in the README.
slo: sim bench-merge bench-recover
	cargo run --quiet --release -p bench

test: test-rust test-web

test-rust:
	cargo test --workspace

test-web: wasm web-deps relay
	$(WEB) npm run --silent typecheck
	$(WEB) npm run --silent unit
	$(WEB) node node_modules/@playwright/test/cli.js install chromium
	$(WEB) npm run --silent e2e -- --project=chromium

lint:
	cargo clippy --workspace --all-targets -- -D warnings

wasm:
	sh web/build-wasm.sh

relay:
	cargo build --release -p relay

# Without links, so that it also works on filesystems that have none.
web-deps:
	$(WEB) npm ci --no-bin-links --no-audit --no-fund
