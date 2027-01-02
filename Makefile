runtime := $(CURDIR)/target/debug/cadre-runtime
export CADRE_RUNTIME := $(runtime)
tools := node/node_modules/.bin

.PHONY: sdk-parity factory integration migration scheduling build check native-check wire packages release-check
sdk-parity: build
	node node/sdk-parity.ts "$(runtime)" > target/node.trace
	python3 python/sdk_parity.py "$(runtime)" > target/python.trace
	diff -u tests/sdk-parity.txt target/node.trace
	diff -u tests/sdk-parity.txt target/python.trace
	cat target/node.trace

factory: native-check
	PYTHONPATH=python python3 tests/factory.py

integration: check factory migration

packages:
	cargo build --locked --release
	npm --prefix node run build
	python3 tools/package.py

release-check: packages
	python3 tests/distribution.py

migration: build
	timeout 90s env PYTHONPATH=python python3 tests/migration.py

scheduling: build
	timeout 30s node node/scheduling.ts > target/scheduling-node.trace
	timeout 30s python3 python/scheduling.py > target/scheduling-python.trace
	diff -u target/scheduling-node.trace target/scheduling-python.trace
	cat target/scheduling-node.trace

build:
	cargo build --locked

check: sdk-parity scheduling
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked --lib --bins --test scheduler --test pipe
	npm --prefix node run build
	npm --prefix node test
	PYTHONPATH=python:tests $(tools)/pyright --pythonversion 3.12 python tests/*.py tools/*.py
	python3 -X dev -W error -m unittest discover -s python

native-check: build
	cargo test --locked --test confinement
	timeout 40s env PYTHONPATH=python python3 tests/workspace.py
	timeout 45s env PYTHONPATH=python python3 tests/leases.py
	timeout 30s python3 tests/native_pipe.py
	timeout 30s node node/native.ts > target/native-node.trace
	timeout 30s python3 python/native.py > target/native-python.trace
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
