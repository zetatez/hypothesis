########
Features
########

.. |tick|  unicode:: U+2713
.. |cross| unicode:: U+2717
.. |gap|   unicode:: U+26A0
.. |none|  unicode:: U+2014
.. |dot|   unicode:: U+2022

Hypothesis is largely based on `foot <https://codeberg.org/dnkl/foot>`__, which is the
reference for every comparison below (behaviour and feature sets may differ
between foot releases). foot is the baseline, so it supports everything listed;
the tables record whether Hypothesis does.


Legend
======

- |tick| -- supported / implemented.
- |cross| -- out of scope (a deliberate omission).
- |gap| -- missing but feasible: not done yet, no design reason against it.
- |dot| -- not needed: no Hypothesis feature would consume it, so there is nothing
  to implement.
- |none| -- not applicable.


Scope
=====

Hypothesis deliberately keeps a minimal feature set. The biggest omission is
**scrollback / scrolling**: Hypothesis keeps only the on-screen grid (no history
buffer), so paging back, scrollback search, and reflow-on-scroll are all absent.

The |cross| omissions below are intentional, and the |dot| rows are not-needed
(nothing would consume them) -- *do NOT port either* from foot. The headline
|cross| omissions:

- Scrollback / scrolling-view / scrollback-search.
- Sixel images (the **kitty** graphics protocol *is* implemented; see below).
- URL auto-detection (distinct from the OSC-8 explicit hyperlinks that *are*
  implemented).
- IME (preedit).
- foot's *configurable* notifier command template (Hypothesis hardcodes foot's
  default ``notify-send`` invocation; the OSC 9 / OSC 777 ``notify`` path and
  the **full** OSC 99 (kitty) protocol -- buttons, activation/close reporting,
  ``p=close``/``p=alive``, ``--replace-id`` and icon caching -- *are*
  implemented, supervising a ``notify-send --wait`` helper per notification).
- The foot server/client daemon.
- Runtime config files.
- The **kitty** and **CSI-u** keyboard protocols (off by default in foot too;
  app opt-in only) -- but **modifyOtherKeys** (CSI-27) is *fully* implemented.


Terminal Emulation
==================

Terminal-emulation features foot supports, and whether Hypothesis implements them.

.. list-table:: Text, color & glyphs
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - SGR attributes
     - |tick|
     - |tick|
     - Bold/dim/italic/reverse/blink/conceal/strikethrough.
   * - Styled & coloured underlines
     - |tick|
     - |tick|
     - SGR 4:1-4:5 / 21 (single/double/curly/dotted/dashed) + 58/59 underline color.
   * - 256-color palette
     - |tick|
     - |tick|
     - 16 ANSI + 6x6x6 cube + grayscale ramp.
   * - True color (24-bit RGB)
     - |tick|
     - |tick|
     - SGR 38;2 / 48;2.
   * - VT100 line-drawing charset
     - |tick|
     - |tick|
     -
   * - Wide / CJK characters
     - |tick|
     - |tick|
     - unicode-width, with spacer cells.
   * - Combining marks
     - |tick|
     - |tick|
     - NFC pre-compose (vendored fcft table) + swash cluster shaping.
   * - Colour emoji
     - |tick|
     - |tick|
     - Whatever the system fallback resolves (no hardcoded font).
   * - System glyph fallback
     - |tick|
     - |tick|
     - fontconfig (default); with the feature off, only the user's fallback_fonts.
   * - Grapheme clustering
     - |tick|
     - |tick|
     - ZWJ emoji, regional-indicator flags, VS-15/16.

       - foot uses utf8proc;
       - Hypothesis uses unicode-segmentation (UAX #29) + unicode-width.
   * - Threaded rendering
     - |tick|
     - |tick|
     - A pool of render threads paints the frame's dirty rows, sized to the CPU
       count by default (foot's ``[main] workers=``; Hypothesis's ``config/user.rs``
       ``render_workers``, and 0 paints on the calling thread in both).

       - foot posts every worker on every frame and paints nothing itself;
       - Hypothesis wakes one per dirty row beyond the first, paints from the same
         queue on the calling thread, and waits only for the workers that took a
         row rather than for every one it woke;
       - foot's threads all reach the one glyph cache and take its lock per cell,
         where each Hypothesis thread memoizes what it has resolved
         (``doc/port.rst``).

       The pool takes one job besides a frame, in both: when the compositor holds
       buffers rather than releasing them straight back, the released buffer is
       brought up to the last presented frame on a render thread as soon as it
       comes back, instead of in the frame that reuses it (foot's ``-3`` queue
       entry / ``preapply_last_frame_damage``).
   * - Pixel-perfect box drawing
     - |tick|
     - |tick|
     - A port of foot's rasterizer, the ``box-drawing`` feature (default); with
       the feature off, the font's own glyphs (foot's
       ``box-drawings-uses-font-glyphs=yes``).
   * - Bold-text-in-bright
     - |tick|
     - |tick|
     - foot's ``bold-text-in-bright`` brightens a bold cell's foreground. Hypothesis
       exposes it as ``config/user.rs`` ``bold_in_bright`` (``Palette`` remaps a
       bold ANSI 0-7 cell to its bright 8-15 colour; ``Brighten`` blends toward
       white by ``bold_in_bright_amount``). Off by default, like foot.

