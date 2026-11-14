# Hypothesis build system.
#
#   make                 release build -> target/release/hypothesis
#   make DEBUG=1         debug build   -> target/debug/hypothesis
#   make test            workspace tests
#   make test_all        tests + every check, font-gated tests required
#   make check_all       ASCII, doc width, fmt, clippy, feature matrix
#   make install         binary + terminfo (PREFIX=/usr/local)
#   make dist            tar.gz with the binary, terminfo and README
#
# A gitignored `.env` (KEY = value) may override any variable below, for example
# `PREFIX = $(HOME)/.local` or `FEATURES = box-drawing`. Command-line values
# (`make install PREFIX=...`) still win.

-include .env

# --- toolchain -------------------------------------------------------------

CARGO ?= cargo
CARGO_FLAGS ?=
AWK ?= awk

# `LOCKED=1` makes a stale Cargo.lock an error instead of updating it.
LOCKED ?= 0
CARGO_CMD = $(CARGO) $(CARGO_FLAGS) $(if $(filter 1,$(LOCKED)),--locked)

# --- profile and output ----------------------------------------------------

# Release is the default; `DEBUG=1` (or `RELEASE=0`) selects the debug profile.
# An explicit `RELEASE` overrides `DEBUG`.
ifeq ($(origin RELEASE),undefined)
  RELEASE := $(if $(filter 1,$(DEBUG)),0,1)
endif
PROFILE := $(if $(filter 1,$(RELEASE)),release,debug)
PROFILE_FLAG := $(if $(filter 1,$(RELEASE)),--release,)

# Cargo reads CARGO_TARGET_DIR from the environment, so every subcommand
# (build, test, clippy, doc, clean) shares one directory without extra flags.
CARGO_TARGET_DIR ?= target
TARGET_DIR ?= $(CARGO_TARGET_DIR)
export CARGO_TARGET_DIR := $(TARGET_DIR)
BINARY := $(TARGET_DIR)/$(PROFILE)/hypothesis

# --- features --------------------------------------------------------------

# `FEATURES` is passed through as-is; `NO_DEFAULT_FEATURES=1` drops the
# Cargo.toml defaults first. Examples:
#   make FEATURES=box-drawing
#   make NO_DEFAULT_FEATURES=1 FEATURES=fontconfig
FEATURES ?=
NO_DEFAULT_FEATURES ?= 0
FEATURE_FLAGS = $(if $(filter 1,$(NO_DEFAULT_FEATURES)),--no-default-features) \
	$(if $(strip $(FEATURES)),--features "$(FEATURES)")

# Feature names from Cargo.toml, minus `default`, used by the matrix check.
FEATURE_NAMES := $(shell sed -n '/^\[features\]/,/^\[/p' Cargo.toml \
	| sed -n 's/^\([A-Za-z0-9_-][A-Za-z0-9_-]*\)[[:space:]]*=.*/\1/p' \
	| sed '/^default$$/d')

# --- install paths ---------------------------------------------------------

PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
BIN_PATH := $(DESTDIR)$(BINDIR)/hypothesis

TERMINFODIR ?= $(PREFIX)/share/terminfo
TERMINFO_SRC := terminfo/hypothesis.info
# `tic` writes an entry under both its first letter and its hex prefix.
TERMINFO_ENTRIES := $(DESTDIR)$(TERMINFODIR)/h/hypothesis \
	$(DESTDIR)$(TERMINFODIR)/68/hypothesis

# With PIN_TERMINFO=1 the install prefix's terminfo directory is baked into the
# binary, so spawned shells get $TERMINFO even under a non-standard PREFIX.
PIN_TERMINFO ?= 0
TERMINFO_ENV = $(if $(filter 1,$(PIN_TERMINFO)),HYPOTHESIS_TERMINFO_PATH='$(TERMINFODIR)')

# --- packaging -------------------------------------------------------------

VERSION := $(shell sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n 1)
OS := $(shell uname -s | tr '[:upper:]' '[:lower:]')
ARCH := $(shell uname -m)
DIST_DIR ?= dist
ARCHIVE := $(DIST_DIR)/hypothesis-$(VERSION)-$(OS)-$(ARCH).tar.gz

# --- goals -----------------------------------------------------------------

.DEFAULT_GOAL := all
.DELETE_ON_ERROR:

