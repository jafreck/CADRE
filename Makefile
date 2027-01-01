runtime := $(CURDIR)/target/debug/cadre-runtime
tools := node/node_modules/.bin

.PHONY: review-a review-b build check native-check wire
review-a: build
	node node/review-a.ts "$(runtime)" > target/node.trace
	python3 python/review_a.py "$(runtime)" > target/python.trace
	diff -u tests/review-a.txt target/node.trace
	diff -u tests/review-a.txt target/python.trace
	cat target/node.trace

review-b: build
	python3 tests/crash_matrix.py

build:
	cargo build --locked

check: review-a review-b
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked --lib --bins --test scheduler --test recovery --test pipe
	npm --prefix node run build
	npm --prefix node test
	$(tools)/pyright --pythonversion 3.12 python tests/crash_matrix.py
	python3 -X dev -W error -m unittest discover -s python

native-check: build
	cargo test --locked --test confinement

wire: build
	"$(runtime)" schema > target/protocol.json
	$(tools)/json2ts -i target/protocol.json -o node/src/wire.ts --no-additionalProperties
	uvx --from datamodel-code-generator==0.118.0 datamodel-codegen \
		--input target/protocol.json --input-file-type jsonschema \
		--output-model-type typing.TypedDict --target-python-version 3.12 \
		--no-use-closed-typed-dict --disable-timestamp --formatters builtin \
		--output python/wire.py