.. list-table:: Screen, cursor & editing
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - Cursor movement
     - |tick|
     - |tick|
     - CUU/CUD/CUF/CUB, CUP/HVP, CHA/HPA, VPA, CNL/CPL; save/restore (DECSC/DECRC, ``ESC 7/8``).
   * - Cursor shape + blink (DECSCUSR)
     - |tick|
     - |tick|
     - Block / underline / beam, with DECSET 12 blink; DECTCEM (25) visibility.
   * - Cursor text colour
     - |tick|
     - |tick|
     - foot draws the block-cursor glyph in a configurable cursor *text* colour
       (``colors.cursor_fg``). Hypothesis exposes it as ``config/user.rs``
       ``cursor_text`` (compile-time, no OSC); ``None`` keeps the reverse-video
       default (the glyph takes the cell background), through the same contrast
       guard as foot. OSC 12 still sets only the cursor block colour.
   * - Character-set designation
     - |tick|
     - |tick|
     - SCS G0-G3, SI/SO, SS2/SS3, LS2/LS3. ASCII + DEC line-drawing 94-sets only; no UK/national sets.
   * - Tab stops
     - |tick|
     - |tick|
     - HT, HTS (``ESC H``), TBC (``CSI g``), CHT/CBT (``CSI I``/``CSI Z``).
   * - Scroll region & screen scroll
     - |tick|
     - |tick|
     - DECSTBM, IND/RI/NEL, SU/SD (``CSI S``/``CSI T``). No left/right margins (DECSLRM).
   * - DEC private modes
     - |tick|
     - |tick|
     - Reverse video (DECSCNM), origin (DECOM), autowrap (DECAWM), reverse-wrap, insert/replace (IRM).
   * - Line / char editing
     - |tick|
     - |tick|
     - IL/DL, ICH/DCH/ECH, ED/EL, REP (``CSI b``).
   * - Rectangular editing
     - |tick|
     - |tick|
     - DECFRA/DECERA/DECCRA/DECCARA/DECRARA.
   * - Alternate screen buffer
     - |tick|
     - |tick|
     - ?47 / ?1047 / ?1049 (+ ?1048 cursor save).
   * - Reset & alignment
     - |tick|
     - |tick|
     - DECSTR (``! p``), RIS (``ESC c``), DECALN screen-alignment test (``ESC # 8``).
   * - Scrollback buffer
     - |cross|
     - |tick|
     - **Out of scope:** Hypothesis keeps only the on-screen grid, no history.
   * - Scrolling-back view
     - |cross|
     - |tick|
     - **Out of scope:** no page-up / no scrolling view (no scrollback).
   * - Scrollback search
     - |cross|
     - |tick|
     - **Out of scope** (depends on scrollback).

.. list-table:: Escape / control sequences
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - Window title (OSC 0/2)
     - |tick|
     - |tick|
     - Plus the title stack (``CSI 22/23 t``).
   * - Dynamic colours (OSC)
     - |tick|
     - |tick|
     - OSC 4 / 10-12 / 17-19 / 104-119 + ``?`` queries.
   * - Clipboard (OSC 52)
     - |tick|
     - |tick|
     - Set/query, base64.
   * - Hyperlinks (OSC 8)
     - |tick|
     - |tick|
     - Explicit app links (Ctrl+click to open); no auto-detection.
   * - Pointer shape (OSC 22)
     - |tick|
     - |tick|
     - Via ``wp_cursor_shape``.
   * - Working directory (OSC 7)
     - |dot|
     - |tick|
     - foot records the shell's CWD URI to spawn new windows / pipe commands /
       launch URLs in it. Hypothesis has no such consumer, so it silently
       ignores OSC 7 (incl. under tmux, which consumes OSC 7 itself and never
       forwards it outward). Nothing would read a recorded CWD:

       - no daemon or new-window action
       - fixed keybindings
       - OSC-8 links are absolute
   * - Synchronized output (DCS 2026)
     - |tick|
     - |tick|
     - Frame-hold while active.
   * - DECRQSS / XTGETTCAP
     - |tick|
     - |tick|
     - Built-in terminfo subset for XTGETTCAP.
   * - Device attributes / DECRQM
     - |tick|
     - |tick|
     - DA1/2/3, XTVERSION, per-mode DECRQM queries.
   * - Sixel images
     - |cross|
     - |tick|
     - **Out of scope**. Inline images instead come from the kitty protocol
       (next row); sixel is a second, unrelated encoding Hypothesis does not carry.
   * - Kitty graphics protocol
     - |tick|
     - |tick|
     - APC ``ESC _ G ... ESC \``: PNG (``f=100``) and raw RGB/RGBA (``f=24``/``f=32``),
       chunked uploads (``m=1``), direct and file transmission (``t=d``/``t=f``),
       ``a=t``/``a=T``/``a=p``, cell/pixel placement with ``c``/``r``/``X``/``Y``,
       source cropping (``x``/``y``/``w``/``h``), image numbers (``I``),
       ``p=0`` place-only uploads, ``U=1`` virtual placements with
       ``U+10EEEE`` Unicode placeholders, ``(z, image id)`` z-order and every
       ``a=d`` delete variant. Placements follow scrolling, ED 2, alt-screen
       switches and RIS.
       **Not implemented**: ``o=z`` compression and shared-memory transmission
       -- those two queries answer ``ENOTSUP`` rather than claiming support
       (``doc/port.rst``: ``kitty-graphics-partial``).
   * - Desktop notifications
     - |tick|
     - |tick|
     - OSC 9 (iTerm2), OSC 777 ``notify`` and the **full** OSC 99 (kitty)
       protocol -> a supervised ``notify-send --wait`` helper per notification.
       Title/body, urgency, timeout, app-name, category, icon (symbolic + cached
       raw data), sound, ``o=``/``inhibit_when_focused`` focus gating, ``p=?``
       caps, clickable buttons + ``a=`` activation and ``c=`` close reports back
       to the client, click-to-focus, ``--replace-id`` and ``p=close``/
       ``p=alive``. Only foot's *configurable* command
       template is out of scope (Hypothesis hardcodes foot's default invocation).
   * - XTSAVE / XTRESTORE (``CSI ?Pm s`` / ``r``)
     - |tick|
     - |tick|
     - Push/pop of DEC-private mode state, for every mode Hypothesis tracks.
   * - In-band resize notify (DEC 2048)
     - |tick|
     - |tick|
     - Opt-in resize report, sent on enable and on every geometry change.
   * - Theme-change report (DEC 2031 / ``CSI ?996n``)
     - |tick|
     - |tick|
     - Reports light/dark colour-scheme changes. Hypothesis is single-theme, so the
       query always answers dark and the change report never fires.
   * - Visibility report (DEC 2033 / ``CSI ?998n``)
     - |tick|
     - |tick|
     - Reports whether the window is observable, so an application can stop
       drawing while hidden. ``xdg_toplevel`` suspension is the only source of a
       "not visible" answer; anything else stays conservative.
   * - Shell integration (OSC 133)
     - |cross|
     - |tick|
     - Prompt/command marks (foot uses them for jump-to-prompt over scrollback).
       Hypothesis has no scrollback and no jump-to-prompt, so nothing would consume
       the marks.
   * - Kitty text sizing (OSC 66)
     - |cross|
     - |tick|
     - Per-run forced width/scaling. Out of scope (no text-sizing model).
   * - Private flash (OSC 555)
     - |cross|
     - |tick|
     - foot's private 50 ms flash escape. The visual bell already covers BEL;
       this private extension is out of scope.

.. list-table:: Keyboard & mouse
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - Keyboard input
     - |tick|
     - |tick|
     - Text, cursor/keypad, DECCKM/DECKPAM, Ctrl/Alt, key repeat.
   * - Modified keys (xterm ``;N``)
     - |tick|
     - |tick|
     - Shift/Alt/Ctrl on cursor/nav/function keys.
   * - Compose / dead keys
     - |tick|
     - |tick|
     - ``xkb_compose_state``-backed (``input.rs``): dead-key sequences and the
       Compose key compose via the locale's Compose table; falls back gracefully
       when the locale ships no table.
   * - IME (preedit)
     - |cross|
     - |tick|
     - **Out of scope** (``text-input-v3``).
   * - Kitty / CSI-u keyboard
     - |cross|
     - |tick|
     - **Out of scope** (also ``modifyOtherKeys``).
   * - Mouse reporting
     - |tick|
     - |tick|
     - ?1000/1002/1003 + SGR ?1006/1015/1016, focus ?1004, alt-scroll ?1007.
   * - Hide pointer while typing
     - |gap|
     - |tick|
     - foot's ``mouse.hide-when-typing`` (off by default). Not done yet -- could be supported (the
         ``CURSOR_SHAPE_HIDDEN`` path), just not implemented.

.. list-table:: Selection & input
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - Selection & clipboard
     - |tick|
     - |tick|
     - Char/word/line/block, primary + clipboard, bracketed paste.
   * - Drag-and-drop receive
     - |tick|
     - |tick|
     - Dropped text/URIs paste like a clipboard paste; ``file://`` URIs become (shell-quoted, off the alt screen)
         paths, bracketed when the app enabled it. Ported from foot's ``wl_data_device`` enter/drop handlers.
   * - Keyboard URL detection
     - |cross|
     - |tick|
     - **Out of scope:** explicit OSC 8 links only, no jump-label URL mode.


Windowing (Wayland / X11)
=========================

Both backends are compiled into the same binary and chosen at runtime
(``HYPOTHESIS_BACKEND=wayland|x11``, else ``WAYLAND_DISPLAY`` -> Wayland, else
``DISPLAY`` -> X11). The Wayland backend is the complete one; X11 renders the
same terminal core through MIT-SHM ``shm_put_image`` and uses the X server's
own xkb keymap.

.. note::

   No alpha / translucent-background support yet (Hypothesis is always opaque).

.. list-table:: Window & desktop
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - On-the-fly font resize
     - |tick|
     - |tick|
     - Ctrl+= / Ctrl+- / Ctrl+0 and st's Ctrl+Shift+PageUp / PageDown / Home
       (also Ctrl+Shift+K / J / O), one pixel per step.
   * - HiDPI font sizing
     - |tick|
     - |tick|
     - Integer + fractional; integer-only unless the compositor advertises both
       ``wp-viewporter`` and ``fractional-scale-v1``.
   * - Bell actions
     - |tick|
     - |tick|
     - Warm flash, xdg-activation urgency hint and a desktop notification (foot's ``bell.flash`` /
       ``bell.urgent`` / ``bell.notify``; all default off).
   * - Audible / system bell
     - |tick|
     - |tick|
     - ``xdg-system-bell-v1`` ring on ``BEL``. Where the compositor lacks the
       protocol only the flash, urgency and notification actions are left, and
       those are all default off.
   * - Server / daemon mode
     - |cross|
     - |tick|
     - **Out of scope** (no foot-server/client split).
   * - Multi-seat
     - |cross|
     - |tick|
     - Single seat only.
   * - X11 backend
     - |tick|
     - |cross|
     - Core X11 window with ICCCM/EWMH properties, X selections, OSC 52 and the
       server keymap via ``libxkbcommon-x11``. The renderer defaults to EGL +
       OpenGL ES (one instanced draw per frame over a glyph atlas) and falls back
       to the CPU blitter when no GLES 3 context is available or an image is
       visible; ``HYPOTHESIS_GPU=0`` forces the CPU path. MIT-SHM damage uploads
       remain the CPU path's present mechanism (``HYPOTHESIS_X11_NO_SHM=1``
       forces ``put_image``). **Not implemented**: DnD, ``wp_cursor_shape``/OSC 22
       pointer shapes, interactive OSC 99 report tracking, and ``INCR`` clipboard
       transfers.

