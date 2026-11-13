# SPDX-License-Identifier: MIT

"""
Check that all tracked source files have an SPDX license header.

Every ``*.py`` and ``*.rs`` file must contain ``SPDX-License-Identifier``
on the first line, or on the second line when the first is a shebang.
"""

__all__ = (
    "main",
)

import subprocess
import sys

_SPDX_MARKER = "SPDX-License-Identifier: MIT"


def _check_file(filepath: str) -> str | None:
    """Return an error string, or None if the file is correct."""
    try:
        with open(filepath, "r", encoding="utf-8") as fh:
            first_line = fh.readline()
            if first_line.startswith("#!"):
                spdx_line = fh.readline()
            else:
                spdx_line = first_line
            next_line = fh.readline()
    except (OSError, UnicodeDecodeError):
        return None  # Skip unreadable files.

    if _SPDX_MARKER not in spdx_line:
        return "missing SPDX header"
    if next_line.strip():
        return "missing blank line after SPDX header"
    return None


def main() -> int:
    """Check all tracked source files for SPDX headers."""
    result = subprocess.run(
        ["git", "ls-files", "-z", "*.py", "*.rs"],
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
        err = _check_file(p)
        if err is not None:
            errors.append((p, err))

    if errors:
        for path, err in errors:
            print("{:s}: {:s}".format(path, err))
        return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
