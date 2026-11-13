# SPDX-License-Identifier: MIT

"""
Check that tracked Rust files follow the project conventions.

Tests must never be in the source code. A tracked ``*.rs`` file may only
contain tests when it is:

- Inside a crate's ``tests/`` directory (a ``tests`` directory next to a
  ``Cargo.toml``), the preferred location.
- Named ``*_tests.rs``, holding the tests for its sibling ``*.rs`` file,
  for tests that need access to crate internals.
- Inside a crate's ``src/bench/`` directory, for benchmarks (``#[ignore]``
  tests) that need access to crate internals.

Any other file containing a test function (``#[test]`` and similar attributes)
or an inline ``#[cfg(test)]`` module body is reported.

Each ``*.rs`` file directly inside a crate's ``tests/`` directory is its own test
target, it must also be named ``*_tests.rs`` so its name differs from the crate
and from the source file it tests. Files in sub-directories (shared modules such
as ``tests/common/mod.rs``) are not test targets and may use any name.
"""

__all__ = (
    "main",
)

import os
import re
import subprocess
import sys

# Attributes that mark a test function, including `#[tokio::test]` style.
_TEST_ATTR_RE = re.compile(r"#\[\s*(?:[\w:]+::)?(?:test|bench)\s*[\](]")

# An inline test module: `mod name {`, as opposed to a `mod name;` declaration.
_CFG_TEST_RE = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")
_INLINE_MOD_RE = re.compile(r"^(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+\w+\s*\{")


def _crate_tests_dir_index(filepath: str) -> int:
    """
    Return the index of the path component of the crate's integration test directory
    (a ``tests`` directory next to a ``Cargo.toml``) containing ``filepath``, or -1.
    """
    parts = filepath.split("/")
    for i, part in enumerate(parts[:-1]):
        if part != "tests":
            continue
        crate_dir = "/".join(parts[:i]) or "."
        if os.path.isfile(os.path.join(crate_dir, "Cargo.toml")):
            return i
    return -1


def _is_crate_bench_path(filepath: str) -> bool:
    """Return True if ``filepath`` is inside a crate's ``src/bench/`` directory."""
    parts = filepath.split("/")
    for i, part in enumerate(parts[:-2]):
        if part != "src" or parts[i + 1] != "bench":
            continue
        crate_dir = "/".join(parts[:i]) or "."
        if os.path.isfile(os.path.join(crate_dir, "Cargo.toml")):
            return True
    return False


def _is_test_path(filepath: str) -> bool:
    """Return True if ``filepath`` is allowed to contain tests."""
    if filepath.endswith("_tests.rs"):
        return True
    if _is_crate_bench_path(filepath):
        return True
    return _crate_tests_dir_index(filepath) != -1


def _check_test_target_name(filepath: str) -> str | None:
    """Return an error when ``filepath`` is an integration test target without the ``_tests.rs`` suffix."""
    i = _crate_tests_dir_index(filepath)
    if i == -1:
        return None
    # Only files directly in `tests/` are test targets.
    if i != filepath.count("/") - 1:
        return None
    if filepath.endswith("_tests.rs"):
        return None
    return "integration test target must be named \"*_tests.rs\""


def _check_file(filepath: str) -> list[tuple[int, str]]:
    """Return a list of ``(line_number, message)`` errors for this file."""
    try:
        with open(filepath, "r", encoding="utf-8") as fh:
            lines = fh.read().splitlines()
    except (OSError, UnicodeDecodeError):
        return []  # Skip unreadable files.

    errors = []
    cfg_test_line = 0
    for line_number, line in enumerate(lines, 1):
        line_strip = line.strip()
        # Skip comments, a test attribute in a doc-comment example is not a test.
        if line_strip.startswith("//"):
            continue

        if _TEST_ATTR_RE.search(line_strip):
            errors.append((line_number, "test function in source code"))

        if _CFG_TEST_RE.fullmatch(line_strip):
            cfg_test_line = line_number
            continue
        if cfg_test_line:
            # Other attributes may sit between `#[cfg(test)]` and the item.
            if line_strip.startswith("#[") or not line_strip:
                continue
            if _INLINE_MOD_RE.match(line_strip):
                errors.append((cfg_test_line, "inline test module in source code"))
            cfg_test_line = 0

    return errors


def main() -> int:
    """Check all tracked Rust files, returning 1 when any errors are found."""
    result = subprocess.run(
        ["git", "ls-files", "-z", "*.rs"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        print("git ls-files failed: {:s}".format(result.stderr.strip()))
        return 1

    paths = [p for p in result.stdout.split("\0") if p]
    errors = []
    for p in sorted(paths):
        if (err_name := _check_test_target_name(p)) is not None:
            errors.append((p, 0, err_name))
        if _is_test_path(p):
            continue
        for line_number, err in _check_file(p):
            errors.append((p, line_number, err))

    if errors:
        for path, line_number, err in errors:
            if line_number:
                print("{:s}:{:d}: {:s}".format(path, line_number, err))
            else:
                print("{:s}: {:s}".format(path, err))
        return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