Protocol Support
----------------

Every Wayland protocol foot binds, and whether Hypothesis implements it. See
``plan_protocol.rst`` for the full per-protocol analysis. (Note: some |tick|
protocols still have a missing sub-feature called out in the notes -- e.g.
Compose on ``wl_seat``.)

.. list-table:: Core (``wayland.xml``)
   :header-rows: 1
   :class: valign
   :widths: 26 6 6 62

   * - Protocol
     - Hypothesis
     - foot
     - Notes
   * - ``wl_compositor``
     - |tick|
     - |tick|
     - One toplevel surface + present cycle. No ``set_opaque_region`` hint (minor perf gap).
   * - ``wl_subcompositor``
     - |dot|
     - |tick|
     - CSD / search / scrollback / URL-overlay subsurfaces all out of scope; Hypothesis has one surface.
   * - ``wl_shm``
     - |tick|
     - |tick|
     - CPU-blit render buffers. ARGB8888 only (no 10/16-bit depth, always opaque).
   * - ``wl_seat``
     - |tick|
     - |tick|
     - Keyboard + pointer at parity. No ``wl_touch``; no Compose/dead-key; no v8 high-res scroll.
   * - ``wl_output``
     - |tick|
     - |tick|
     - Integer HiDPI scale via enter/leave. No ``global_remove`` (hot-unplug) pruning.
   * - ``wl_data_device_manager``
     - |tick|
     - |tick|
     - Two data flows:

       - clipboard copy/paste at parity (MIME set, bracketed paste)
       - drag-and-drop receive (enter/drop, COPY action)

