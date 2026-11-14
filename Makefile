# Makefile for st-rs.
#
# Aggregates (`all`, `test_all`, `check_all`, `install`) are real prerequisite
# lists, not command chains, so under `make -j` each leaf runs once: `make -j
# check_all test_all` shares one target directory instead of every target
# re-running a cargo build of its own.

.DEFAULT_GOAL := all
.DELETE_ON_ERROR:

# --- local configuration ---------------------------------------------------
# A gitignored `.env` (KEY = value) can override variables such as PREFIX, e.g.
# to `make install` into a local prefix, or CARGO_FEATURES_OFF, to build without
# a default Cargo feature:
#     PREFIX = $(HOME)/.local
#     CARGO_FEATURES_OFF = fontconfig
# Command-line overrides (`make install PREFIX=...`) still take precedence.
-include .env

# --- toolchain -------------------------------------------------------------
# `CARGO` is overridable for a drop-in wrapper (a cache, a cross toolchain).
CARGO ?= cargo
# Appended to every command that compiles or runs code. Global options only:
# they are placed before the cargo subcommand, so a subcommand-specific flag
# (say `--timings`) belongs on the command line instead.
CARGO_FLAGS ?=

# Opt-in `--locked`: it turns a stale lockfile into an error instead of an
# update. That is right in CI and wrong for a working tree that legitimately
# wants the lock refreshed, so it stays off unless asked for.
LOCKED ?= 0
LOCK_FLAG = $(if $(filter 1,$(LOCKED)),--locked,)

# --- build profile ---------------------------------------------------------
# Release is the default: `make install` and readme.rst both name
# `target/release/st-rs`. `make DEBUG=1` (or `RELEASE=0`) selects a debug build
# for faster iteration; an explicit RELEASE from the command line or `.env`
# wins over both.
ifeq ($(origin RELEASE),undefined)
  ifeq ($(DEBUG),1)
    RELEASE := 0
  else
    RELEASE := 1
  endif
endif
PROFILE := $(if $(filter 1,$(RELEASE)),release,debug)
PROFILE_FLAG := $(if $(filter 1,$(RELEASE)),--release,)

# --- build output ----------------------------------------------------------
# An inherited CARGO_TARGET_DIR keeps the binary where cargo already puts it,
# and `TARGET_DIR=` still overrides both.
TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),target)
# The only place the profile directory is spelled out, so `install` cannot drift
# from what `build` produced.
BINARY := $(TARGET_DIR)/$(PROFILE)/st-rs

# Every command that compiles or runs code goes through this, so the target
# directory and `--locked` apply uniformly. The directory travels as
# `CARGO_TARGET_DIR`, the one form cargo honours for every subcommand:
# `--target-dir` is a command option and is rejected before the subcommand.
CARGO_CMD = CARGO_TARGET_DIR=$(TARGET_DIR) $(CARGO) $(CARGO_FLAGS) $(LOCK_FLAG)

# --- install paths ---------------------------------------------------------
# Computed once and reused, so `uninstall` removes exactly what `install` wrote.
PREFIX ?= /usr/local
BINDIR := $(PREFIX)/bin
BIN_PATH := $(DESTDIR)$(BINDIR)/st-rs

# Terminfo install directory, under PREFIX like the binary. Override if needed,
# e.g. a system database or your home: make install TERMINFODIR=$(HOME)/.terminfo
# (note ncurses may not search $(PREFIX)/share/terminfo for non-standard prefixes).
TERMINFODIR ?= $(PREFIX)/share/terminfo
TERMINFO_SRC := terminfo/st-rs.info
# `tic` writes one directory per entry-name hash prefix; both known layouts.
TERMINFO_ENTRIES := $(DESTDIR)$(TERMINFODIR)/s/st-rs $(DESTDIR)$(TERMINFODIR)/73/st-rs

# Pin $TERMINFO in spawned shells to TERMINFODIR (foot's
# custom-terminfo-install-location). Empty (the default) leaves it unset, so the
# child relies on ncurses' standard search - foot's default. Set non-empty when
# installing to a prefix ncurses will not search:
#   make install PREFIX=$(HOME)/.local PIN_TERMINFO=1
PIN_TERMINFO ?=

RUN_ARGS ?= --font "Topaz NG Code:size=14"

# --- cargo features --------------------------------------------------------
# Default Cargo features to build without, space separated: in `.env`, say, to
# pick fallback glyphs without fontconfig. Cargo has no flag to drop one default
# feature, so the targets that build pass `--no-default-features` and the
# defaults that remain, read from Cargo.toml so that a default added later stays
# on. A name that is not a default feature is an error rather than a no-op: a
# typo leaving the feature on is easy to miss.
CARGO_FEATURES_OFF ?=

