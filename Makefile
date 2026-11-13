# Makefile for st-rs.

.PHONY: \
	all \
	help \
	build \
	install \
	install_only \
	install_terminfo \
	uninstall \
	test \
	test_all \
	test_headless \
	bench \
	bench_compare \
	run \
	format \
	update \
	upgrade \
	clean \
	check_all \
	check_ascii \
	check_licenses \
	check_rust_conventions \
	check_rst_width \
	check_fmt \
	check_clippy \
	check_features \
	check_features_powerset

# Optional local configuration. A `.env` file (KEY = value, gitignored) can
# override variables such as PREFIX, e.g. to `make install` into a local prefix,
# or CARGO_FEATURES_OFF, to build without a default Cargo feature:
#     PREFIX = $(HOME)/.local
#     CARGO_FEATURES_OFF = fontconfig
# Command-line overrides (`make install PREFIX=...`) still take precedence.
-include .env

# Install directories.
PREFIX ?= /usr/local
BINDIR := $(PREFIX)/bin

# Terminfo install directory, under PREFIX like the binary. Override if needed,
# e.g. a system database or your home: make install TERMINFODIR=$(HOME)/.terminfo
# (note ncurses may not search $(PREFIX)/share/terminfo for non-standard prefixes).
TERMINFODIR ?= $(PREFIX)/share/terminfo

# Pin $TERMINFO in spawned shells to TERMINFODIR (foot's
# custom-terminfo-install-location). Empty (the default) leaves it unset, so the
# child relies on ncurses' standard search - foot's default. Set non-empty when
# installing to a prefix ncurses will not search:
#   make install PREFIX=$(HOME)/.local PIN_TERMINFO=1
PIN_TERMINFO ?=

# Rust edition (used by the standalone `rustfmt` invocations in `format`).
EDITION := 2024

# Default Cargo features to build without, space separated: in `.env`, say, to
# pick fallback glyphs without fontconfig. Cargo has no flag to drop one default
# feature, so the targets that build pass `--no-default-features` and the
# defaults that remain, read from cargo so that a default added later stays on.
# A name that is not a default feature is an error rather than a no-op: a typo
# leaving the feature on is easy to miss.
CARGO_FEATURES_OFF ?=
# Recursively expanded, so cargo is asked only by a target that builds, and only
# with CARGO_FEATURES_OFF set.
CARGO_FEATURE_ARGS = $(if $(CARGO_FEATURES_OFF),$(call features_without,$(CARGO_FEATURES_OFF),$(shell $(call cargo_features,p["features"]["default"]))))
# $(1): the features to leave out; $(2): the defaults.
features_without = $(if $(filter-out $(2),$(1)),$(error CARGO_FEATURES_OFF: not a default feature: $(filter-out $(2),$(1))))--no-default-features --features "$(filter-out $(1),$(2))"

# A command printing the st-rs features that $(1) selects, one a line: a Python
# expression over `p`, the package as `cargo metadata` reports it. Asking cargo
# rather than scraping Cargo.toml keeps the list complete for any TOML spelling -
# a quoted key like `"io.uring" = []` is a valid feature name any plausible text
# match drops.
cargo_features = cargo metadata --format-version 1 --no-deps 2>/dev/null | python3 -c 'import json,sys; [print(f) for p in json.load(sys.stdin)["packages"] if p["name"] == "st-rs" for f in $(1)]'

# Default target: build everything ready for `make install`.
all: build