.. list-table:: Stable extensions
   :header-rows: 1
   :class: valign
   :widths: 26 6 6 62

   * - Protocol
     - Hypothesis
     - foot
     - Notes
   * - ``xdg-shell`` (``xdg_wm_base``)
     - |tick|
     - |tick|
     - Toplevel shell role, configure/ack, title/app-id, maximize/fullscreen. CSD move/resize out of scope.
   * - ``presentation-time``
     - |dot|
     - |tick|
     - foot binds it only behind a debug flag for latency stats; not part of render pipeline. Not needed.
   * - ``viewporter``
     - |tick|
     - |tick|
     - Backs fractional scaling: maps the device-px buffer onto the logical
       destination. Subsurface use out of scope.

.. list-table:: Unstable extensions
   :header-rows: 1
   :class: valign
   :widths: 26 6 6 62

   * - Protocol
     - Hypothesis
     - foot
     - Notes
   * - ``xdg-decoration-v1``
     - |tick|
     - |tick|
     - Requests ``SERVER_SIDE`` decorations (the only decorated path, since Hypothesis draws no CSD).
   * - ``xdg-output-v1``
     - |dot|
     - |tick|
     - Logical-geometry / DPI sizing. Not needed -- both scale sources bypass it:

       - integer scales (1x-8x, incl. 4x) from ``wl_output.scale`` via ``set_buffer_scale``
       - fractional scales from ``fractional-scale-v1`` directly

       The logical output geometry this provides is never consulted.
   * - ``primary-selection-v1``
     - |tick|
     - |tick|
     - Middle-click paste + auto-copy on select; mirrors the clipboard code. Parity.
   * - ``text-input-v3``
     - |cross|
     - |tick|
     - IME / preedit; deliberately out of scope.

