=====
ST-RS
=====

A minimal terminal (similar to `ST <https://st.suckless.org/>`__),
written in Rust, targeting Wayland.

Goals
=====

- To provide a stable terminal in a safe language.
- To focus on a minimal feature-set.

At the time of writing most of the terminals written in Rust have many features.
The aim of ST-RS is to have a minimal feature set - while remaining useful.
Working under the assumption additional features are provided by a multiplexor such as screen/TMUX.


Scope
=====

ST-RS deliberately keeps its feature set small.

- Fully featured terminal "display" - with support for outline fonts & emojis.
- No configuration (command-line arguments or build-time options).
- No scrolling.


Other Pages
===========

- `Features <https://codeberg.org/ideasman42/st-rs/src/branch/main/doc/features.rst>`__ -
  a feature breakdown.
- `Porting Notes <https://codeberg.org/ideasman42/st-rs/src/branch/main/doc/port.rst>`__ -
  keeping track of differences to FOOT.


Build
=====

ST-RS is built with Cargo:

.. code-block:: sh

   cargo build --release

The resulting binary is written to ``target/release/st-rs``.


Install
=======

.. code-block:: sh

   make install            # installs the binary and the terminfo entry

ST-RS sets ``TERM=st-rs`` and ships its own terminfo description
(``terminfo/st-rs.info``). This entry **must be installed** for terminal
applications to resolve ``TERM=st-rs``. ``make install`` compiles and installs
it with ``tic``; to install only the terminfo (e.g. into your home directory, no
privileges required):

.. code-block:: sh

   tic -x terminfo/st-rs.info        # installs to ~/.terminfo

The default system location is ``/usr/share/terminfo`` (override with
``make install TERMINFODIR=...``). If ``tic`` is unavailable the terminfo step
is skipped; 24-bit colour still works inside tmux regardless, because ST-RS also
answers tmux's capability probes directly over the terminal (XTGETTCAP).


Make Targets
============

``make help`` lists every target. The ones used day to day:

.. code-block:: sh

   make                    # release build, written to target/release/st-rs
   make DEBUG=1            # debug build, written to target/debug/st-rs
   make test               # cargo test --workspace
   make test_all           # the tests plus every check below
   make check_all          # formatting, clippy, ASCII, docs width, features
   make LOCKED=1 test      # fail rather than update a stale Cargo.lock

``make -j`` runs the checks concurrently; every ``cargo`` invocation shares one
target directory, so a parallel run builds each configuration once.


Usage
=====

Run the terminal directly:

.. code-block:: sh

   st-rs

Optionally pass a command to run instead of the default shell:

.. code-block:: sh

   st-rs -- <command> [args...]


Attribution
===========

This project is based on `foot <https://codeberg.org/dnkl/foot>`_, with some additional fixes & improvements.
Full credit goes to **foot** for the design & implementation.

Fixes will be up streamed to FOOT on a case-by-case basis.