# Show available targets.
help:
	@echo "Usage: make <target>"
	@echo ""
	@echo "Build:"
	@echo "  build          Build the project (release; CARGO_FEATURES_OFF=$(CARGO_FEATURES_OFF))"
	@echo "  install        Build and install (PREFIX=$(PREFIX))"
	@echo "  install_only   Install the binary (PREFIX=$(PREFIX))"
	@echo "  uninstall      Remove installed files"
	@echo "  run            Build and run with the configured font"
	@echo "  test           Run all tests"
	@echo "  test_all       Run tests (incl. headless render), then run all checks"
	@echo "  test_headless  Render st-rs in an isolated headless weston (needs weston)"
	@echo "  bench          Measure what a frame costs to compose (STRS_BENCH_* to configure)"
	@echo "  bench_compare  Compare frame costs against another revision (REV=HEAD)"
	@echo "  format         Format Rust source files"
	@echo "  update         Update the lockfile within Cargo.toml version pins"
	@echo "  upgrade        Bump Cargo.toml version pins to the latest releases"
	@echo "  clean          Remove build artifacts"
	@echo ""
	@echo "Checks:"
	@echo "  check_all      Run all checks"
	@echo "  check_ascii    Ensure source files are ASCII-only"
	@echo "  check_licenses Check SPDX license headers"
	@echo "  check_rust_conventions Ensure tests are not in the source code & test targets are named *_tests.rs"
	@echo "  check_rst_width Ensure *.rst lines are <= 119 columns"
	@echo "  check_fmt      Verify Rust source is formatted"
	@echo "  check_features Compile-check features: none, each alone, all together"
	@echo "  check_features_powerset Compile-check every feature combination (slow)"
	@echo "  check_clippy   Run the clippy linter"

# Build the project. With PIN_TERMINFO set, bake TERMINFODIR into the binary so
# spawned shells get $TERMINFO (see src/pty.rs); the env-var change reruns the
# build via build.rs's rerun-if-env-changed.
build:
	$(if $(PIN_TERMINFO),ST_RS_TERMINFO_PATH=$(TERMINFODIR) )cargo build --release $(CARGO_FEATURE_ARGS)

# Build and install.
install: all install_only

# Install without rebuilding. The `install` target may rebuild even when an
# existing build has just been produced. This isolates the install step to
# copying files, for use when the caller can rely on an existing build.
install_only: install_terminfo
	install -Dm755 target/release/st-rs $(DESTDIR)$(BINDIR)/st-rs

# Compile and install the committed terminfo entry (so $TERM=st-rs resolves to
# ST/RS's full capability set). Skips cleanly when `tic` is unavailable.
install_terminfo:
	@command -v tic >/dev/null 2>&1 || { \
		echo "warning: tic (ncurses) not found; terminfo NOT installed."; \
		echo "         TERM=st-rs will not resolve until it is installed."; \
		exit 0; \
	}; \
	install -d $(DESTDIR)$(TERMINFODIR) && \
	tic -x -o $(DESTDIR)$(TERMINFODIR) terminfo/st-rs.info && \
		echo "installed terminfo: $(DESTDIR)$(TERMINFODIR) (st-rs)"

# Remove installed files.
uninstall:
	rm -f $(DESTDIR)$(BINDIR)/st-rs
	rm -f $(DESTDIR)$(TERMINFODIR)/s/st-rs $(DESTDIR)$(TERMINFODIR)/73/st-rs

# Build and run with the configured font (mirrors run.sh).
run:
	cargo run --release $(CARGO_FEATURE_ARGS) -- --font "Topaz NG Code:size=14"

# Run all tests, including the local crates under `crates/`.
test:
	cargo test --workspace $(CARGO_FEATURE_ARGS)

# Run all tests (unit + headless render), then run all checks. Tests needing
# real glyphs skip when no font is installed; require one here, where a silent
# skip would hide the paths they cover (see
# `font_gated_tests_are_not_silently_skipped`).
test_all: export STRS_REQUIRE_FONT = 1
test_all: test test_headless check_all

# End-to-end render test in a private nested weston (no host session touched).
# Builds release first since the harness prefers that binary. Skips cleanly when
# weston / weston-screenshooter are not installed.
test_headless: build
	python3 _misc/test_headless_render.py
	STRS_WAYLAND_TESTS=1 cargo test --test wayland_lifecycle_tests $(CARGO_FEATURE_ARGS)

# Measure what a frame costs to compose, per workload, grid and render thread
# count. Settings are environment variables, see `src/bench/display_bench.rs`.
bench:
	cargo test --release --bin st-rs display_bench $(CARGO_FEATURE_ARGS) -- --ignored --nocapture --test-threads=1

# Run the same benchmark built from another revision, alternating with this tree,
# and print both side by side, e.g. `make bench_compare REV=HEAD~1` (default HEAD).
REV ?= HEAD
bench_compare:
	CARGO_FEATURE_ARGS='$(CARGO_FEATURE_ARGS)' python3 _misc/bench_compare.py $(REV)

# Format Rust source files.
format:
	find src tests crates -name '*.rs' -exec rustfmt --edition $(EDITION) {} +

