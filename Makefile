# SPDX-License-Identifier: GPL-3.0-or-later
.DEFAULT_GOAL := build

executable := unraid-sensors
service_id := unraid-sensors
plugins_dir ?= /etc/coolercontrol/plugins
version := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
target_dir := target/x86_64-unknown-linux-musl/release
bundle := $(service_id)-$(version)-x86_64
COOLERCONTROLD ?= coolercontrold

.PHONY: build test test-ui test-integration ui-sync ui-check lint fmt run clean install release-bundle catalog-check catalog-entry

build:
	cargo build --locked --release

test:
	cargo test --locked

# Browser-level (jsdom) plugin UI tests. Requires npm.
test-ui:
	cd tests/ui && npm install --no-audit --no-fund && node --test

# Full-stack integration test (real Chromium + real plugin binary + a harness
# that reproduces CoolerControl's sandboxed-iframe serving and auth), plus the
# light/dark theme verification. See tests/integration/README.md. Requires
# `npm install` + `npx playwright install chromium`.
test-integration:
	cd tests/integration && npm install --no-audit --no-fund && node run.mjs && node theme.mjs

# Regenerate the inlined plugin UI (index.html) from plugin-files/ui/app.js.
ui-sync:
	node scripts/inline-plugin-ui.mjs

# Fail if index.html is out of sync with app.js (used in CI).
ui-check:
	node scripts/inline-plugin-ui.mjs --check

lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt

run: build
	./target/release/$(executable) --help

# Native/systemd install (Debian/Fedora/etc.). On Unraid the Docker flow in
# README.md applies instead: copy the plugin folder into the CoolerControl
# container's config volume. The plugin UI is a single self-contained
# index.html (no external app.js — see scripts/inline-plugin-ui.mjs).
install: build ui-sync
	sudo mkdir -p $(plugins_dir)/$(service_id)/ui
	sudo install -m755 ./target/release/$(executable) $(plugins_dir)/$(service_id)/
	sudo install -m644 ./plugin-files/manifest-local.toml $(plugins_dir)/$(service_id)/manifest.toml
	sudo install -m644 ./plugin-files/ui/index.html $(plugins_dir)/$(service_id)/ui/
	@if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled; then \
		target=$$(readlink -f $(plugins_dir)/$(service_id)/$(executable)) && \
		echo "Labelling $$target for SELinux" && \
		{ sudo semanage fcontext -a -t bin_t "$$target" 2>/dev/null \
			|| sudo semanage fcontext -m -t bin_t "$$target"; } && \
		sudo restorecon -v "$$target"; \
	fi

# Versioned release bundle: dist/unraid-sensors-<version>-<target>.tar.gz
# containing the plugin folder (manifest + static musl binary + config
# example + self-contained UI page). Static musl so it runs in any container
# image (Debian or Alpine) without glibc dependencies.
release-bundle: ui-sync
	grep -Fx 'version = "$(version)"' plugin-files/manifest.toml
	grep -Fx 'version = "$(version)"' plugin-files/manifest-local.toml
	rustup target add x86_64-unknown-linux-musl
	RUSTFLAGS="$(RUSTFLAGS) --remap-path-prefix=$(CURDIR)=/src --remap-path-prefix=$${CARGO_HOME:-$$HOME/.cargo}=/cargo" \
		cargo build --locked --release --target x86_64-unknown-linux-musl
	rm -rf dist/$(service_id)
	mkdir -p dist/$(service_id)/ui
	cp $(target_dir)/$(executable) dist/$(service_id)/
	cp plugin-files/config-example.json dist/$(service_id)/
	cp plugin-files/ui/index.html dist/$(service_id)/ui/
	# Managed packages and manual installs require different manifest layouts.
	cp plugin-files/manifest.toml dist/$(service_id)/manifest.toml
	tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -czf dist/$(bundle)-musl.tar.gz -C dist $(service_id)
	cp plugin-files/manifest-local.toml dist/$(service_id)/manifest.toml
	tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -czf dist/$(bundle).tar.gz -C dist $(service_id)
	cd dist && sha256sum $(bundle).tar.gz > $(bundle).tar.gz.sha256
	cd dist && sha256sum $(bundle)-musl.tar.gz > $(bundle)-musl.tar.gz.sha256

# Check the exact release bytes. Never rebuild a bundle to generate its entry.
catalog-check:
	cd dist && sha256sum -c $(bundle)-musl.tar.gz.sha256
	"$(COOLERCONTROLD)" plugin check --json --target x86_64-musl dist/$(bundle)-musl.tar.gz

catalog-entry: catalog-check
	python3 scripts/catalog-entry.py dist/$(bundle)-musl.tar.gz

clean:
	cargo clean
	$(RM) -rf dist