.PHONY: all help build test test_all bench run \
	install install-bin install-terminfo uninstall \
	dist deps doc fmt update upgrade clean distclean \
	check_all check_ascii check_doc_width check_fmt check_clippy \
	check_features

all: build ## Build the binary (default target)

# --- build -----------------------------------------------------------------

build: ## Build the binary (release unless DEBUG=1)
	@$(TERMINFO_ENV) $(CARGO_CMD) build $(PROFILE_FLAG) $(FEATURE_FLAGS)

run: ## Build and run (ARGS="..." for terminal arguments)
	@$(CARGO_CMD) run $(PROFILE_FLAG) $(FEATURE_FLAGS) -- $(ARGS)

# --- test ------------------------------------------------------------------

test: ## Run all workspace tests
	@$(CARGO_CMD) test --workspace $(FEATURE_FLAGS)

# Glyph-gated tests skip silently without a font; this run requires one so the
# paths they cover cannot disappear unnoticed.
test_all: export HYPOTHESIS_REQUIRE_FONT = 1
test_all: test check_all ## Tests plus every check, font-gated tests required

bench: ## Frame benchmark (release; HYPOTHESIS_BENCH_* configures it)
	@$(CARGO_CMD) test --release --bin hypothesis display_bench \
		$(FEATURE_FLAGS) -- --ignored --nocapture --test-threads=1

# --- install ---------------------------------------------------------------

install: install-bin install-terminfo ## Install binary and terminfo

install-bin: build ## Install the binary only
	install -Dm755 '$(BINARY)' '$(BIN_PATH)'
	@printf 'installed %s\n' '$(BIN_PATH)'

# `tic` is optional: without it the binary still installs, only TERM=hypothesis
# will not resolve until the entry is installed some other way.
install-terminfo: ## Install the terminfo entry only
	@set -eu; \
	if ! command -v tic >/dev/null 2>&1; then \
		printf 'warning: tic (ncurses) not found; terminfo NOT installed\n' >&2; \
		exit 0; \
	fi; \
	install -d '$(DESTDIR)$(TERMINFODIR)'; \
	tic -x -o '$(DESTDIR)$(TERMINFODIR)' '$(TERMINFO_SRC)'; \
	printf 'installed terminfo in %s\n' '$(DESTDIR)$(TERMINFODIR)'

uninstall: ## Remove installed files
	rm -f '$(BIN_PATH)' $(TERMINFO_ENTRIES)
	@printf 'removed %s and terminfo entry\n' '$(BIN_PATH)'

# --- checks ----------------------------------------------------------------

check_all: check_ascii check_doc_width check_fmt check_clippy check_features ## Every gate below

check_ascii: ## Source files are ASCII-only
	@set -eu; \
	status=0; \
	hits=$$(git grep -n -I -P '[^\x00-\x7F]' -- '*.rs' '*.toml') || status=$$?; \
	if [ $$status -gt 1 ]; then \
		printf 'ERROR: git grep failed (status %s); PCRE support required\n' "$$status" >&2; \
		exit 1; \
	fi; \
	if [ -n "$$hits" ]; then \
		printf 'ERROR: non-ASCII characters found:\n%s\n' "$$hits" >&2; \
		exit 1; \
	fi; \
	printf 'ok: source files are ASCII-only\n'

check_doc_width: ## doc/*.rst lines are at most 119 columns
	@set -eu; \
	status=0; \
	hits=$$(git grep -n -I -P '.{120,}' -- 'doc/*.rst') || status=$$?; \
	if [ $$status -gt 1 ]; then \
		printf 'ERROR: git grep failed (status %s); PCRE support required\n' "$$status" >&2; \
		exit 1; \
	fi; \
	if [ -n "$$hits" ]; then \
		printf 'ERROR: doc/*.rst lines exceed 119 columns:\n%s\n' "$$hits" >&2; \
		exit 1; \
	fi; \
	printf 'ok: doc/*.rst lines are at most 119 columns\n'

check_fmt: ## cargo fmt --all --check
	@$(CARGO) fmt --all --check
	@printf 'ok: rust source is formatted\n'

check_clippy: ## cargo clippy --workspace --all-targets
	@$(CARGO_CMD) clippy --workspace --all-targets $(FEATURE_FLAGS)

check_features: ## Compile no features, each alone, and all together
	@set -eu; \
	fcheck() { \
		printf 'check: features "%s"\n' "$$1"; \
		$(CARGO_CMD) check --quiet --no-default-features --features "$$1" --all-targets; \
	}; \
	fcheck ""; \
	for f in $(FEATURE_NAMES); do fcheck "$$f"; done; \
	fcheck "$(FEATURE_NAMES)"; \
	printf 'ok: feature combinations compile\n'