# Update `Cargo.lock` to the newest versions permitted by the `Cargo.toml` pins.
# This never edits `Cargo.toml`; use `upgrade` to raise the pins themselves.
update:
	cargo update

# Rewrite the Cargo.toml version requirements to the latest releases, then
# refresh the lockfile to match. Needs cargo-edit (`cargo install cargo-edit`),
# which provides the `cargo upgrade` subcommand.
upgrade:
	@command -v cargo-upgrade >/dev/null 2>&1 || { \
		echo "ERROR: cargo-upgrade not found; install with 'cargo install cargo-edit'."; \
		exit 1; \
	}
	cargo upgrade --incompatible
	cargo update

# Run all checks.
check_all: \
	check_ascii \
	check_licenses \
	check_rust_conventions \
	check_rst_width \
	check_fmt \
	check_clippy \
	check_features

# Ensure all source files are ASCII-only (no stray Unicode).
check_ascii:
	@! git ls-files '*.rs' '*.toml' | xargs pcregrep -n '[^\x00-\x7F]' || \
		{ echo "ERROR: non-ASCII characters found"; exit 1; }

# Check that all source files have SPDX license headers.
check_licenses:
	python3 _misc/check_licenses.py

# Check Rust files follow the project conventions (tests are not in the source code).
check_rust_conventions:
	python3 _misc/check_rust_conventions.py

# Ensure tracked *.rst docs wrap at 119 columns (matches the editor rule).
check_rst_width:
	@! git ls-files '*.rst' | xargs pcregrep -n '.{120,}' || \
		{ echo "ERROR: *.rst lines exceed 119 columns"; exit 1; }

# Verify Rust source is formatted (non-destructive; fails on diff).
check_fmt:
	cargo fmt --all --check

# Compile-check every combination of the optional features (their powerset), so a
# `#[cfg(feature = ...)]` typo cannot break an untested build. `--all-targets` also
# covers the feature-gated tests.
# Feature names from cargo itself (minus `default`), so a newly added feature
# cannot silently escape the feature checks.
FEATURE_LIST_CMD := $(call cargo_features,sorted(p["features"].keys() - {"default"}))

# The N+2 subset (no features, each alone, all together) catches any
# single-feature cfg typo; the full powerset (`check_features_powerset`) is
# opt-in - 2^N cargo checks recompile everything per combination, too slow
# for every `check_all` run.
check_features:
	@feats=$$($(FEATURE_LIST_CMD) | tr '\n' ' '); \
	[ -n "$$feats" ] || { echo "ERROR: no features derived from Cargo.toml"; exit 1; }; \
	fcheck() { \
	  echo "check: --no-default-features --features \"$$1\""; \
	  cargo check --quiet --no-default-features --features "$$1" --all-targets || exit 1; \
	}; \
	fcheck ""; \
	for f in $$feats; do fcheck "$$f"; done; \
	fcheck "$$feats"; \
	echo "feature checks passed: none, each of $$(echo $$feats | wc -w) alone, all together"

check_features_powerset:
	@feats=$$($(FEATURE_LIST_CMD) | tr '\n' ' '); \
	[ -n "$$feats" ] || { echo "ERROR: no features derived from Cargo.toml"; exit 1; }; \
	n=$$(echo $$feats | wc -w); total=$$((1 << n)); \
	for mask in $$(seq 0 $$((total - 1))); do \
	  combo=""; i=0; \
	  for f in $$feats; do \
	    [ $$((mask >> i & 1)) -eq 1 ] && combo="$$combo$$f "; i=$$((i + 1)); \
	  done; \
	  echo "check: --no-default-features --features \"$$combo\""; \
	  cargo check --quiet --no-default-features --features "$$combo" --all-targets || exit 1; \
	done; \
	echo "all $$total feature combinations compile"

# Run clippy on all targets of every workspace crate. The lint policy lives in
# Cargo.toml's `[workspace.lints.clippy]` (see the note there) so this gate, a
# manual `cargo clippy` and rust-analyzer all enforce the same set from one
# shared compile cache.
check_clippy:
	cargo clippy --workspace --all-targets $(CARGO_FEATURE_ARGS)

# Remove build artifacts.
clean:
	cargo clean
