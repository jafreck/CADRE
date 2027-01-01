runtime := $(CURDIR)/target/debug/cadre-runtime
tools := node/node_modules/.bin

.PHONY: wire
wire:
	cargo build --locked
	$(runtime) schema > target/protocol.json
	$(tools)/json2ts -i target/protocol.json -o node/src/wire.ts --no-additionalProperties
	uvx --from datamodel-code-generator==0.118.0 datamodel-codegen \
		--input target/protocol.json --input-file-type jsonschema \
		--output-model-type typing.TypedDict --target-python-version 3.12 \
		--no-use-closed-typed-dict --disable-timestamp --formatters builtin \
		--output python/wire.py