AWK ?= awk

# Feature names under `[features]` (minus `default`), in declaration order. The
# table is read from Cargo.toml rather than through `cargo metadata`, so the
# gates need no JSON decoding: a quoted key is handled, a commented-out one is
# not counted.
FEATURE_NAMES = $(shell $(AWK) \
	'/^\[/ { sec = ($$0 == "[features]"); next } \
	 sec && !/^[[:space:]]*#/ && /^[A-Za-z0-9_"-]+[[:space:]]*=/ { \
	   k = $$0; sub(/[[:space:]]*=.*/, "", k); gsub(/"/, "", k); \
	   if (k != "default") print k }' Cargo.toml)

# The `default = [...]` list from the same table, space separated. Read lazily,
# so Cargo.toml is parsed only by a target that builds.
DEFAULT_FEATURES = $(shell $(AWK) \
	'/^\[/ { sec = ($$0 == "[features]"); next } \
	 sec && /^default[[:space:]]*=/ { \
	   a = $$0; while (a !~ /\]/ && getline > 0) a = a " " $$0; \
	   sub(/.*\[/, "", a); sub(/\].*/, "", a); gsub(/[",]/, " ", a); \
	   gsub(/[[:space:]]+/, " ", a); sub(/^ /, "", a); sub(/ $$/, "", a); \
	   print a; exit }' Cargo.toml)

CARGO_FEATURE_ARGS = $(if $(CARGO_FEATURES_OFF),$(call features_without,$(CARGO_FEATURES_OFF),$(DEFAULT_FEATURES)))
# $(1): the features to leave out; $(2): the defaults.
features_without = $(if $(filter-out $(2),$(1)),$(error CARGO_FEATURES_OFF: not a default feature: $(filter-out $(2),$(1))))--no-default-features --features "$(strip $(filter-out $(1),$(2)))"

# --- goals -----------------------------------------------------------------
# One registry drives both `.PHONY` and `help`, so adding a target means editing
# this list and its description, not three places that can drift apart. The
# groups are also the order `make help` prints them in.
HELP_BUILD := all build install install_only install_terminfo uninstall run clean
HELP_TEST := test test_all bench
HELP_CHECK := check_all check_ascii check_rst_width check_fmt check_clippy \
              check_features check_features_powerset
HELP_MAINT := format update upgrade help
GOALS := $(HELP_BUILD) $(HELP_TEST) $(HELP_CHECK) $(HELP_MAINT)

HELP_all := Default target: build
HELP_build := Build the binary (profile: $(PROFILE))
HELP_install := Build, then install binary and terminfo (PREFIX=$(PREFIX))
HELP_install_only := Install an existing build (no rebuild)
HELP_install_terminfo := Install only the terminfo entry
HELP_uninstall := Remove installed files
HELP_run := Build and run with the configured font
HELP_clean := Remove $(TARGET_DIR) only, nothing else
HELP_test := cargo test --workspace
HELP_test_all := test + check_all, font-gated tests required
HELP_bench := Frame benchmark (release; STRS_BENCH_* configures)
HELP_check_all := Every gate below, in parallel under -j
HELP_check_ascii := Source files are ASCII-only
HELP_check_rst_width := *.rst lines are <= 119 columns
HELP_check_fmt := cargo fmt --all --check
HELP_check_clippy := cargo clippy --workspace --all-targets
HELP_check_features := Compile none, each feature alone, and all together
HELP_check_features_powerset := Every feature combination (slow)
HELP_format := cargo fmt --all
HELP_update := Update Cargo.lock within the Cargo.toml pins
HELP_upgrade := Raise Cargo.toml version pins (needs cargo-edit)
HELP_help := Show this list

.PHONY: $(GOALS)

