# Thin wrappers around scripts/, so `make <target>` works out of habit.
.PHONY: build release test check smoke package fmt

build:
	scripts/build.sh

release:
	scripts/build.sh --release

test:
	scripts/test.sh

smoke:
	scripts/smoke.sh

check:
	scripts/check.sh

package:
	scripts/package.sh

fmt:
	cargo fmt --all