.. list-table:: Staging extensions
   :header-rows: 1
   :class: valign
   :widths: 26 6 6 62

   * - Protocol
     - Hypothesis
     - foot
     - Notes
   * - ``xdg-activation-v1``
     - |tick|
     - |tick|
     - Urgency hint on ``BEL`` while unfocused (mode 1042), and raising the
       window when a notification is activated -- with the daemon's token where
       it supplies one, otherwise minting our own, as for the urgency hint.
       foot's remaining activation-token uses (URL-open, daemon) are out of
       scope.
   * - ``fractional-scale-v1``
     - |tick|
     - |tick|
     - Per-surface fractional scale, superseding ``wl_output.scale``.
       Pixel-perfect 1:1 via the viewport. Integer scaling otherwise.
   * - ``cursor-shape-v1``
     - |tick|
     - |tick|
     - Server-side pointer shape backing OSC 22. Auto I-beam over the grid (arrow once an app enables mouse tracking,
       flipped back by the override mod), like foot. No client-cursor fallback.
   * - ``single-pixel-buffer-v1``
     - |dot|
     - |tick|
     - Overlay-tint allocation optimisation; Hypothesis does the visual-bell flash inline on the main buffer.
   * - ``xdg-toplevel-icon-v1``
     - |tick|
     - |tick|
     - Pixel-buffer icon: a procedural mark (black field, grey border,
       centered ``>_`` shell prompt) rasterised on demand at every size the compositor requests,
       keeping a buffer for each so it can show several at once - small titlebar,
       larger task switcher. foot sets it by name; Hypothesis draws its own.
   * - ``xdg-system-bell-v1``
     - |tick|
     - |tick|
     - Audible/system bell: ``ring`` the surface on ``BEL`` -- unconditional
       where the compositor offers it, and so the one bell action on by
       default.
   * - ``color-management-v1``
     - |dot|
     - |tick|
     - Gamma-correct linear blending (foot default-off, needs >8-bit buffers). Not needed.
   * - ``xdg-toplevel-tag-v1``
     - |dot|
     - |tick|
     - Session-management tag (foot default-off); Hypothesis has no CLI/config to supply one.
   * - ``ext-background-effect-v1``
     - |dot|
     - |tick|
     - Background blur; needs a translucent background (Hypothesis is always opaque).