# `help` prints the registry above; a target missing a description shows as
# such instead of silently disappearing from the list.
help:
	@printf '%s\n' 'Usage: make [-j] <target> [VAR=value]' ''
	@printf '%s\n' 'Build:'
	@$(foreach t,$(HELP_BUILD),printf '  %-26s %s\n' '$(t)' '$(HELP_$(t))';)
	@printf '%s\n' '' 'Test:'
	@$(foreach t,$(HELP_TEST),printf '  %-26s %s\n' '$(t)' '$(HELP_$(t))';)
	@printf '%s\n' '' 'Checks:'
	@$(foreach t,$(HELP_CHECK),printf '  %-26s %s\n' '$(t)' '$(HELP_$(t))';)
	@printf '%s\n' '' 'Maintenance:'
	@$(foreach t,$(HELP_MAINT),printf '  %-26s %s\n' '$(t)' '$(HELP_$(t))';)
	@printf '%s\n' '' 'Variables:' \
	  '  DEBUG=1 | RELEASE=0          Debug instead of release (RELEASE=$(RELEASE))' \
	  '  CARGO=$(CARGO)' \
	  '  CARGO_FLAGS=<flags>          Global flags for build/test/check' \
	  '  TARGET_DIR=$(TARGET_DIR)' \
	  '  LOCKED=1                     Add --locked (LOCKED=$(LOCKED))' \
	  '  PREFIX=$(PREFIX)  DESTDIR=<dir>' \
	  '  CARGO_FEATURES_OFF=<names>   Build without these default features'

# --- build / install -------------------------------------------------------
# Default target: everything ready for `make install`.
all: build

# Build the binary. With PIN_TERMINFO set, bake TERMINFODIR into the binary so
# spawned shells get $TERMINFO (see src/pty.rs); the env-var change reruns the
# build via build.rs's rerun-if-env-changed.
build:
	$(if $(PIN_TERMINFO),ST_RS_TERMINFO_PATH=$(TERMINFODIR) )$(CARGO_CMD) build $(PROFILE_FLAG) $(CARGO_FEATURE_ARGS)

# Build and install. `.NOTPARALLEL` is what makes this ordered under `-j`:
# `install_only` copies the binary `build` is still writing otherwise, and a
# half-written or stale copy is worse than a failed install.
install: build install_only

.NOTPARALLEL: install

# Install without rebuilding, for a caller that already has a build (packaging
# runs `build` and `install_only` as separate steps).
install_only: install_terminfo
	install -Dm755 $(BINARY) $(BIN_PATH)

# Compile and install the committed terminfo entry (so $TERM=st-rs resolves to
# ST/RS's full capability set). Skips cleanly when `tic` is unavailable.
install_terminfo:
	@set -eu; \
	if ! command -v tic >/dev/null 2>&1; then \
		echo "warning: tic (ncurses) not found; terminfo NOT installed."; \
		echo "         TERM=st-rs will not resolve until it is installed."; \
		exit 0; \
	fi; \
	install -d $(DESTDIR)$(TERMINFODIR); \
	tic -x -o $(DESTDIR)$(TERMINFODIR) $(TERMINFO_SRC); \
	echo "installed terminfo: $(DESTDIR)$(TERMINFODIR) (st-rs)"

# Remove installed files, and only those.
uninstall:
	rm -f $(BIN_PATH)
	rm -f $(TERMINFO_ENTRIES)

# Run with the configured font.
run:
	$(CARGO_CMD) run $(PROFILE_FLAG) $(CARGO_FEATURE_ARGS) -- $(RUN_ARGS)

# Remove build artifacts. `cargo clean --target-dir` deletes exactly
# `$(TARGET_DIR)`, so `.env`, the source tree and any other user data survive.
clean:
	CARGO_TARGET_DIR=$(TARGET_DIR) $(CARGO) clean

# --- test ------------------------------------------------------------------
# Run all tests, including the local crates under `crates/`.
test:
	$(CARGO_CMD) test --workspace $(CARGO_FEATURE_ARGS)

# Run all tests and all checks. Tests needing real glyphs skip when no font is
# installed; require one here, where a silent skip would hide the paths they
# cover (see `font_gated_tests_are_not_silently_skipped`). The target-specific
# export is inherited by every prerequisite, so a `-j` run applies it to all.
test_all: export STRS_REQUIRE_FONT = 1
test_all: test check_all

# Measure what a frame costs to compose, per workload, grid and render thread
# count. Settings are environment variables, see `src/bench/display_bench.rs`.
# Deliberately `--release`: a debug-profile frame cost says nothing useful.
bench:
	$(CARGO_CMD) test --release --bin st-rs display_bench $(CARGO_FEATURE_ARGS) -- --ignored --nocapture --test-threads=1

# --- maintenance -----------------------------------------------------------
# `fmt`/`update`/`upgrade` take no compile step, so they use `$(CARGO)` alone:
# a target directory or `--locked` means nothing to them.
format:
	$(CARGO) fmt --all

# Update `Cargo.lock` to the newest versions permitted by the `Cargo.toml` pins.
# This never edits `Cargo.toml`; use `upgrade` to raise the pins themselves.
update:
	$(CARGO) update

