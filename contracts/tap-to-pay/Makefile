default: build

all: test

test: build
	cargo test --locked

build:
	stellar contract build --locked
	@ls -l ../../target/wasm32v1-none/release/*.wasm

fixture: build
	cp ../../target/wasm32v1-none/release/tap_to_pay.wasm test_fixtures/tap_to_pay.candidate.wasm
	shasum -a 256 test_fixtures/tap_to_pay.candidate.wasm

fmt:
	cargo fmt --all

clean:
	cargo clean
