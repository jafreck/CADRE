runtime := $(CURDIR)/target/debug/cadre-runtime
export CADRE_RUNTIME := $(runtime)
tools := node/node_modules/.bin
scenarios := tests/integration
local-sdk := tests/node_modules/@cadre-dev/sdk
.DEFAULT_GOAL := sdk-parity

# Keep the same package imports in source and clean-install scenarios.
$(local-sdk):
	mkdir -p $(@D)
	ln -s ../../../node $@

.PHONY: sdk-parity factory integration migration scheduling control-flow build check native-check wire packages release-check
sdk-parity: build $(local-sdk)
	node $(scenarios)/sdk-parity/sdk-parity.ts "$(runtime)" > target/node.trace
	PYTHONPATH=python python3 $(scenarios)/sdk-parity/sdk_parity.py "$(runtime)" > target/python.trace
	cargo run --quiet --locked -p cadre --example sdk-parity > target/rust.trace
	diff -u $(scenarios)/sdk-parity/sdk-parity.txt target/node.trace
	diff -u $(scenarios)/sdk-parity/sdk-parity.txt target/python.trace
	diff -u $(scenarios)/sdk-parity/sdk-parity.txt target/rust.trace
	cat target/node.trace

factory: native-check
	cargo build --locked -p cadre --example factory
	PYTHONPATH=python python3 -m tests.integration.factory.test_factory --rust

integration: check factory migration

packages:
	cargo build --locked --release
	npm --prefix node run build
	python3 tools/package.py

release-check: packages
	cargo build --locked --release --example native-peer
	python3 tests/distribution.py

migration: build $(local-sdk)
	cargo build --locked -p cadre --example migration
	timeout 180s env PYTHONPATH=python python3 -m tests.integration.migration.test_migration --rust

scheduling: build $(local-sdk)
	timeout 30s node $(scenarios)/scheduling/scheduling.ts > target/scheduling-node.trace
	timeout 30s env PYTHONPATH=python python3 $(scenarios)/scheduling/scheduling.py > target/scheduling-python.trace
	cargo build --locked -p cadre --example scheduling
	timeout 30s target/debug/examples/scheduling > target/scheduling-rust.trace
	diff -u target/scheduling-node.trace target/scheduling-python.trace
	diff -u target/scheduling-node.trace target/scheduling-rust.trace
	cat target/scheduling-node.trace

control-flow: build $(local-sdk)
	timeout 30s node $(scenarios)/control-flow/control-flow.ts > target/control-node.trace
	timeout 30s env PYTHONPATH=python python3 $(scenarios)/control-flow/control_flow.py > target/control-python.trace
	cargo build --locked -p cadre --example control-flow
	timeout 30s target/debug/examples/control-flow > target/control-rust.trace
	diff -u target/control-node.trace target/control-python.trace
	diff -u target/control-node.trace target/control-rust.trace
	cat target/control-node.trace

build:
	cargo build --locked

check: sdk-parity scheduling control-flow
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked -p cadre-runtime --lib --bins --test scheduler --test pipe
	cargo test --locked -p cadre
	python3 tests/rust_application.py
	npm --prefix node run build
	$(tools)/tsc -p tests
	npm --prefix node test
	PYTHONPATH=python $(tools)/pyright --pythonversion 3.12 python tests examples/python tools/*.py
	python3 -X dev -W error -m unittest discover -s python

native-check: build $(local-sdk)
	cargo build --locked --example native-peer
	CADRE_TEST_AMBIENT=parent-only cargo test --locked -p cadre-runtime --lib confined_process_tree -- --ignored
	cargo test --locked --test confinement
	cargo test --locked -p cadre --test operations -- --ignored
	timeout 40s env PYTHONPATH=python python3 tests/workspace.py
	timeout 45s env PYTHONPATH=python python3 -m tests.integration.native.leases
	timeout 30s python3 -m tests.integration.native.native_pipe
	timeout 30s node $(scenarios)/native/native.ts > target/native-node.trace
	timeout 30s env PYTHONPATH=python python3 $(scenarios)/native/native.py > target/native-python.trace
	diff -u target/native-node.trace target/native-python.trace
	cat target/native-node.trace

wire: build
	"$(runtime)" schema > target/protocol.json
	$(tools)/json2ts -i target/protocol.json -o node/src/wire.ts --no-additionalProperties
	uvx --from datamodel-code-generator==0.118.0 datamodel-codegen \
		--input target/protocol.json --input-file-type jsonschema \
		--output-model-type typing.TypedDict --target-python-version 3.12 \
		--no-use-closed-typed-dict --disable-timestamp --formatters builtin \
		--output python/cadre/wire.py