# --- maintenance -----------------------------------------------------------

fmt: ## Format the Rust source
	@$(CARGO) fmt --all

update: ## Update Cargo.lock within the Cargo.toml pins
	@$(CARGO) update

upgrade: ## Raise Cargo.toml version pins (needs cargo-edit)
	@command -v cargo-upgrade >/dev/null 2>&1 || { \
		printf 'cargo-upgrade not found; install with: cargo install cargo-edit\n' >&2; \
		exit 1; \
	}
	@$(CARGO) upgrade --incompatible
	@$(CARGO) update

doc: ## Build API docs for every workspace crate
	@$(CARGO_CMD) doc --workspace --no-deps
	@printf 'docs: %s\n' '$(abspath $(TARGET_DIR))/doc/hypothesis/index.html'

deps: ## Check required build tools
	@set -eu; \
	missing=''; \
	for tool in cargo cc $(AWK) git; do \
		command -v $$tool >/dev/null 2>&1 || missing="$$missing $$tool"; \
	done; \
	for tool in tic pkg-config; do \
		command -v $$tool >/dev/null 2>&1 || \
			printf 'note: %s not found (optional)\n' "$$tool"; \
	done; \
	if [ -n "$$missing" ]; then \
		printf 'missing tools:%s\n' "$$missing" >&2; \
		exit 1; \
	fi; \
	printf 'required build tools present\n'

# --- packaging -------------------------------------------------------------

dist: ## Build a tar.gz for this OS/arch
	@$(CARGO_CMD) build --release $(FEATURE_FLAGS)
	@set -eu; \
	stage='$(DIST_DIR)/stage/hypothesis-$(VERSION)'; \
	rm -rf '$(DIST_DIR)/stage' '$(ARCHIVE)'; \
	install -d "$$stage/terminfo"; \
	install -m755 '$(TARGET_DIR)/release/hypothesis' "$$stage/hypothesis"; \
	install -m644 LICENSE README.md "$$stage/"; \
	install -m644 '$(TERMINFO_SRC)' "$$stage/terminfo/hypothesis.info"; \
	tar -czf '$(ARCHIVE)' -C '$(DIST_DIR)/stage' 'hypothesis-$(VERSION)'; \
	rm -rf '$(DIST_DIR)/stage'; \
	printf 'archive: %s\n' '$(ARCHIVE)'

# --- clean -----------------------------------------------------------------

clean: ## Remove the cargo target directory
	@$(CARGO) clean --target-dir '$(TARGET_DIR)'

distclean: clean ## Remove build and packaging artifacts
	@rm -rf '$(DIST_DIR)'

# --- help ------------------------------------------------------------------

# Generated from the `##` text above, so targets and help cannot drift apart.
help: ## Show this help
	@printf 'Usage: make [target] [VAR=value]\n\nTargets:\n'
	@$(AWK) 'BEGIN {FS = ":.*##"} /^[a-z0-9_-]+:.*##/ {printf "  make %-16s %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@printf '\nVariables:\n'
	@printf '  %-22s %s\n' 'DEBUG=1' 'debug build instead of release'
	@printf '  %-22s %s\n' 'CARGO=$(CARGO)' 'cargo executable'
	@printf '  %-22s %s\n' 'TARGET_DIR=$(TARGET_DIR)' 'build output directory'
	@printf '  %-22s %s\n' 'LOCKED=1' 'pass --locked to cargo'
	@printf '  %-22s %s\n' 'FEATURES=' 'Cargo features to enable'
	@printf '  %-22s %s\n' 'NO_DEFAULT_FEATURES=1' 'drop the default features'
	@printf '  %-22s %s\n' 'PREFIX=$(PREFIX)' 'install prefix (DESTDIR supported)'
	@printf '  %-22s %s\n' 'TERMINFODIR' '$(TERMINFODIR)'
	@printf '  %-22s %s\n' 'PIN_TERMINFO=1' 'bake TERMINFODIR into the binary'
	@printf '  %-22s %s\n' 'ARGS=' 'arguments for `make run`'
	@printf '\nProfile: %s\nBinary: %s\nVersion: %s\n' \
		'$(PROFILE)' '$(abspath $(BINARY))' '$(VERSION)'