# Rewrite the Cargo.toml version requirements to the latest releases, then
# refresh the lockfile to match. Needs cargo-edit (`cargo install cargo-edit`),
# which provides the `cargo upgrade` subcommand.
upgrade:
	@command -v cargo-upgrade >/dev/null 2>&1 || { \
		echo "ERROR: cargo-upgrade not found; install with 'cargo install cargo-edit'."; \
		exit 1; \
	}
	$(CARGO) upgrade --incompatible
	$(CARGO) update

# --- checks ----------------------------------------------------------------
# Run every gate. A prerequisite list, not a recipe, so `-j` fans it out.
check_all: \
	check_ascii \
	check_rst_width \
	check_fmt \
	check_clippy \
	check_features

# Ensure all source files are ASCII-only (no stray Unicode). `git grep` replaces
# `git ls-files | xargs pcregrep` so a missing matcher or an odd filename fails
# loudly instead of passing: exit 1 is "no match", anything higher is git's own
# error. `-I` skips binary files, which are not source.
check_ascii:
	@set -eu; \
	status=0; \
	hits=$$(git grep -n -I -P '[^\x00-\x7F]' -- '*.rs' '*.toml') || status=$$?; \
	if [ $$status -gt 1 ]; then \
		echo "ERROR: git grep failed (status $$status); PCRE support required"; \
		exit 1; \
	fi; \
	if [ -n "$$hits" ]; then \
		echo "ERROR: non-ASCII characters found:"; \
		echo "$$hits"; \
		exit 1; \
	fi; \
	echo "ok: source files are ASCII-only"

# Ensure tracked *.rst docs wrap at 119 columns (matches the editor rule).
check_rst_width:
	@set -eu; \
	status=0; \
	hits=$$(git grep -n -I -P '.{120,}' -- '*.rst') || status=$$?; \
	if [ $$status -gt 1 ]; then \
		echo "ERROR: git grep failed (status $$status); PCRE support required"; \
		exit 1; \
	fi; \
	if [ -n "$$hits" ]; then \
		echo "ERROR: *.rst lines exceed 119 columns:"; \
		echo "$$hits"; \
		exit 1; \
	fi; \
	echo "ok: *.rst lines are <= 119 columns"

# Verify Rust source is formatted (non-destructive; fails on diff).
check_fmt:
	$(CARGO) fmt --all --check

# Run clippy on all targets of every workspace crate. The lint policy lives in
# Cargo.toml's `[workspace.lints.clippy]` (see the note there) so this gate, a
# manual `cargo clippy` and rust-analyzer all enforce the same set from one
# shared compile cache.
check_clippy:
	$(CARGO_CMD) clippy --workspace --all-targets $(CARGO_FEATURE_ARGS)

# The N+2 subset (no features, each alone, all together) catches any
# single-feature cfg typo; the full powerset (`check_features_powerset`) is
# opt-in - 2^N cargo checks recompile everything per combination, too slow
# for every `check_all` run. Feature names come from `FEATURE_NAMES`.
# One recipe rather than N prerequisites: the combinations share a target
# directory, so cargo serialises them on its lock anyway, and a single shell
# loop keeps the failure message next to the combination that failed.
check_features:
	@set -eu; \
	feats="$(FEATURE_NAMES)"; \
	if [ -z "$$feats" ]; then \
		echo "ERROR: no features derived from Cargo.toml"; \
		exit 1; \
	fi; \
	fcheck() { \
		echo "check: --no-default-features --features \"$$1\""; \
		$(CARGO_CMD) check --quiet --no-default-features --features "$$1" --all-targets; \
	}; \
	fcheck ""; \
	for f in $$feats; do fcheck "$$f"; done; \
	fcheck "$$feats"; \
	echo "feature checks passed: none, each of $$(echo $$feats | wc -w) alone, all together"

check_features_powerset:
	@set -eu; \
	feats="$(FEATURE_NAMES)"; \
	if [ -z "$$feats" ]; then \
		echo "ERROR: no features derived from Cargo.toml"; \
		exit 1; \
	fi; \
	n=$$(echo $$feats | wc -w); \
	total=$$((1 << n)); \
	for mask in $$(seq 0 $$((total - 1))); do \
		combo=""; \
		i=0; \
		for f in $$feats; do \
			if [ $$((mask >> i & 1)) -eq 1 ]; then combo="$$combo$$f "; fi; \
			i=$$((i + 1)); \
		done; \
		echo "check: --no-default-features --features \"$$combo\""; \
		$(CARGO_CMD) check --quiet --no-default-features --features "$$combo" --all-targets; \
	done; \
	echo "all $$total feature combinations compile"