.. list-table:: Build-only dependency
   :header-rows: 1
   :class: valign
   :widths: 26 6 6 62

   * - Protocol
     - Hypothesis
     - foot
     - Notes
   * - ``tablet-unstable-v2``
     - |none|
     - |none|
     - Code-generation dependency of ``cursor-shape-v1`` only; neither uses tablet input.


Configuration
=============

Hypothesis:
   has **no general runtime configuration**: CLI arguments (``-T title``,
   ``-g WxH``, ``-f font``, ``-- cmd``, ``-h``, ``-v``), plus two deliberate
   exceptions -- an **optional compile-time override file** (``config/user.rs``,
   git-ignored) that is *Rust source*, ``include!``-d and type-checked rather
   than parsed (no config parser, no dependency), and a small **runtime file
   for fonts only** (``font``, ``font-bold``, ``font-italic``,
   ``font-bold-italic``, ``font-size``).
foot:
   By contrast, reads ``foot.ini`` at runtime and reloads it live.

.. list-table:: Configuration model
   :header-rows: 1
   :class: valign
   :widths: 30 6 6 58

   * - Feature
     - Hypothesis
     - foot
     - Notes
   * - Runtime config file
     - |cross|
     - |tick|
     - foot reads/reloads ``foot.ini``. Hypothesis has only a font-only
       startup file (no live reload).
   * - Fonts / font size at runtime
     - |tick|
     - |tick|
     - ``~/.config/hypothesis/config`` (or ``$HYPOTHESIS_CONFIG``); CLI and
       compile-time defaults still layer around it.
   * - CLI arguments
     - |tick|
     - |tick|
     - ``-T``/``-g``/``-f``/``-e``(``--``)/``-h``/``-v``.
   * - Compile-time defaults
     - |tick|
     - |none|
     - Optional ``config/user.rs`` overrides ``Args``/``Palette`` defaults at build time; no foot equivalent.
   * - Configurable keybindings
     - |tick|
     - |tick|
     - foot via ``foot.ini``; Hypothesis via ``config/user.rs`` (compile-time, structured Rust, no CLI surface).
   * - Colour scheme / theme
     - |tick|
     - |tick|
     - foot runtime ``[colors]``; Hypothesis compile-time ``Palette`` defaults
       (built-ins mirror the user's foot ``[colors-dark]``).
   * - Render worker count
     - |tick|
     - |tick|
     - foot runtime ``[main] workers=``; Hypothesis compile-time ``config/user.rs``
       ``render_workers``. Both default to the CPU count.


Build Options
=============

One Cargo feature, on by default (plain ``cargo build`` enables it). Disable it
with ``--no-default-features``. (Distinct from the ``config/user.rs``
compile-time *value* overrides above; this is a Cargo feature.)

.. list-table:: Cargo feature flags
   :header-rows: 1
   :class: valign
   :widths: 26 74

   * - Feature
     - With it off
   * - ``fontconfig``
     - System fontconfig glyph fallback (locale/style aware). Off: no automatic
       system-wide fallback -- only the user's ``fallback_fonts`` cover missing
       glyphs, and no libfontconfig dependency. (The primary family is still
       resolved by a font-directory scan either way.)

The Wayland desktop integrations -- fractional scaling, the system bell, the
toplevel icon and desktop notifications -- were Cargo features too, and are now
always built. None of them pulled in a dependency (the ``staging`` protocols are
compiled either way), so turning one off bought nothing measurable while costing
a ``#[cfg]`` at every use site and a build matrix to keep them honest. Each
still degrades on its own at run time: the three protocol-backed ones when the
compositor does not advertise the protocol, notifications when ``notify-send``
is not installed.
