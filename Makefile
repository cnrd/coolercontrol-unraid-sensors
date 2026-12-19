# SPDX-License-Identifier: GPL-3.0-or-later
.DEFAULT_GOAL := build

executable := unraid-sensors
service_id := unraid-sensors
plugins_dir ?= /etc/coolercontrol/plugins
version := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
target_dir := target/x86_64-unknown-linux-musl/release

.PHONY: build test lint fmt run clean install release-bundle

build:
	cargo build --locked --release

test:
	cargo test --locked

lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt

run: build
	./target/release/$(executable) --help

# Native/systemd install (Debian/Fedora/etc.). On Unraid the Docker flow in
# README.md applies instead: copy the plugin folder into the CoolerControl
# container's config volume.
install: build
	sudo mkdir -p $(plugins_dir)/$(service_id)/ui
	sudo install -m755 ./target/release/$(executable) $(plugins_dir)/$(service_id)/
	sudo install -m644 ./plugin-files/manifest.toml $(plugins_dir)/$(service_id)/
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
# example + UI page). Static musl so it runs in any container image
# (Debian or Alpine) without glibc dependencies.
release-bundle:
	rustup target add x86_64-unknown-linux-musl
	RUSTFLAGS="$(RUSTFLAGS) --remap-path-prefix=$(CURDIR)=/src --remap-path-prefix=$${CARGO_HOME:-$$HOME/.cargo}=/cargo" \
		cargo build --locked --release --target x86_64-unknown-linux-musl
	mkdir -p dist/$(service_id)/ui
	cp $(target_dir)/$(executable) dist/$(service_id)/
	cp plugin-files/manifest.toml plugin-files/config-example.json dist/$(service_id)/
	cp plugin-files/ui/index.html dist/$(service_id)/ui/
	tar --owner=0 --group=0 --numeric-owner -czf dist/$(service_id)-$(version)-x86_64.tar.gz -C dist $(service_id)
	cd dist && sha256sum $(service_id)-$(version)-x86_64.tar.gz > $(service_id)-$(version)-x86_64.tar.gz.sha256
	@echo "Bundle: dist/$(service_id)-$(version)-x86_64.tar.gz"

clean:
	cargo clean
	$(RM) -rf dist