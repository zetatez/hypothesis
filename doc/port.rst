###################
Hypothesis porting notes
###################

Hypothesis ports its terminal-emulation logic from foot (
``1.28.x``:
``152487e494993ad7fb5633a27c7d7ad0f8810ea5``
);

foot is the source of truth.
This file records the two kinds of intentional difference found during porting audits:

Documented divergences
   Where Hypothesis deliberately behaves differently from foot. Each item explains *why* the divergence is
   correct and gives an independent reference (typically VTE ``0.81.0-84-gf2f37d86`` and/or the relevant spec).
Documented fixes
   Places where foot's own logic looks like a bug, and Hypothesis does the correct thing instead.

..
   Every entry is identified by a **stable tag** (the kebab-case word in its heading, e.g. ``overlong-utf8``),
   never by a number -- numbers shift when items are added or removed. Code comments and cross-references cite the tag,
   so they stay valid no matter how this file is reordered. Anchor foot citations on the *function name*;
   line numbers drift.


Documented divergences
**********************

Places where Hypothesis intentionally differs from foot.

Terminal / VT
=============

``overlong-utf8``
-----------------

Overlong UTF-8 encodings are rejected (-> U+FFFD).

foot:
   ``vt.c`` ``action_utf8_33`` / ``action_utf8_44`` accepts overlong
   2/3/4-byte forms; each notes its own range ("the E0 range" / "the F0 range")
   "contains overlong encodings. We don't try to detect, as they'll still decode
   to valid UTF-32."  Only surrogates (3-byte) and code points > U+10FFFF
   (4-byte) are rejected.

Hypothesis:
   ``terminal/vt.rs`` rejects overlong encodings with U+FFFD.  A
   3-byte sequence yielding < U+0800 or a 4-byte sequence yielding < U+10000 is
   malformed; RFC 3629 section 3 and Unicode TR36 section 3.6 require rejection (a
   classic filter-bypass vector, e.g. an overlong ``/`` or NUL).  The W3 Encoding
   Standard decoder and VTE both reject -> U+FFFD.

Note: Hypothesis emits one U+FFFD *per rejected sequence*, not one per sub-part
(the W3 algorithm emits one per consumed byte).

Note: for the cases foot *also* rejects -- surrogates (3-byte) and code points
> U+10FFFF (4-byte) -- foot emits **nothing**, whereas Hypothesis emits one U+FFFD
per such sequence.  This is the same one-substitution-per-sequence policy
applied uniformly to every malformed form, and matches the W3 Encoding
Standard / VTE behaviour of substituting rather than silently dropping.

See also ``overlong-utf8-accepted`` (Documented fixes).

``xparsecolor-bad-digit``
-------------------------

A bad hex digit rejects the whole colour spec.

foot:
   ``osc.c`` ``parse_rgb`` / ``parse_legacy_color`` --
   ``if (!isxdigit(c)) rgb[i] |= 0;`` -- treats a non-hex digit as 0 and continues, accepting the
   malformed spec with a wrong colour.

Hypothesis:
   ``terminal/osc.rs`` ``scale_channel`` / ``parse_legacy_color`` --
   ``to_digit(16)?`` -- returns ``None`` on the first non-hex digit, rejecting the
   whole spec.  This matches the real X11 ``XParseColor`` (which fails on a
   malformed spec) and VTE (``pango_color_parse`` / the gtk+/pango parser returns
   ``None``/``nullopt`` on bad input).

See also ``xparsecolor-bad-digit-accepted``, ``xparsecolor-digit-overflow``,
``legacy-empty-hex-reject`` and ``rgb-empty-channel-reject`` (Documented fixes).

``decrqm-ansi-routing``
-----------------------

DECRQM (ANSI form) answered at ``CSI Ps $ p``, not foot's ``CSI ? Ps p``.

foot:
   ``csi.c`` ``csi_dispatch``, ``switch (term->vt.private)`` -- the ANSI/SM-RM DECRQM ``case 'p'`` lives inside the
   ``private[0] == '?'`` block (the block that ends with ``break; /* private[0] == '?' */``),
   so foot reports IRM with ``CSI ? 4 p`` -- a ``?`` prefix and **no**
   ``$`` intermediate.  Its plain ``$`` dispatch has no ``'p'`` case; the ``?$``
   block handles only the *DEC private* DECRQM (``CSI ? Ps $ p`` -> ``decrqm``).

Hypothesis:
   ``terminal/csi.rs`` ``csi_dispatch_dollar`` answers the ANSI DECRQM at
   ``CSI Ps $ p`` (the ``$`` intermediate, no ``?``), matching DEC STD 070 /
   the VT510 manual, where ANSI-mode DECRQM is ``CSI Ps $ p``.
   xterm and VTE (``Terminal::DECRQM``) likewise expect the ``$`` intermediate.
   Reply format (``CSI Ps ; status $ y``) and "only mode 4 (IRM) reportable"
   match foot exactly; only the *triggering* escape differs.
   Deliberately spec-correct.

``rep-count-cap-smaller``
-------------------------

REP's count is capped at ``num_rows * cols`` as foot caps it, but over a ring
that holds no scrollback, so the cap is far smaller.

foot:
   ``csi.c`` ``csi_dispatch`` ``case 'b'`` -- ``max_count = term->grid->num_rows
   * term->cols``, where the normal grid's ``num_rows`` is the power of two above
   *scrollback + screen rows* (``render.c``, the resize path). At foot's default
   scrollback that is a couple of thousand rows.

Hypothesis:
   ``terminal/csi.rs`` ``csi_rep`` uses the same expression, but Hypothesis keeps no
   scrollback, so its ring is the power of two above the screen rows alone -- at
   most twice the screen. A REP count between the two caps therefore repeats
   fewer times here, leaving the cursor elsewhere; the screen itself holds the
   same character either way, there being no scrollback to retain what scrolled
   off. ECMA-48 (8.3.103 REP) gives ``Pn`` no maximum, so neither cap is the
   conforming one -- both are guards against a ``0x7fffffff`` parameter looping
   ``term_print`` for hours, and matching foot's *value* would mean carrying
   foot's scrollback.

``osc52-utf8-only``
-------------------

OSC 52 clipboard is UTF-8 only (foot stores raw bytes).

foot:
   ``osc.c`` ``osc_to_clipboard`` stores the base64-decoded payload
   verbatim with ``xstrdup(decoded)`` and unsets the target only when the decode
   fails (``decoded == NULL``) or is empty (``decoded[0] == '\0'``).  A payload that
   decodes to valid-but-non-UTF-8 bytes is offered to the clipboard as-is.

Hypothesis:
   ``terminal/osc.rs`` ``osc_selection`` (the OSC 52 *set* path):
   ``base64::decode(data).filter(non-empty).and_then(|d| String::from_utf8(d).ok())``
   -- non-UTF-8 decoded bytes become ``None``, which *clears* the target rather
   than setting it.  Hypothesis's clipboard is ``Option<String>`` and is offered over
   Wayland with the ``text/plain;charset=utf-8`` MIME type, so it cannot carry
   non-UTF-8 content; rejecting it is arguably more correct than foot advertising
   non-UTF-8 bytes under a ``charset=utf-8`` MIME.  Empty/decode-failure both unset,
   matching foot.  Behaviour differs only for the pathological non-UTF-8 set.

``osc99-icon-cache-id-utf8``
----------------------------

OSC 99 ``g=`` (icon cache id) is UTF-8 only (foot stores raw bytes).

foot:
   ``osc.c`` ``kitty_notification`` -- ``icon_cache_id = xstrdup(value)`` --
   the ``g=`` value is stored verbatim, neither base64-decoded nor validated, so any
   byte sequence becomes the cache key.

Hypothesis:
   ``terminal/osc.rs`` ``osc_99`` -- ``from_utf8(val).ok()`` rejects a
   non-UTF-8 ``g=`` (the chunk keeps the prior value). The icon cache id is an
   ``Option<String>`` keyed into a ``String``-keyed cache and is conceptually text
   (kitty's protocol calls ``g`` an identifier / arbitrary string), so requiring
   UTF-8 is reasonable; carrying raw bytes would mean threading ``Vec<u8>`` through
   the notification type and the cache for a pathological input no real client
   sends.  Same ``Option<String>`` rationale as ``osc52-utf8-only``; behaviour
   differs only for a non-UTF-8 ``g=``.

``base64-decode-strictness``
----------------------------

OSC 52 base64 decode: skip ASCII whitespace, but reject nonzero padding bits.

foot:
   ``base64.c`` ``base64_decode`` rejects unless the *raw* ``strlen(s) % 4
   == 0`` (so any embedded byte, including whitespace, counts toward the length);
   its ``reverse_lookup`` maps whitespace to the *invalid* class, so a wrapped
   payload is rejected outright.  On a padded tail it does ``c &= 63; d &= 63;`` --
   *masking* the discarded sub-byte bits rather than checking them -- so a malformed
   tail like ``AB==`` decodes to ``\x00`` instead of being rejected.

Hypothesis:
   ``crates/base64`` ``decode`` has two deliberate robustness differences.

   * *More lenient on whitespace:* ASCII whitespace is skipped, and the
     quartet-alignment check counts only the *significant* (non-whitespace)
     characters.  OSC 52 clients legitimately hard-wrap long base64 payloads across
     lines; foot's raw ``strlen % 4`` rejects those.  A documented superset.
   * *Stricter on padding:* a padded tail whose discarded low bits are nonzero
     (``AB==``) is rejected (``acc & ((1 << bits) - 1) != 0`` -> ``None``), rather
     than masked away.  RFC 4648 section 3.5 explicitly allows a decoder to reject
     non-canonical padding, and a well-formed encoder never emits it, so this only
     rejects malformed input (which then clears the target, vs foot setting a stray
     ``\x00``).  VTE's GnuTLS-based decoder likewise rejects non-canonical input.

``=`` placement (only the final quartet's c/d slots, nothing significant after
padding) matches foot.

``clipboard-receive-edges``
---------------------------

Every foreign receive streams to the slave as it arrives, like foot: the decoder
(by MIME: plain, or per-line ``text/uri-list``) carries at most a partial URI line
across chunks, the sink (by action: paste sanitiser, or the OSC 52 reply's base64)
a deferred ``\r`` or partial 3-byte group.  Two content edge-cases diverge.

foot:
   ``selection.c`` ``fdm_receive`` streams each read chunk to the slave through its
   ``decoder`` (``fdm_receive_decoder_{plain,uri}`` -> the receive ``cb`` ->
   ``term_paste_data_to_slave``), re-arming a 2 s inactivity timer per chunk;
   ``osc.c`` ``from_clipboard_cb`` base64-encodes the OSC 52 reply with a 3-byte
   carry.  ``ESC[200~`` is written at paste start (``selection_from_clipboard``)
   and ``ESC[201~`` at completion (``receive_offer_done``); the OSC 52 prefix at
   query start (``osc_from_clipboard``), its terminator at completion
   (``from_clipboard_done``).

Hypothesis:
   ``window.rs`` ``PendingRead::stream`` runs each chunk through the same
   decoder/sink split (``OfferDecoder`` -> ``OfferSink``) straight to the PTY, with
   the same framing sites (``start_offer_read``, then completion).  Two content
   edge-cases remain:

   - ``sanitize_stream`` is stricter than foot's raw per-chunk stream
     (``crlf-chunk-boundary``): foot collapses ``\r\n`` -> ``\r`` only when both
     bytes land in one ``read()`` chunk (its ``i + 1 < left`` look-ahead), so a CRLF
     straddling a boundary reaches the slave as ``\r\r``.  Hypothesis carries the deferred ``\r`` across and always
     collapses -- the correct paste content.  The cost is latency, not content: a
     chunk-final bare ``\r`` waits for the next chunk, EOF or the 2 s abort.
   - Hypothesis routes the inactivity timeout through the same completion as EOF, where
     foot's ``fdm_receive_timeout`` calls ``clipboard_receive_done`` directly and
     skips the decoder's ``finish`` hook -- so a ``text/uri-list`` timeout drops an
     unterminated final URI in foot where Hypothesis still decodes it (noted at
     ``drain_offer_reads``).

``paste-own-text-shortcut``
---------------------------

Pasting, or answering an OSC 52 query from, a selection Hypothesis itself owns
completes synchronously from the stored text; foot round-trips it through
the compositor.

foot:
   ``selection.c`` ``selection_from_clipboard`` / ``selection_from_primary``
   and ``osc.c`` ``osc_from_clipboard`` do not special-case their own data
   offer: ``text_from_clipboard`` pipes a ``wl_data_offer_receive`` like any
   foreign offer, the compositor hands the write end back to foot's own
   ``send`` handler (``send_clipboard_or_primary``), and ``fdm_receive`` reads
   the bytes back in. Framing and ``is_sending_paste_data`` follow the
   asynchronous path: opener at start, closer / OSC 52 terminator sampled at
   completion, held-back output released then.

Hypothesis:
   ``window.rs`` ``read_selection`` completes at once from ``clipboard_text``
   / ``primary_text`` (``OfferAction::complete_now``; the OSC 52 reply goes
   through ``OfferAction::done`` so its terminator is the live one foot's
   completion would sample). Bytes and framing are identical; only the
   round-trip goes, and with it the chance of stalling against our own
   data-source handler on the same single-threaded loop. The flag is never
   set for these: nothing can interleave with a synchronous completion, which
   is exactly the ordering foot's hold-back exists to enforce.

``paste-shared-fifo-order``
---------------------------

Paste data queued behind an existing slave-output backlog keeps arrival
order; foot lets it jump ahead.

foot:
   ``terminal.c`` ``term_paste_data_to_slave`` checks only its own
   ``ptmx_paste_buffers`` before writing, so with ``ptmx_buffers`` still
   holding an earlier EAGAIN backlog the paste bytes go straight to the slave;
   and ``fdm_ptmx_out`` drains ``ptmx_paste_buffers`` before ``ptmx_buffers``.
   Either way, when the child has stopped reading, paste data written after
   normal bytes reaches the slave before them.

Hypothesis:
   ``window.rs`` ``PtyOut::queue_paste`` appends to the same FIFO as
   ``PtyOut::queue``, so paste data lands behind whatever backlog preceded
   the receive. Only observable when the child stops reading the PTY across a
   paste. foot's two lists exist for the hold-back (normal bytes queued
   *after* a receive begins wait for it - preserved here as ``PtyOut::held``),
   not to give pastes priority; the reordering is an artifact of that
   bookkeeping, not behaviour to match.


``selection-scroll-region-threshold``
-------------------------------------

With a custom DECSTBM scroll region, a selection inside it is cancelled at the
*region* edges, where foot's test reduces to the *screen* edges.

foot:
   ``selection.c`` ``selection_scroll_up`` / ``_down``, reached from
   ``term_scroll_partial`` -- a selection overlapping a non-scrolling region is
   cancelled first by ``selection_on_top_region`` / ``selection_on_bottom_region``;
   otherwise the cancel test works in scrollback coordinates (``grid_row_abs_to_sb``)
   which -- given foot's power-of-two scrollback ring (``num_rows`` >> ``rows``) --
   reduce to the screen top / bottom. Content scrolled up goes into scrollback, so an
   on-screen selection there is rarely cancelled.

Hypothesis:
   ``selection.rs`` ``selection_scroll`` keeps the same
   non-scrolling-region overlap check, but retains no scrollback: the ring is sized
   as foot sizes its alt grid's (``num_rows`` a power of two above ``rows``), and a
   slot rotating into view is erased, so any row scrolled out of the region is
   genuinely lost and the selection *must* be cancelled. Hypothesis gates the inner test
   on the DECSTBM *region* edges (``region.start`` / ``region.end``); for the default full-screen
   region this coincides with foot's screen edges, and for a custom region it cancels
   as soon as a selected row would leave the region -- arguably more correct (foot
   can leave a selected row stranded in a fixed non-scrolling region). A literal port
   of foot's ring reduction is unavailable without scrollback.

Input / keyboard (verified behaviors)
=====================================

These items document non-obvious input behaviors where Hypothesis matches foot
exactly.  They are recorded here because they are easy to get wrong and the
corresponding tests cover them deterministically (no Wayland session needed).

``ctrl-digit-csi27``
--------------------

Ctrl+digit keys: no control-transform, emit CSI 27.

foot:
   ``Ctrl+1`` and ``Ctrl+9`` do not control-transform under xkb (unlike
   ``Ctrl+2`` which yields ``NUL``), so the key string is the digit itself; foot
   emits ``CSI 27 ; 5 ; <keysym> ~`` (e.g. ``CSI 27;5;49~`` for ``Ctrl+1``).

Hypothesis:
   emits the same ``CSI 27 ; 5 ; <keysym> ~`` sequence.

``Ctrl+0`` also does not control-transform, but in both foot and Hypothesis it is
the ``font-reset`` key binding (matched before key generation), so it resets the
font size rather than emitting ``CSI 27;5;48~``.  That sequence is produced only
as a fallthrough, if the binding is disabled.

``ctrl-punct-csi27``
--------------------

Ctrl+punctuation: no control-transform, emit CSI 27.

foot:
   ``Ctrl+.`` yields ``"."`` (the period), not a control byte, so foot
   emits ``CSI 27 ; 5 ; 46 ~``.

Hypothesis:
   emits the same sequence.

``super-mod-param``
-------------------

Super (logo) modifier maps to the ``MOD_META`` range (;9).

foot:
   ``Super+Up`` -> ``ESC [ 1 ; 9 A``.  The ``MOD_META`` modifier parameter is 8,
   giving 1 + 8 = 9.

Hypothesis:
   matches foot's modifier-parameter encoding for the logo (Super/Windows) key.

``alt-three-way``
-----------------

Alt three-way mode (modes 1036 / 1034).

foot:
   with both ``meta_esc_prefix`` (1036) and ``meta_eight_bit`` (1034) on (the
   default), ``Alt+a`` -> ``ESC a``.  With 1036 off and 1034 on, the 8th bit is
   set and the result is UTF-8 re-encoded (``0x61 | 0x80 = 0xe1`` -> ``U+00E1``).
   With both off, Alt is ignored.

Hypothesis:
   matches foot's three-way logic exactly.

``return-mods-csi27``
---------------------

Return with modifiers emits CSI 27.

foot:
   ``Shift+Return`` -> ``CSI 27;2;13~``; ``Ctrl+Return`` -> ``CSI 27;5;13~``;
   ``Alt+Return`` -> ``ESC CR``; bare Return -> ``CR``.

Hypothesis:
   matches foot in all four cases.

``keybind-subset-match``
------------------------

Local key bindings match on a modifier *subset*.

foot:
   ``input.c`` ``key_press_release`` matches key bindings inline and dispatches
   via ``execute_binding``; mouse in ``match_mouse_binding`` -- a shortcut fires
   only on ``bind->mods == mods`` -- *exact* modifier equality.  ``Ctrl+Shift+Alt+C`` does
   **not** trigger a ``Ctrl+Shift`` Copy binding; the keypress falls through to the
   application.

Hypothesis:
   ``keybind.rs`` ``Bind::matches`` -- ``mods.contains(self.mods)`` -- the
   bind's modifiers must be a *subset* of those held, so extra modifiers are
   ignored (``Ctrl+Shift+Alt+C`` still copies).  Deliberate: it mirrors Hypothesis's
   prior hardcoded ``Ctrl+Shift`` checks and is covered by ``keybind_tests.rs``.
   Narrow surface (only the handful of terminal-local shortcuts); the trade-off is
   that an application cannot receive a superset chord that overlaps a binding.

This subset match also *subsumes* foot's consumed/locked-modifier handling. foot
matches the exact set ``mods & ~consumed`` with locked (CapsLock/NumLock)
modifiers filtered out (``get_current_modifiers`` + ``key_press_release``):
because its match is exact, it must subtract the modifiers consumed to form the
symbol (e.g. the Shift that capitalises ``c`` into ``C`` for a ``Ctrl+Shift+c``
binding) and any lock, or the binding would never equal ``bind->mods``. Hypothesis
matches the effective set as a subset, so a consumed Shift or a held lock is
simply an *extra* modifier that ``contains`` ignores - the binding still fires.
Subtracting consumed modifiers here (as foot does) would in fact *break* Hypothesis:
the ``Ctrl+Shift+c`` press resolves to symbol ``C`` with Shift consumed, leaving
only ``Ctrl``, which is not a superset of the binding's ``Ctrl+Shift``. So Hypothesis
deliberately does NOT subtract consumed/locked modifiers;
the subset match is the equivalent, and the two designs must stay paired.

``keybind-single-pass``
-----------------------

One case-insensitive translated-symbol match pass, not foot's three passes.

foot:
   ``input.c`` ``key_press_release`` matches a press in three ordered passes --
   untranslated (raw level-0) symbols, the translated symbol (``mods & ~consumed``),
   then raw key codes.  ``key-binding.c`` ``key_binding_load_keymap`` resolves a
   binding's *shifted* symbol against the live keymap when the binding is loaded
   (``maybe_repair_key_combo``), so e.g. a ``plus`` binding is found whether ``+``
   is reached shifted or on its own level.

Hypothesis:
   ``keybind.rs`` ``Bind::matches`` / ``list_matches`` does a single pass over
   the translated symbol, compared case-insensitively for ASCII letters
   (``keysym_eq``/``keysym_lower``: ``Ctrl+Shift+c`` reports ``C`` and still matches
   a ``KEY_c`` binding). Where a shifted symbol is *not* a letter, the binding list
   simply enumerates both variants -- ``font-increase`` binds ``KEY_equal`` AND
   ``KEY_plus``, ``font-decrease`` binds ``KEY_minus`` AND ``KEY_underscore`` -- so
   the shifted form is matched directly without a keymap round-trip. This covers
   Hypothesis's fixed, compile-time binding set exactly; foot's dynamic three-pass
   machinery exists for arbitrary user-configured bindings, which Hypothesis does not
   have (config is compile-time only). Paired with ``keybind-subset-match``.

Rendering / font-metric choices
===============================

``cell-width-unhinted``
-----------------------

Cell width from the autohinter's grid-fit of the 'M' advance; a fontconfig with
hinting off, or full hinting on a bytecode-instructed font, hands foot a different
one.

foot:
   ``terminal.c`` ``term_set_fonts`` -- ``int advance = M->advance.x``, the advance
   of an 'M' rasterized by fcft, taken as is.  With hinting on FreeType grid-fits
   it to a whole pixel whatever the style: the autohinter
   (``FT_LOAD_TARGET_LIGHT``, which fontconfig's default ``hintslight`` selects)
   ends with an unconditional ``FT_PIX_ROUND`` of ``horiAdvance`` (afloader.c
   ``af_loader_load_glyph``), and the native hinters go through
   ``ft_glyphslot_grid_fit_metrics`` (ftobjs.c ``FT_Load_Glyph``) -- but under
   ``hintfull``/``hintmedium`` a TrueType font's bytecode runs first and may move
   the phantom points the advance comes from.  Only ``hinting=false`` /
   ``hintstyle=none`` (``FT_LOAD_NO_HINTING``, fcft.c ``instantiate_pattern``)
   leave it fractional, and the ``int`` truncates.  Falls back to
   ``fonts[0]->max_advance.x`` (fcft ``ceil``s it) when 'M' is absent.

Hypothesis:
   ``font.rs`` ``hinted_advance`` -- ``FtScale::round_px`` over the font-unit
   advance, which is the autohinter's ``FT_PIX_ROUND(FT_MulFix(..))`` exactly, so
   the cell width (``compute_metrics``) and the monospace check
   (``check_if_font_is_monospaced``) match foot's under light hinting.
   Checked against FreeType on every installed monospace font at whole and
   fractional sizes from 8 to 48px, no mismatches; the ``max_advance`` fallback is
   the same round.  Every other metric that sizes the cell or its decorations goes
   through ``FtScale`` likewise (plus ``ft_underline_position`` for the
   top-edge-to-centre shift ``sfnt_load_face`` applies to the ``post`` position,
   which swash reports raw),
   checked the same way against fcft's arithmetic.

   Residual: Hypothesis reads no fontconfig hint settings and runs no bytecode, so
   hinting off gets foot a truncated advance where Hypothesis rounds, and full hinting
   on an instructed font (DejaVu Sans Mono, Liberation Mono, Bitstream Vera, at
   fractional sizes) can move it a pixel either way.  A bitmap strike (Noto Color
   Emoji) differs too: FreeType takes ``FT_Select_Metrics`` (no ``y_scale``) and
   fcft applies a ``pixel_size_fixup`` Hypothesis has no equivalent of -- reachable only
   with such a font as ``font=``, the style primary being the only face read.

``curly-underline``
-------------------

The curly (``4:3``) underline is not anti-aliased.

foot:
   ``render.c`` ``draw_styled_underline``, ``UNDERLINE_CURLY`` -- composites a
   pair of trapezoids (``pixman_composite_trapezoids``) running ``bot`` ->
   ``top`` -> ``bot`` across the run, each clipped to the ``3 * thickness``
   band.  Their edges are straight lines, so the curl is a triangle wave;
   pixman feathers them by coverage.

Hypothesis:
   ``render.rs`` ``Surface::draw_curl``, which ``draw_underline`` calls for
   ``UnderlineStyle::Curly`` -- draws the same wave column by column: ``2 * th``
   rows per column, centred on the line and cut by the band, with foot's ``th``
   (spelled ``half_stroke`` there).  The band, the phase, the split at the
   truncated ``half_x``, the stroke's widening as the wave steepens, and the lean
   past the run's ends all follow foot, and the cell clip trims the lean here as
   it does there.

   What the ``fill`` blitter cannot do is coverage, so every edge is hard: a
   column's stroke is placed by rounding the line to the nearest whole row,
   where pixman would have spread it across two at partial alpha.  A
   partly-covered row is therefore painted whole or not at all -- and the
   rounding is Hypothesis's own, foot having nothing to round.

   The other four styles (single/double/dotted/dashed) are exact.

``multi-output-scale-max``
--------------------------

On multiple outputs (no fractional-scale protocol), the buffer scale is the max
of the outputs' scales, not the most-recently-entered output's.

foot:
   ``terminal.c`` ``term_update_scale`` -- with neither
   ``wp_fractional_scale_v1`` nor ``wl_surface.preferred_buffer_scale`` available,
   the scale is ``tll_back(win->on_outputs)->scale`` -- the output the surface most
   recently entered. A window straddling a 1x and a 2x output renders at whichever it
   entered last.

Hypothesis:
   ``window.rs`` ``recompute_scale`` takes the max integer
   ``wl_output.scale`` over all the surface's current outputs. Hypothesis binds
   ``wl_compositor`` at ``version.min(4)``, so it never receives
   ``preferred_buffer_scale`` (v6) and the max is the live policy, not a legacy
   fallback. The max keeps a window straddling a 1x and a 2x output crisp on the
   hi-DPI output (rendered sharp, then downscaled by the compositor for the 1x one),
   which is also what a v6 / fractional compositor sends via
   ``preferred_buffer_scale`` / ``wp_fractional_scale_v1``.

``cluster-single-face``
-----------------------

A combining-character cluster is rasterised from one font; foot can draw each
mark from a different fallback font.

foot:
   ``render.c`` ``render_cell`` -- with grapheme shaping on
   (``can_shape_grapheme && tweak.grapheme_shaping``) it shapes the whole cluster via
   ``fcft_rasterize_grapheme_utf32`` (HarfBuzz), which can resolve glyphs from
   several fonts in the fallback chain; with it off it rasterises each mark via
   ``fcft_rasterize_char_utf32``, each doing its own per-glyph fallback. Either way a
   base and its marks may come from different fonts.

Hypothesis:
   ``font.rs`` ``cluster_face`` / ``rasterize_cluster`` always shapes and
   picks a single face for the cluster -- the first chain face (the primary heads
   the chain) covering every char, else the base character's font resolved exactly
   as the single-glyph path resolves it, else the primary (fcft's
   ``font_for_grapheme`` tail). A mark the chosen
   face lacks renders ``.notdef``. Per-mark multi-font compositing is a sizeable
   refactor (shape, detect missing glyphs, re-shape each gap against a fallback,
   composite), and foot itself gates the shaped path behind a config toggle. The
   common case -- a base and its marks from one font -- is identical; only a cluster
   whose marks span fonts differs.

``cluster-failed-glyph-blank``
------------------------------

A cluster glyph that fails to rasterise is kept as a blank carrying its shaped
advance; foot abandons the shaped cluster and redraws it by another path.

foot:
   ``fcft.c`` ``fcft_rasterize_grapheme_utf32``, the per-glyph loop -- a
   ``glyph_for_index`` failure is ``goto err``: the whole grapheme is dropped and
   the call returns ``NULL``.  ``render.c`` ``render_cell`` then takes the
   ``grapheme == NULL`` path: the base is rasterised alone through
   ``fcft_rasterize_char_utf32`` and each mark is composited on by the legacy
   per-mark loop (``composed != NULL``), which positions marks by their own
   bearing rather than by shaping.

Hypothesis:
   ``font.rs`` ``rasterize_cluster`` -- the failed glyph becomes an inkless
   ``Glyph`` with the shaped advance and offsets, and the rest of the run is
   drawn where shaping placed it.  The glyph index came from this font's own
   shaping, so a failure means a broken glyph in the font, and the legacy
   per-mark loop is not otherwise ported (``cluster-single-face``); a second
   drawing path for a broken font is not worth carrying.  Differs from foot only
   for that font, and then by keeping the other glyphs shaped.

``fallback-coverage-cmap``
--------------------------

A fallback font's coverage is read off its own ``cmap`` by the first search that
reaches it, which opens the file once; foot reads fontconfig's charset off the
sorted pattern and never opens a font it will not draw from.

foot:
   ``fcft.c`` ``fcft_from_name`` -- the loop over the ``FcFontSort`` tail copies
   each pattern's ``FC_CHARSET`` into ``struct fallback::charset``.
   ``fcft_rasterize_char_utf32`` (the ``search_fonts`` loop) and
   ``font_for_grapheme`` test ``FcCharSetHasChar`` on it first and instantiate
   (``instantiate_pattern``, ``FT_New_Face``) only a candidate that passed,
   keeping the instance for the font's lifetime. fontconfig built that charset
   when it scanned the font, from FreeType's char index over every cmap.

Hypothesis:
   ``font.rs`` ``Coverage`` / ``FallbackEntry::covers`` -- the set is derived
   from the face's own ``cmap`` (the one subtable swash's ``Charmap`` reads),
   the first time a search asks any entry naming that file - the four style
   chains share one set per file; the set is kept, the face only if it won. The
   resident set is fcft's (winners only) and each candidate costs at most one
   open per session against fcft's none. The fontconfig crate
   exposes no charset read, and the non-fontconfig build has no pattern to read
   one from, so one cmap-derived set serves both builds and decides exactly as
   the open-face probe it replaced did (``coverage_agrees_with_the_charmap_for_every_chain_font``).
   Where fontconfig's charset and the face's ``cmap`` subtable disagree (a font
   with several subtables, or one fontconfig's own exclusions trim) the chosen
   font can differ from foot's; a fontconfig-charset pre-filter would be the
   parity route for the fontconfig build, at the cost of a direct dependency on
   the sys crate.

``subpixel-rendering``
----------------------

Glyphs are rasterised with grayscale antialiasing; foot can use LCD subpixel AA.

foot:
   ``terminal.c`` ``get_font_subpixel``; ``render.c`` ``render_cell`` ->
   ``fcft_rasterize_char_utf32(.., term->font_subpixel)`` -- when the background is
   opaque it picks an LCD subpixel mode from the output's ``wl_output.subpixel``
   (horizontal/vertical RGB/BGR), and fcft/FreeType then produce per-channel (RGB)
   coverage that pixman blends with subpixel antialiasing.

Hypothesis:
   ``font.rs`` ``rasterize_gid`` ``Format::Alpha``; ``render.rs`` renders an
   8-bit alpha (grayscale) coverage mask and blends a single alpha channel, so text is
   always grayscale-antialiased. Subpixel rendering needs a per-channel-coverage
   blitter, which the single-alpha CPU blitter does not have -- the same class of
   backend limitation as ``cell-width-unhinted`` (swash vs FreeType). In practice the
   two often coincide anyway: with no output subpixel hint foot uses
   ``FCFT_SUBPIXEL_DEFAULT``, which fontconfig commonly resolves to grayscale.

``font-attrs-unused``
---------------------

A font entry's fontconfig attributes beyond family / size / pixelsize / weight /
slant / style parse but have no effect; foot honours several of them.

foot:
   hands the whole pattern to fcft, so fontconfig attributes like ``dpi``,
   ``hinting`` / ``hintstyle``, ``antialias``, ``lcdfilter``, ``rgba``,
   ``embeddedbitmap``, ``fontfeatures`` / ``fontvariations``, ``width`` (and the
   valueless width constants, e.g. ``:condensed``) influence matching and
   FreeType rasterisation.

Hypothesis:
   ``args.rs`` ``parse_font_segment`` accepts the full key set (so a valid foot
   spec never errors here) but uses only the keys above; the swash rasterizer has
   no fontconfig render-option plumbing (the same backend gap as
   ``subpixel-rendering`` / ``cell-width-unhinted``).  Unknown keys error exactly
   as ``FcNameParse`` does.  Point sizes (``:size=``) follow the display DPI on
   X11: the backend reads the root window's ``Xft.dpi`` resource (falling back to
   the screen's millimeter size, as Xft does), so ``:size=14`` renders at the
   same physical size as an Xft client such as st.  An explicit ``:pixelsize=``
   is never scaled, a ``:dpi=`` attribute is still ignored, and Wayland keeps the
   96 dpi logical base (the compositor supplies the scale instead).  Two
   residuals of the same kind: foot's ``FcFontSort`` pattern carries the entry's
   size and dpi, which can influence ranking for bitmap fonts (Hypothesis sorts
   on family + weight/slant only); and Hypothesis's synthetic bold/oblique
   (``font.rs`` ``synthetic_style``) hardcodes fontconfig's stock 90-synthetic.conf
   rules, where foot reads whatever ``FC_EMBOLDEN`` / ``FC_MATRIX`` the user's
   actual fontconfig rules produce - a user who edits or disables
   90-synthetic.conf diverges.

Rendering / render threads
==========================

``gpu-renderer``
----------------

foot has no GPU path; its frame is pixman over a shared memory buffer. Hypothesis
keeps that renderer and adds an optional EGL + OpenGL ES one on X11. The GPU
context is created with ``khronos-egl`` (loaded at runtime) over the existing XCB
connection, and all GL calls go through ``glow``; no build or link dependency on
X11/Wayland GL is introduced. A failed context leaves the CPU renderer in place,
and ``HYPOTHESIS_GPU=0`` selects it explicitly.

Both renderers share the cell rules rather than reimplementing them: the row loop
paints through the ``RowPainter`` trait, whose CPU implementation is the original
``Surface`` and whose GPU implementation emits instanced quads. Solid fills,
decorations and the hollow cursor use the trait's shared geometry, so only the
primitive differs. The GPU path repaints the whole viewport each frame
(``render_full_to``) because there is no back buffer to reuse across a swap; the
per-cell browsing cost is small relative to presentation.

Glyph rasterizations carry a stable ``Glyph::id``. The GPU keeps one RGBA atlas
keyed by that id, so a cached glyph is uploaded once and reused across frames.
The atlas is shelf-packed; if it fills mid-frame the queued instances are drawn
first and the atlas restarts, which preserves paint order.

Deliberate limits: Wayland stays on the CPU renderer (``wayland-backend`` does
not expose its raw ``wl_display*``); kitty graphics are still composited by the
CPU path, and a frame with a visible placement uses that path wholesale. Both are
contained fallbacks, not separate renderers.

``glyph-cache-bounded``
-----------------------

The glyph caches hold a bounded number of entries and clear themselves wholesale on overflow.  fcft's
grow for the life of the font object and never evict an entry.

foot:
   ``fcft.c`` -- ``fcft_rasterize_char_utf32`` probes ``font->glyph_cache``, an open-addressing table
   ``glyph_cache_resize`` doubles at 75 percent load; ``grapheme_cache`` is the same scheme.  Entries are
   freed only by ``fcft_destroy``, which ``term_set_fonts`` (terminal.c) reaches when ``reload_fonts``
   builds new ``fcft_font`` objects for a new size or dpi.  So within one size the caches only grow.

Hypothesis:
   ``font.rs`` ``Font::glyph`` and ``Font::cluster_glyph`` clear their table when it is past its cap.  The
   cap is twice the grid's cell count (``Font::set_grid_cells``, which the window calls where it re-sizes
   its other per-grid buffers), floored at 4096 glyphs and 1024 clusters.

   Why diverge: the keys are content-controlled, so an unbounded table is a memory leak an adversarial
   stream drives -- the same reasoning capped the fallback chain's per-``char`` memo, which reached
   ~100 MB before it was bounded.  fcft can keep everything because it hands out bare pointers; Hypothesis
   hands out refcounted entries, so a clear cannot invalidate what a frame in flight is painting from.

   Why the grid: a clear costs re-rasterizing whatever the screen still shows.  A fixed 4096 is a ninth
   of the 384x93 grid a 3840x2139 window gives at 16 px; in my tests 128 keys past it cost 47 ms a pass
   against 90 us once the grid sized the cap.

   Why twice it: a screen is the largest working set there can be, so a cap of one screen leaves a new
   code point nowhere to land without evicting the screen.  8000 keys with 50 new a pass cost 105 ms a
   pass at a cap of 8000 and 6.6 ms at 16000.  The cap is a ceiling, not an allocation, so the second
   screen costs nothing until content needs it.

   Filled, that is some 16 MB of 16 px CJK bitmaps -- half the frame buffer that grid needs -- and the
   per-thread views are capped alongside it (``glyph-cache-per-thread``).

``glyph-cache-per-thread``
--------------------------

Each render thread keeps the glyph-cache entries it has resolved, and takes the
font's lock only for a key it has not seen; foot's threads take it once per
painted cell.

foot:
   fcft's ``fcft_rasterize_char_utf32`` read-locks the font
   (``glyph_cache_lock``) around the cache probe; ``render.c`` ``render_cell`` calls it for every painted cell (and
   ``fcft_rasterize_grapheme_utf32``, locking the same way, for a composed one).
   Entries live until ``fcft_destroy``, which is what lets the returned pointer
   outlive the lock.

Hypothesis:
   ``font.rs`` ``GlyphView`` -- one per render thread and one for the calling
   thread, which paints rows too (``render-workers-wake-per-row``).  A hit reaches
   no shared state; a miss goes to ``Font::glyph``, which is fcft's structure
   ported (read lock to probe, mutex to rasterize, re-probe after it).

   A view holds the shared cache's own refcounted entries, so the glyph painted is
   the same object either way -- this changes retention, not contents.  ``Font``
   stamps each filling of its caches with a generation (``cache_generation``) and a
   view drops what it holds when that moves, so nothing survives a zoom or scale change.

   The retention it does change: the shared caches clear wholesale on overflow
   (``glyph-cache-bounded``), and a view holding an entry across that becomes its last
   owner, so another thread re-rasterizes that code point on its next miss.  Bounded --
   the views are capped at the shared caps, so a working set the font can hold is one a
   view can hold -- and smaller in practice than the per-thread bound suggests: a working
   set past the cap, walked by a thread per CPU, rasterized two to six times what a single
   thread walking it did rather than 64 times, because the threads move through the same
   keys and a key one rasterizes is one the rest hit.  Where in that range it lands depends
   on how far they drift apart as they walk, so it moves run to run.

   Why diverge: a read lock is still a write to the lock word, so foot pays one
   contended atomic per painted cell.  On a 64-core machine a 3840x2139 text
   repaint held at 3.10 ms from eight threads up, against 0.78 ms for the same
   frame blank; with the view, 1.08 ms.

``render-workers-wake-per-row``
-------------------------------

A frame wakes one worker per dirty row beyond the first, paints from the same
queue on the calling thread, and waits only for the workers that took a row.  foot
posts ``start`` to every worker on every frame, waits for a ``done`` from each,
and paints nothing itself.

foot:
   ``render.c`` ``grid_render`` -- with ``workers.count > 0`` it posts ``start``
   once per worker before the row loop, pushes each dirty row onto
   ``workers.queue`` plus one ``-1`` sentinel per worker, then waits on ``done`` once per worker.  Posts and waits
   are per worker, not per row.

Hypothesis:
   ``render/workers.rs`` ``Frame::finish`` wakes ``min(count, rows - 1)`` workers
   (foot's ``sem_post`` count being ``Queue::to_join``) and takes rows from the
   same queue on the calling thread.  A one-row frame wakes nobody; a full repaint
   has a painter per row up to the pool's size, the caller included.

   ``Frame::join`` then waits only for the workers that claimed a slot.  The queue
   is empty by then, so an unclaimed slot belongs to a worker that has not woken
   and has nothing to paint; it is taken back, and that worker parks when it
   arrives.  foot has nothing to take back -- its ``sem_wait(&done)`` runs once per
   worker because its ``sem_post(&start)`` did.

   Frames carrying a ``Workers::reclaim`` request are the exception both ways: they
   wake every worker whatever the row count, and wait every slot out.  The request
   is what they woke the pool for, and one left undelivered has the next frame
   waking the pool again.  That policy is Hypothesis's own -- each thread holds a glyph
   view and a damage buffer sized for a window that may be gone -- and foot has no
   counterpart for it.

   Which rows are painted, what each paints, the damage and the cell bookkeeping
   are unchanged.

   Why diverge: foot's fixed cost falls on the frames a terminal spends its life
   on.  On a 64-core machine a one-row frame cost 102 us against 53 us unthreaded,
   and a frame with nothing dirty 62 us against 0.2 us; both now cost what they
   cost unthreaded.  Taking the slots back is the rest: a two-row frame changing a
   handful of cells went 24 us to 2.5 us, against 0.7 us unthreaded.

``preapply-bookkeeping-on-the-main-thread``
-------------------------------------------

The pre-applied frame damage is split: a render thread copies the pixels, the main
thread records that the buffer now holds the last frame.  foot's worker does both.

foot:
   ``render.c`` ``render_worker_thread``, the ``-3`` case: the worker takes the
   buffer from ``workers.preapplied_damage.buf`` and composites ``last_buf`` onto
   it clipped to ``last_buf->dirty[0]``, then finishes
   the job itself (``buf->age = 0``, ``shm_unref(last_buf)``, ``shm_addref(buf)``,
   ``last_buf = buf``).  ``buf->dirty[0]`` is left describing the frame before.

Hypothesis:
   ``window.rs`` ``Preapply`` copies the pixels and nothing else; ``post_preapply``
   records the two buffers and ``collect_preapply`` applies the rest after
   ``Workers::wait_task`` (foot's ``render_wait_for_preapply_damage``).  A render
   thread has no pool in hand -- it is handed the two mappings alone -- so the half
   that touches the pool runs where the pool is.

   It holds those mappings through an ``Arc``, which is foot's ``shm_addref``: the
   pool may drop either buffer while the copy runs (a suspend frees every released
   buffer, a resize the wrong-sized ones), and the mapping outlives the
   ``PoolBuffer`` that was presenting it.

   Two smaller differences follow from Hypothesis's pool keeping only the target and the
   compositor-held buffers, where foot's shm chain holds more:

   - The pre-applied buffer's ``dirty`` is refreshed to the list it was brought up
     to.  It means "what changed to arrive at the frame this buffer holds", and
     both buffers now hold that frame; foot leaves it stale.
   - ``acquire_buffer`` breaks an age tie toward the last presented frame, which
     only the pre-apply can create.  Either buffer would compose correctly, but the
     loser is purged, and purging the last frame costs a full repaint.

   Not ported: foot's ``[tweak] preapply-damage`` (default on).  Hypothesis ports no
   part of foot's ``[tweak]`` section.

Rendering / frame composition
=============================

``render-skip-unchanged-cells``
-------------------------------

A dirty cell is left alone, neither painted nor damaged, when painting it would draw the pixels it
already shows.  foot paints and damages every dirty cell.

foot:
   ``render.c`` ``render_row`` calls ``render_cell`` for each cell of a dirty row, and ``render_cell``
   returns early for a ``clean`` cell only.  Writing a cell makes it dirty whatever it held (``term_print``,
   the erase functions), and the ``overflowing_glyphs`` pre-pass in ``grid_render`` dirties the neighbour
   of a freshly written cell too.

Hypothesis:
   ``render.rs`` ``PaintedCells`` keeps, for each screen cell, the cell it was last painted from -- its
   character and attributes -- with the columns it covered, and whether it drew the cursor, fell in the
   blink-off phase or took its underline from the row.
   ``paint_row`` leaves alone a dirty cell that matches its entry, blink phase included, when neither that
   paint nor this one is at the cursor or takes its underline from the row (``spare_cell``), marking it
   clean and ``confined`` as a paint would.

   ``PaintedCells`` compares the palette once a frame (``observe``) and drops every entry when a colour
   the cells resolve through has changed, so a spared cell's colours are its paint's; the cursor's
   colour reaches only the cursor cell, which is never left alone.  ``render`` tests each dirty row
   whole first, on the frame's thread (``PaintedRow::spare_whole``), and hands a row every dirty cell
   of which is spared to no render worker; the rest are spared cell by cell by a loop of their own
   ahead of the paint (``spare_run``), as the clean cells are passed over by one, the paint's body
   being too large to step through for a cell it leaves alone.

   What a cell shows also takes in what was drawn into it from the left.  A paint marks the columns it drew
   into right of its own (a wide cell's spacers, a bleed), a marked cell is never left alone, and a cell
   found to need painting drops the entry of the cell that drew there before the row's paint goes on to
   it, so a wide glyph drawn over a neighbour painted this frame (its spacer overwritten) is painted too.
   A cell whose glyph bled is never left alone: the column it bled into is dirtied with it
   (``dirty_overflow_neighbors``) and painted first, which would drop its entry anyway.  A dirty spacer is
   left alone when its dirty wide cell either paints over it or is itself left alone, still showing a
   paint that covered it (``spacer_covered``).

   The record follows the pixels, not the grid.  ``compose_frame`` moves it with the scroll replay and
   drops it on a full repaint (a flash frame and the one after it are full) and on a colour change short
   of one (the default background and the selection's colours force one).  A fully dirty row is kept in
   the age-1 copy when the paint would leave alone at least one of its cells for every two the copy
   brings into it (the last frame's damage on the row),
   where foot leaves every fully dirty row out (``reapply_old_damage``); the rest are left out and
   repainted whole.  ``compose_frame`` finds them by a scan of the record (``PaintedCells::settle_rows``)
   that spares that many cells of each row itself, from the right, and the paint passes over them as it
   does any clean cell.  Keeping a row for any one cell left alone had a full-screen rewrite
   whose only repeats were a trailing blank copy the last frame's damage only to paint over it; asking
   for a cell left alone per cell copied would keep a row out for good once a frame repainted it whole,
   each frame's damage leaving it out of the next one's copy.

   ``kept_painted_record_paints_as_a_fresh_one`` composes every frame twice, keeping the record and
   starting each frame without one, and compares the pixels -- including a wide character whose spacer
   was overwritten, where an incremental frame and a full render part ways by design, so
   ``incremental_frames_match_full_render`` cannot check it.

   Why diverge: a program that erases and rewrites its output makes every cell of it dirty.  CLIs built on
   Ink (Claude Code among them) redraw their whole UI that way on each spinner tick, as does a ``clear``
   loop or a TUI that repaints without diffing.  The benchmark's ``rewrite`` workload rewrites half the
   screen a frame that way; in my tests a 200x50 frame went from 816 to 42 us single-threaded and from 162
   to 71 us with 128 render threads, and a 202x48 one at 2x from 4485 to 49 and from 485 to 60.  The damage
   fell from half the surface to a few cells, which is also what the compositor uploads.  Where nothing
   repeats, the record costs 1 to 5 percent of the instructions a frame; a ``sparse`` frame runs 2 to 9
   percent fewer.  Sparing the rows whole and the cells in a loop of their own then took the 200x50 frame
   to 18 us single-threaded and 18 us with 128 render threads, and the 202x48 one at 2x to 26 and 19;
   where nothing repeats that is within a percent of the first version, a ``sparse`` frame 1 to 2
   percent more for the whole-row test walking to a typed row's first dirty cell.

   foot promotes a frame that dirties every cell to a full repaint (``full_repaint_needed``), copying
   nothing and repainting everything; Hypothesis promotes it only when every row is left out of the copy, as a
   program rewriting the whole screen dirties every cell.  A frame that scrolled leaves no row out, as
   foot's does, since the record cannot be read before the scroll replay moves it -- unless it dirtied
   every cell: then its scroll damage is dropped, as foot's ``force_full_repaint`` drops it, whatever
   the target holds, and the frame is reconciled as one that did not scroll.  The age-1 copy reconciles
   it strictly: a row is kept only for a cell left alone per cell copied, and a row the copy brings every
   cell into is tested whole, left to right (``PaintedRow::spare_whole``), so a line written anew costs a
   cell or two.  An Ink UI taller than the screen does that each frame,
   erasing the screen and writing its output again, which scrolls by what does not fit to show what the
   screen showed; replaying that scroll would move the record off the cells it matches.  The
   benchmark's ``ink-overflow`` workload does it; in my tests, with two buffers, that was 89 to 98
   percent faster than the full repaint single-threaded and 22 to 76 percent with 16 render threads,
   and with one buffer, reused in place, 97 to 99 percent and 80 to 98 percent.  A ``cat`` of pages
   (``scroll-page``) reused in place was 14 to 27 percent faster, the replay's move no longer made.
   Under the looser rule, ``cat`` output kept rows in the copy on the blank ends of its lines, and was
   about twice as slow with 16 render threads.  Settled right to left as the rest, a ``cat`` line walked
   its blank end to find it was not kept, about a percent of the full repaint's instructions, and the
   scan at first gave up at the first row not kept, leaving the rest out untested; but a row left out is
   painted whole, so the copy brings every cell of it into the next frame, and a UI with a changing line
   above static ones (Claude Code's spinner over its input box, the benchmark's ``ink-footer``) repainted
   every row below that line whole, for good.  Tested whole, a ``cat`` line costs a cell or two: in my
   tests ``scroll-page`` ran the instructions giving up did, and ``ink-footer`` 24 to 63 percent fewer, as
   much faster single-threaded and up to 28 percent faster with 16 render threads.

   The cost is a program writing the screen again where the scroll moved it, whose cells the replayed
   record would have matched: the benchmark's ``scroll-redraw``, reused in place, was 3 to 11 times
   slower single-threaded, and no slower with 16 render threads.  No program found does this.
   Testing which alignment the dirty cells match before replaying the scroll would serve both, at the
   cost of a second comparison path; not done.

Windowing / window
==================

``viewport-grid-sized-buffer``
------------------------------

On the fractional-scale (viewport) path the grid is derived from the configured
size and the buffer is then sized to hold it; foot derives the grid from the
buffer.

foot:
   ``render.c`` ``render_resize`` -- the device ``width``/``height`` are primary
   (snapped to a scale round-trip, ``roundf(scale * roundf(width / scale))``, when
   resizing by cells) and ``new_cols``/``new_rows`` are divided out of them, so the
   grid fits the buffer by construction.  ``wayland.c``
   ``surface_scale_explicit_width_height`` then sets the viewport destination to
   ``roundf(width / scale)``, and ``BUG()``\ s if that does not round back.

Hypothesis:
   ``window.rs`` ``compute_layout`` -- ``cols``/``rows`` come from the *configured*
   device size, not from the re-quantised buffer, so that a configure carrying our
   own destination back cannot walk the grid a cell smaller each time.  The
   destination is then chosen by ``dest_covering`` as the smallest logical extent
   whose ``round(dest * scale)`` still covers ``rows * cell_h`` -- the plain
   nearest-rounding ratio can land a pixel *under* the grid (at 1.75x with 30px
   cells, 510 -> 291 -> 509).  ``buf == round(dest * scale)`` still holds exactly,
   so the compositor resamples nothing, and the present path can assert that its
   copies and scroll memmoves stay inside the buffer.

``toplevel-suspended-free-buffers``
-----------------------------------

A hidden window (``xdg_toplevel`` ``suspended``, xdg-shell v6+) releases its
pixel buffers and pauses presenting.

foot:
   ``wayland.c`` ``xdg_surface_configure`` uses the state for one thing
   only -- the DECSET 2033 visibility report -- and keeps rendering and
   presenting a suspended window exactly as a visible one.

Hypothesis:
   ``window.rs`` ``set_suspended`` -- sends the same visibility report,
   and additionally quiesces the render side: the released pool buffers are
   dropped (munmapped), presenting is gated off, and the text blink timer is
   disarmed (the cursor blink runs on, foot's ``term_cursor_blink_update``
   alone arming and disarming it).  A hidden surface receives no frame
   callbacks and its frames are discarded, so re-presenting on every dirty
   tick would hold ``width*height*4`` bytes per pooled buffer (typically 2-3
   buffers) for nothing; releasing them while hidden is independently correct.
   The compositor may hold the *attached* buffer until resume (workspace
   previews), so one mapping can legitimately survive suspension.  On the resume
   edge the next present repaints in full.  The terminal grid and the child are
   untouched; only the render side quiesces.

``drag-end-forced-resize``
--------------------------

The configure that ends a drag-resize is not forced through the resize path when
nothing about it changed.

foot:
   ``wayland.c`` ``xdg_surface_configure`` -- ``if (was_resizing &&
   !win->is_resizing) opts |= RESIZE_FORCE`` -- pushes the configure that drops
   the ``Resizing`` state past ``render_resize``'s early-out, whatever it
   carries.  Its own comment marks the call as undecided ("TODO: decide if we
   should do the last 'forced' call") and gives two reasons for it: the client
   gets its final size without waiting on the ``TIOCSWINSZ`` timer, and content
   centring, disabled during the drag, is put back.

Hypothesis:
   ``window.rs`` ``relayout`` settles on ``changed ||
   term.resizing_interactively()``: a real resize, or a stashed grid to give
   back.  Both of foot's reasons are covered on those terms -- the settle sends
   the size and restores the stash, and ``grid_margins`` re-centres on every
   layout, the margin move alone enough for the repaint (``moved``).  What the
   forced pass adds beyond them is a ``TIOCSWINSZ`` of the size the child
   already holds, which the kernel ignores, and a mode 2048 in-band notification
   repeating the last one.  Both are noise: ``CSI 48 t`` is defined as a report
   of a *change*.  A drag that never moved the grid, or one the settle timer
   already applied, ends silently here.

``x11-backend``
----------------

A second windowing backend renders the same terminal core on X11.

foot:
   has no X11 backend (Wayland only).

Hypothesis:
   ``x11.rs`` -- a core X11 window over an XCB connection, driven by its own
   event loop.  Frames go through MIT-SHM ``shm_put_image`` with damage
   rectangles (plain ``put_image`` when the extension is missing, or when
   ``HYPOTHESIS_X11_NO_SHM=1``); the X server's keymap is compiled through
   ``libxkbcommon-x11`` so the layout matches ``setxkbmap`` rather than a guessed
   evdev map; ICCCM/EWMH properties (``WM_HINTS``, ``WM_PROTOCOLS``,
   ``WM_CLASS``/``_NET_WM_NAME``, size increments, window state) and core X
   selections (``CLIPBOARD``/``PRIMARY`` plus OSC 52) stand in for xdg-shell and
   ``wl_data_device``.

   Deliberately not implemented on this backend, all optional protocol surface:
   drag-and-drop, cursor shapes (OSC 22 is ignored; the pointer stays the text
   XC_xterm glyph), interactive OSC 99 activation/close reporting (the query
   still answers with an empty live list), and incremental (``INCR``) clipboard
   transfers, which are skipped rather than mis-parsed.  The renderer keeps one
   persistent framebuffer and uploads damage rectangles; it does not reuse
   pooled buffers the way the Wayland path does, so a frame can copy a rectangle
   the previous frame's text-sparing pass would have avoided.

   The segment is overwritten only after a round trip confirms the server has
   consumed the previous ``shm_put_image`` -- X11's asynchronous reads otherwise
   let a later frame tear into an earlier one still being copied out.

Unimplemented foot features (intentional)
=========================================

Whole foot features Hypothesis deliberately does **not** port (as opposed to porting
with a behavioural difference).  Recorded here so a future reader does not treat
the gap as an accidental omission.

``kitty-keyboard-missing``
--------------------------

The Kitty keyboard protocol (progressive enhancement) is intentionally not ported.

foot:
   ``input.c`` ``key_press_release`` dispatches each press to
   ``kitty_kbd_protocol`` when the grid's ``kitty_kbd.flags`` are non-zero, else to
   ``legacy_kbd_protocol``.  The flags are driven from ``csi.c`` ``csi_dispatch``:
   ``CSI = u`` (set), ``CSI > u`` (push), ``CSI < u`` (pop) and ``CSI ? u`` (query
   the active flags), backed by a per-grid flag stack.

Hypothesis:
   ``input.rs`` ``key`` / ``terminal/csi.rs`` ``csi_dispatch`` -- only the
   legacy/xterm path exists.  There is no ``kitty_kbd`` state, no parallel key
   encoder, and the CSI dispatcher has no ``<`` private branch nor any ``u`` final
   under ``=``/``>``/``?``, so the enable/push/pop/query escapes are silently
   ignored.

Hypothesis implements the legacy ``modifyOtherKeys``/CSI-27 protocol (see
``ctrl-digit-csi27`` / ``ctrl-punct-csi27`` / ``return-mods-csi27``), which gives
most applications the key disambiguation they need.  The Kitty protocol is a
large, self-contained feature (a per-grid flag stack plus a second key-encoding
path); rather than half-implement it, Hypothesis leaves it out.  Consequence: an
application that requests it (``CSI > 1 u``) never has it enabled, so Hypothesis keeps
emitting legacy bytes -- graceful degradation, not breakage -- and the ``CSI ? u``
query goes unanswered, so feature-probing applications fall back to legacy.
Programs that depend on Kitty-only distinctions (unambiguous Escape, key-release
events, ``Ctrl+I`` vs ``Tab``, ...) will not receive them.  The protocol is
optional and explicitly negotiated (kitty's keyboard-protocol spec), so
non-support is a conformant terminal state.

``kitty-graphics-partial``
--------------------------

The Kitty graphics protocol *is* implemented (``src/terminal/kitty_gfx.rs``),
ported from the user's ``suckless-st`` fork (``kittygfx.c``), with two of its
parts deliberately left out, each for a stated reason.

Unicode placeholders (``U=1``)
   Implemented differently from the fork. The fork records a placement per
   cell: an ``ATTR_IMAGE`` glyph attribute plus a packed ``img`` word in every
   ``U+10EEEE`` cell, which the line redraw then composites. Hypothesis's
   ``Cell`` holds only ``wc`` and ``attrs``, so instead ``Gfx`` keeps the
   virtual placements separately and ``Gfx::draw`` scans the visible grid for
   ``U+10EEEE`` cells each frame, reconstructing the per-cell image coordinates
   from the composed cluster's diacritics with kitty's run-inference rules. No
   cell is widened and no side table has to be maintained across scroll, erase,
   resize and alt-screen switches: the image is tied to the text it sits on and
   follows it for free. The renderer suppresses the font's ``.notdef`` glyph in
   those cells so a transparent image shows the cell background, not a tofu box.
   Placeholders are removed only by the protocol's image-targeted deletes
   (``d=i``/``I``/``n``/``N`` and the id range of ``r``/``R``).

``o=z`` compression (``i=32``)
   Raw ``f=24``/``f=32`` payloads are taken uncompressed. The fork inflates with
   zlib; Hypothesis would need an inflate dependency for a path kitty clients only use
   opportunistically. ``a=q,i=32`` therefore answers ``ENOTSUP`` so a client
   falls back to an uncompressed upload instead of sending data no decoder takes.

Shared-memory transmission (``t=s``, ``i=33``)
   A POSIX shm object cannot be mapped from the slave's namespace reliably across
   sandboxes and containers, and the direct path already covers the traffic.
   ``a=q,i=33`` answers ``ENOTSUP`` for the same reason as ``i=32``.

Scrolling images out of view is handled by moving placements with the scroll and
dropping those that leave the screen; there is no scrollback for a placement to
scroll *into* (``doc/features.rst``).

The rest of the protocol follows kitty's specification where the fork's code
did not, in particular:

- PNG ``f=100`` uploads keep the decoded colour type, so a greyscale or
  palette source is not mistaken for RGBA.
- An image number (``I``) is resolved across the whole store, newest image
  first, including after the ones numbered earlier were deleted.
- ``p=0`` place-only uploads still create a placement for every requested
  multiplicity; chunk continuations reply once, under the originating chunk's
  identity.
- ``o``/``S``/``O``/``U`` (compression, size, offset, placeholder) are parsed.
  An unsupported compression/offset/size value answers ``ENOTSUP`` instead of
  being silently ignored; ``U=1`` creates a virtual placement. ``I``+``i`` in one
  command is ``EINVAL``.
- Deletes apply across both screens as the spec's ``d`` values describe,
  ``t=t`` removes the temp file, an unreadable ``t=f`` answers ``EBADF``, and a
  path is refused if it names a device or FIFO.
- The cursor advances by the requested ``c``/``r`` (not by the image's natural
  size), placements draw in ``(z, image id)`` z-order, and no reply is sent for
  commands that do not ask for one.

``bell-command-missing``
------------------------

Running a configured command on ``BEL`` is intentionally not ported.

foot:
   ``terminal.c`` ``term_bell``'s last action spawns ``bell.command`` through
   ``spawn.c`` ``spawn`` when the option is set and either the window is
   unfocused or ``bell.command-focused`` is on.  The child gets its own session,
   a cleared signal mask, ``SIG_DFL`` for SIGHUP/SIGPIPE and ``/dev/null`` on
   stdin, and is handed to foot's reaper.

Hypothesis:
   the other four actions all happen, ``term_bell`` being split in two across
   the layers that own them: ``Terminal::bell`` raises the notification and the
   flash as the ``BEL`` is parsed, and ``window.rs`` ``State::ring_bell`` does
   the urgency hint and the system bell, once per bell counted.  There it stops
   -- there is no ``bell.command`` equivalent and no way to configure one.

The other four bell actions are wiring: they hand an existing object to the
compositor or to ``notify-send``.  This one is different in kind -- it is a
general "run an arbitrary program" facility, which Hypothesis otherwise has only for
the shell it was started to host.  It brings a signal-safe ``pre_exec`` and a
child to keep track of, for a feature that
is off by default in foot and that a user can get from the shell side anyway --
a ``PROMPT_COMMAND`` or a shell trap can react to a bell without the terminal
spawning anything.  Consequence: ``bell.command`` and ``bell.command-focused``
in a ``foot.ini`` have no Hypothesis counterpart and are silently absent rather than
rejected, since Hypothesis reads no ``foot.ini``.

``bell-urgent-no-red-margins``
------------------------------

The red-margin fallback for the BEL urgency hint is intentionally not ported.

foot:
   ``terminal.c`` ``term_bell`` raises urgency through
   ``wayl_win_set_urgent`` (xdg-activation) when ``bell.urgent`` is set and the
   window is unfocused.  Should that call fail -- the compositor does not
   advertise ``xdg_activation_v1`` -- it sets ``term->render.urgency`` and calls
   ``term_damage_margins``, and ``render.c`` ``render_margin`` then paints the four
   margin slivers in palette red (``render_urgency``) until
   ``term_kbd_focus_in`` clears the flag.

Hypothesis:
   ``window.rs`` ``State::ring_bell`` calls ``set_urgent`` under the same gate
   and ignores its result: where the compositor cannot be asked, the hint is
   simply lost.

The fallback exists because xdg-activation was new when foot added it; it is
now widely implemented (wlroots, KDE, mutter), so the path is rarely reached.
Porting it is not cheap.  foot repaints its margins every frame through
``render_margin``, whereas Hypothesis's ``render_margin`` (``window.rs``) paints the
four bands once per *full* repaint and cells are painted over the rest, so the
red slivers would need the colour switch in that fill plus a new force-full
trigger on both the set and the clear edge -- more work than the bell actions
themselves, for a path that only runs on a compositor lacking a protocol from
2020.  Consequence: on such a compositor a bell while unfocused is
silent where foot would tint the window border.  Noting it as a potential
improvement; if it is ever wanted, ``window.rs`` ``render_margin`` already
paints the bands and only the border geometry (foot takes
``min(left, right, top, bottom)``) and the repaint trigger are missing.

``box-drawing-rasterizer``
--------------------------

Box-drawing, block, braille and "Symbols for Legacy Computing" glyphs are drawn
cell-exact by Hypothesis from a port of foot's rasterizer, with the pixman primitives
it draws through written out.

foot:
   ``render.c`` ``render_cell`` takes U+2500..259F, U+2800..28FF, U+1CD00..1CDE5 and U+1FB00..1FB9B
   from ``term->custom_glyphs`` ahead of the font, each built on first use by ``box-drawing.c``
   ``box_drawing``: a pixman image the size of the cell, ``a1`` for a font rendered without
   antialiasing and ``a8`` otherwise, drawn with box fills, trapezoids for the diagonals, composited
   triangles for the wedges and a supersampled circle for the arcs.  ``box-drawings-uses-font-glyphs``
   (default off) takes the font's glyphs instead.  A LIGHT line is ``tweak.box-drawing-base-thickness``
   points, converted at the DPI the font is sized by (96 and the output's scale when it is not) and
   multiplied by the cell's diagonal; the shades are solid or checkered by
   ``tweak.box-drawing-solid-shades``.  The glyphs are freed with the fonts (``term_set_fonts``).

Hypothesis:
   ``box_drawing/glyphs.rs`` ``glyph`` is the same drawing, into 8-bit coverage always, Hypothesis antialiasing
   every glyph: the ``a1`` paths set full-coverage pixels, which is what their 1-bit image composites
   to.  The trapezoids and triangles are rasterized by sampling the grid pixman samples an 8-bit mask's
   edges on, 15 rows of 17 points a pixel, so a pixel on an edge can sit a level off pixman's.  The
   font keeps the glyphs (``Font::custom_glyph``), rebuilt when its size changes; the two tweaks are
   compile-time defaults (``config/user.rs``).  ``box-drawings-uses-font-glyphs`` is the ``box-drawing``
   Cargo feature rather than a default of its own, the one switch for a choice both make at build time:
   on by default, and a build without it takes every glyph from the font.

   Beyond looking as foot does, this is what keeps a row of them cheap: a font's own ``U+2500`` runs
   past its cell in most monospace fonts at most sizes, and a paint that bleeds into its neighbour is
   never left alone by the painted-cell record (``render-skip-unchanged-cells``), so a full-width rule
   was repainted whole each time its row was written again - the borders of Claude Code's input box,
   on every spinner tick.

``osc7-cwd``
------------

OSC 7 (report the shell's working directory) is intentionally not tracked.

foot:
   ``osc.c`` ``osc_set_pwd`` parses the ``file://host/path`` URI and stores
   ``term->cwd``, which is the working directory it spawns in -- the shell at
   startup (``terminal.c`` ``term_init``) and a new instance for the
   ``spawn-terminal`` binding (``term_spawn_new``).

Hypothesis:
   ``osc.rs`` has no OSC 7 arm and no ``cwd`` field, so the escape is
   accepted-and-ignored. Hypothesis has no spawn-in-directory action, and it inherits
   its own working directory, so a stored cwd would have no consumer; rather than
   carry dead state it does not track it. (If such a feature is added later, OSC 7
   should be ported alongside it.)

``osc133-shell-integration``
----------------------------

OSC 133 (FinalTerm / shell-integration prompt and command marks) is intentionally
not recorded.

foot:
   ``osc.c`` case 133 stores per-row ``shell_integration``
   ``{prompt_marker, cmd_start, cmd_end}`` from FTCS A/B/C/D, used for jump-to-
   previous-prompt and semantic command-output selection.

Hypothesis:
   ``osc.rs`` has no OSC 133 arm and no per-row shell-integration state,
   so the marks are accepted-and-ignored. The features they drive need scrollback
   (jump-to-prompt) or a semantic-selection command, neither of which Hypothesis has, so
   the marks would have no consumer. (Port alongside such a feature if it is added.)

``osc11-alpha``
---------------

Background transparency (OSC 11 / 111 alpha, and a configured alpha) is not
supported -- the window is always opaque.

foot:
   ``osc.c`` ``osc_dispatch`` case 11/111; ``parse_rgb`` /
   ``parse_legacy_color`` extract the alpha; ``wayl_win_alpha_changed`` -- an
   ``rgba:`` or ``[pct]#`` background spec -- and the ``alpha`` config -- make the
   window translucent, with per-cell ``alpha-mode`` control.

Hypothesis:
   ``osc.rs`` ``parse_color``; ``render.rs`` -- the colour parsers read and
   then DISCARD any alpha, and the shm buffer is always written opaque (alpha 0xff).
   Hypothesis has no transparency support at all (no config alpha, no ``alpha-mode``), so
   OSC 11/111 alpha has nothing to act on.  The RGB part is applied as normal; only
   the translucency is dropped.

``cli-command-requires-dashdash``
---------------------------------

The shell command is taken only after ``--``; a bare positional and ``-e`` are
rejected, where foot accepts both.

foot:
   ``main.c`` getopt loop uses ``getopt_long(argc, argv, "+...")`` -- the
   leading ``+`` stops option parsing at the first non-option, so a bare ``foot vim``
   runs ``vim``; and ``-e`` is accepted-and-ignored (``case 'e': break;``) for xterm
   compatibility, so ``foot -e vim`` also works.

Hypothesis:
   ``args.rs`` ``parser_new`` -- ``--`` is the only way to introduce a command; any
   other bare positional (including ``-e``) is an unknown argument.
   Deliberate: a typo'd option is never silently run as a program -- a small
   foot-gun / security guard -- at the cost of the universal ``terminal [-e] cmd``
   idiom (a wrapper or alias that appends ``--`` restores it). Hypothesis exposes a
   per-window subset of foot's launch options -- ``-T -a -W -f -D -t -L -H`` under
   foot's own names, the window size and startup state under Hypothesis's
   (``cli-compat-option-names``), plus ``--foreground`` / ``--background``. The
   rest of foot's getopt surface -- config-file plumbing (``-c`` / ``-C`` /
   ``-o``), the server/client split (``-s``), logging -- stays out of scope.

``cli-compat-option-names``
---------------------------

Several foot option names are not accepted; Hypothesis has its own for the same
thing.

foot:
   ``main.c`` / ``client.c`` -- ``--class`` (an alias for ``--app-id``), ``-w`` /
   ``--window-size-pixels``, and the ``-m`` / ``--maximized`` + ``-F`` /
   ``--fullscreen`` pair.

Hypothesis:
   ``args.rs`` ``parser_new`` -- use ``-a`` / ``--app-id``, ``-g`` / ``--geometry``
   (xterm's geometry letter; ``WxH`` only, no ``+X+Y``), and
   ``--window-state=normal|maximize|fullscreen``, which makes the states mutually
   exclusive. The functionality is supported; no attempt is made to match historic
   naming, here or for xterm's ``-e`` (``cli-command-requires-dashdash``).

``cursor-shape-no-xcursor-fallback``
------------------------------------

The mouse pointer is set only via ``wp_cursor_shape_v1``; foot also has a
client-side XCURSOR fallback and can hide the pointer.

foot:
   ``wayland.c`` seat ``get_pointer``; ``render.c`` ``render_xcursor_update`` /
   ``render_xcursor_set`` -- uses
   ``wp_cursor_shape_v1`` when present, and otherwise loads an XCURSOR theme
   (``wl_cursor_theme_load``, ``XCURSOR_THEME`` / ``XCURSOR_SIZE``) and drives a
   client-side cursor surface via ``wl_pointer.set_cursor``, re-driven by a frame
   callback.  It can also hide the pointer (``CURSOR_SHAPE_HIDDEN``).  The fallback
   is per *name*, not per protocol: it is taken whenever
   ``cursor_string_to_server_shape`` returns 0 for the OSC-22 name at the bound
   version, so a name outside the table or newer than the compositor's version
   (``dnd-ask`` / ``all-resize``, v2) reaches the theme even with a shape device.

Hypothesis:
   ``window.rs`` ``apply_pointer_shape`` sets the pointer only through
   ``wp_cursor_shape_v1``; with no such manager it leaves the pointer alone, and it
   has no ``Hidden`` shape.  A client-side cursor needs a
   ``libwayland-cursor``-style theme loader plus a cursor surface, a self-contained
   feature; rather than half-implement it Hypothesis relies on the protocol every modern
   compositor advertises.  A name it cannot
   express falls to the grid I-beam / arrow, which with a v2 compositor leaves only
   names no Hypothesis-supported request produces.  foot's one pointer-hide trigger
   (``mouse.hide_when_typing``) defaults off, so the default matches too.

Cosmetic / fidelity (accepted)
==============================

Differences found by the port-fidelity audit that do **not** affect output. Each
was reviewed and deliberately accepted (or kept as a cleaner encoding); recorded
here so a future reader does not "fix" a non-bug.

``cosmetic-accepted``
---------------------

The remaining audit items affect no output and are accepted as-is:

- **``ScrollDamage.lines`` is ``i32``** (foot's ``uint16_t``): the coalescer caps
  at ``u16::MAX`` and any count >= the region height is a full scroll-out.
- **The dirty-marking pre-passes all run before the reconcile scan** (``window.rs``
  ``compose_frame`` step 1); foot dirties only the cursor at the top of
  ``grid_render`` and runs ``selection_dirty_cells`` and the ``overflowing_glyphs``
  pre-pass after ``reapply_old_damage``.  Hypothesis's scan therefore sees more dirty
  cells, which can only copy *less*: a row counts as full only when every cell of
  it is dirty, and ``render`` repaints every cell of the rows the copy declines
  (``render-skip-unchanged-cells`` keeps the others in it), so declining to copy
  into them is always safe -- as is the whole-viewport promotion the same
  reasoning covers.
- **The scroll block's damage is recorded once, at content width** (``window.rs``
  ``compose_frame``); foot records it twice -- content width to
  ``wl_surface_damage_buffer``, full ``buf->width`` into ``buf->dirty[0]``, its
  memmove moving whole strides.  Hypothesis's one list feeds both, so an age-1 reconcile
  skips the margin slivers of the moved rows: uniform background, painted only by a
  full repaint's whole-buffer clear, and the first present is always full.  foot
  marks that union removable anyway.
- **Layout cosmetics**: ``base64`` is one ``encode``/``decode`` pair vs foot's
  ``encode``/``encode_final``; precompose field order and ``Attributes`` bit
  positions are mirrored.
- **Hypothesis extras with no foot analog**: the Shift+KP_Insert primary-paste bind, the
  Ctrl+_ font-decrease bind, and ``selection_clip_to_screen`` after a resize.
- **Styled-override face resolution** (``font.rs`` ``apply_face_overrides``): a
  configured ``font-bold`` / ``font-italic`` / ``font-bold-italic`` runs the 4-slot
  ``resolve_sources`` and keeps the first, where foot resolves the one name once.
  Identical face; a few extra ``FcFontMatch`` calls at startup.

Documented Fixes
****************

The inverse of the divergences above: places where **foot's own logic looks like a bug or error**.

Severity scale:

- Critical: memory-unsafe or data-losing.
- High: a whole feature silently misbehaves for normal input.
- Medium: wrong output in a reachable but narrower case.
- Low: malformed/pathological input only.

High
====

``dotted-underline-zero-thickness-divide``
------------------------------------------

A configured ``underline-thickness`` that resolves to 0 px divides by zero in the
dotted underline.

foot:
   ``render.c`` ``draw_styled_underline``, the ``UNDERLINE_DOTTED`` arm --
   ``int per_cell = (term->cell_width / thickness) / 2;``.  ``thickness`` is
   ``conf->underline_thickness`` when set, straight from
   ``term_pt_or_px_as_pixels`` (a bare ``roundf``), and ``config.c``
   ``value_to_pt_or_px`` checks a value's form, never its range.  Both guards sit
   *after* the divide: ``if (per_cell == 0) per_cell = 1;``, then
   ``xassert(per_cell >= 1)``.

WHAT'S WRONG:
   integer division by zero traps (SIGFPE) on x86-64, so the terminal dies the
   first time a dotted underline is painted -- whenever an application emits
   ``SGR 4:4``.  ``underline-thickness=0`` is the obvious way to try to switch
   underlines off, as is any positive value small enough to round to 0 (the
   threshold moves with the scale, or the DPI on the ``font_is_sized_by_dpi``
   path).  A negative one leaves ``per_cell`` negative for
   ``int spacing[per_cell]``, a VLA of negative length.  Neither guard can help: both run
   after the divide, and ``xassert`` is ``BUG()``, which is ``UNREACHABLE()`` under
   ``NDEBUG`` -- so in release the negative case is an optimiser promise that
   ``per_cell >= 1``, not a check.  Every other style is silently wrong rather than
   fatal: single, double and dashed fill a zero-height rectangle, and curly's
   ``bot = top + thickness * 3`` collapses onto ``top``.  So
   ``underline-thickness=0`` means "no underline" for every style but dotted, where
   it means "crash".

Hypothesis:
   ``font.rs`` ``face_decorations`` floors the resolved override at one pixel
   (``pt_to_px(pt, scale).max(1)``), the same floor fcft applies to the font's own
   metric (``underline_strikeout_metrics``: ``round(max(1., thickness))``), so
   configured and font-derived thicknesses obey one rule.
   ``Surface::draw_underline`` asserts it
   (``debug_assert!(decor.underline_thickness >= 1)``), and ``draw_dots``'
   ``(cell_width / t) / 2`` cannot divide by zero.  foot's ``per_cell`` floor is
   carried too, and is load-bearing rather than defensive: the leftover spread is
   ``remaining / per_cell`` where foot walks a scratch array.

   The cost: ``underline-thickness=0`` draws a 1px line here where foot draws
   nothing, and foot has no other way to suppress underlines -- so the floor takes
   away a way (an accidental one, that crashes on dotted) to turn them off.
   Restoring it means a separate option meaning "invisible", not a thickness that
   divides.

Medium
======

``paste-hold-until-all-receives-done``
--------------------------------------

With two selection receives in flight at once, foot lifts the paste
hold-back when the *first* completes; Hypothesis waits for the last.

foot:
   ``selection.c`` ``receive_offer_done`` writes the closer, clears
   ``is_sending_paste_data`` and arms ``EPOLLOUT`` to flush the held
   ``ptmx_buffers`` - per receive, with no count of receives in flight. Two
   can overlap: ``enter`` rejects a drag-and-drop offer only while the flag is
   already set, so an offer accepted while idle, a keyboard paste
   (``selection_from_clipboard`` sets the flag) and then the ``drop`` (which
   does not re-check it) leave both receives streaming.

WHAT'S WRONG:
   When the keyboard paste completes, the held bytes are released and every
   later keystroke or reply goes to the slave directly, interleaving with the
   chunks of the drop that is still streaming - the exact mixing the flag
   exists to prevent (foot issue #101), now for the second receive. The two
   pastes' own chunks interleave in both programs (two streams into one
   slave); the defect is that non-paste bytes can land inside one.

Hypothesis:
   ``window.rs`` ``drain_offer_reads`` calls ``PtyOut::end_paste`` only once
   ``pending_reads`` is empty, so the hold-back covers the last receive too.
   ``dnd_drop`` matches foot in not re-checking the flag, which is why the
   receive list stays a vector rather than a single slot.

``osc52-reply-terminator``
--------------------------

OSC 52 query terminator (BEL vs ST) resolved asynchronously.

foot:
   ``osc.c`` ``from_clipboard_done``::

       if (term->vt.osc.bel)
           term_paste_data_to_slave(term, "\a", 1);
       else
           term_paste_data_to_slave(term, "\033\\", 2);

WHAT'S WRONG:
   an OSC 52 *query* (``OSC 52;c;? ST``) reads the clipboard
   **asynchronously** -- ``osc_from_clipboard`` -> ``text_from_clipboard`` ->
   ``begin_receive_clipboard`` registers the pipe read-fd with ``fdm_add``
   (``selection.c``), so ``from_clipboard_done`` runs in a *later* event-loop
   iteration. It frames the reply by reading ``term->vt.osc.bel`` -- but
   ``action_osc_end`` (``vt.c``: ``vt->osc.bel = c == '\a'``) overwrites that field
   on **every** OSC. If the application emits any other OSC (a title set, a colour
   query, ...) between issuing the OSC 52 query and the clipboard data arriving,
   foot frames the OSC 52 reply with the *wrong* terminator -- an ST-terminated
   request can get a BEL-terminated reply or vice-versa, breaking strict parsers.
   The reply *prefix* is queued synchronously and is correct; only the terminator
   is mis-resolved.

Hypothesis:
   captures the terminator at *request* time -- ``osc_selection`` records
   ``bel: self.vt.osc_bel`` into ``ClipboardOp::Query``, so ``window.rs`` always
   replies with the originating request's framing (test
   ``osc52_query_records_source_and_terminator``).


``uri-single-quote-escape``
---------------------------

decode_one_uri escapes an inner ``'`` as ``\'``, broken in ``'...'``.

foot:
   ``selection.c`` ``decode_one_uri`` -- on a drag-and-drop file paste it
   wraps the path in single quotes and escapes each inner ``'`` as ``\'`` (a
   ``strchr`` loop emitting each preceding run then ``\'``).

WHAT'S WRONG:
   inside a single-quoted run the shell treats a backslash
   literally, so ``\'`` does not escape anything -- the inner ``'`` closes the
   quote, the ``\`` survives as a literal byte, and the rest of the path is left
   unquoted with a dangling open quote. A dropped filename containing a ``'``
   (legal on POSIX) is mis-quoted: the pasted command breaks, and the unquoted
   tail is a potential shell-injection vector.

Hypothesis:
   ``window.rs::push_single_quoted`` uses the canonical ``'\''`` sequence
   (close quote, escaped literal quote, reopen quote), e.g. ``a'b`` -> ``'a'\''b'``
   -- unambiguous and POSIX-correct.

``paste-uri-decode-then-sanitize``
----------------------------------

A dropped ``file://`` URI is sanitised *after* percent-decoding, so control bytes
the decode produces are stripped (foot leaves them in).

foot:
   ``selection.c`` ``fdm_receive`` strips non-formatting C0 controls and ESC (and
   normalises newlines) on the *raw* read stream, then hands the result to
   ``fdm_receive_decoder_uri`` -> ``decode_one_uri``, which percent-decodes the
   ``file://`` path and passes it straight to ``term_paste_data_to_slave`` with no
   second strip.

WHAT'S WRONG:
   the percent-decode runs *after* the sanitise, so any control byte encoded in the
   path (``%1b`` -> ESC, ``%0d`` -> CR, ``%07`` -> BEL) survives into the slave. A
   dropped or pasted filename containing percent-encoded escapes is then a
   paste-injection vector - the same hardening concern as ``uri-single-quote-escape``.

Hypothesis:
   ``window.rs`` decodes each URI line first (``OfferDecoder::Uri`` ->
   ``decode_one_uri`` -> ``percent_decode``) and the paste sink
   (``OfferSink::Paste``) then runs ``sanitize_stream`` over the decoded bytes, so
   controls introduced by decoding are stripped like any other pasted control. The
   decode/sanitise order is reversed from foot, hardening the dropped-path case.

``axis-have-discrete``
----------------------

A single have_discrete flag suppresses cross-axis continuous scroll.

foot:
   ``input.c`` ``wl_pointer_axis``::

       if (seat->mouse.have_discrete)
           return;

   ``have_discrete`` is a single flag covering all axes.  ``wl_pointer_axis_discrete``
   and ``wl_pointer_axis_value120`` both set it unconditionally; ``wl_pointer_axis``
   (which handles *both* vertical and horizontal) returns early whenever the flag
   is set.

WHAT'S WRONG:
   a Wayland frame can legally contain an ``AxisDiscrete`` on the
   vertical axis *and* a continuous ``Axis`` on the horizontal axis in the same
   frame (e.g. a mouse with a notch scroll wheel *and* a horizontal tilt axis, or a
   trackpad that emits ``axis_value120`` on one axis and plain ``Axis`` on the
   other).  Because ``have_discrete`` is not per-axis, the vertical discrete event
   silently drops the horizontal continuous event; the horizontal tilt is lost for
   every frame that also has a vertical notch step.  The ``wl_pointer`` protocol
   makes no guarantee that discrete events arrive on every axis simultaneously;
   per-axis tracking is the correct model.

Hypothesis:
   ``window.rs`` uses ``axis_have_discrete: [bool; 2]`` (index 0 = vertical,
   1 = horizontal).  Discrete events set only their own axis's flag; the other axis
   still processes its continuous events.  Intentional divergence.

``decstr-repaints-nothing``
---------------------------

A soft reset changes what the whole screen looks like without repainting it.

foot:
   ``terminal.c`` ``term_reset``'s common path -- the part both resets run --
   clears ``term->reverse`` (DECSCNM) and swaps back from the alternate screen
   (``if (term->grid == &term->alt) { term->grid = &term->normal; ... }``).
   Neither is followed by a damage call. ``term_damage_all`` appears only in
   ``csi.c`` ``decset_decrst``'s ``case 5``, where DECSCNM changes by escape
   sequence, and in the tail of ``term_reset`` after its ``if (!hard) return``;
   ``term_damage_view`` appears on the 1047/1049 *leave* path, which a soft reset
   does not take.

WHAT'S WRONG:
   both changes repaint every cell differently while touching no cell and
   dirtying no row, so the renderer has nothing to repaint. After ``CSI ? 5 h``
   then ``CSI ! p`` the mode reads back off while the screen still shows the
   inverted colours; after a ``CSI ! p`` on the alternate screen the normal
   grid is active while the alt grid's contents stay on screen. Either lasts
   until something unrelated damages -- a resize, a screen switch, a
   full-screen redraw by the program. foot gets both right when they happen by
   their own escape sequence; only the reset path misses them.

Hypothesis:
   ``terminal/mod.rs`` ``soft_reset`` opens with ``render.damage_all()``, ahead
   of both, so DECSTR repaints (test
   ``decstr_repaints_what_reverse_video_left_inverted``). RIS repaints whichever
   screen it arrives on, reaching that call and ``term_reset``'s own
   ``term_damage_all`` further down ``reset`` (test
   ``ris_from_the_normal_screen_clears_render_state``).

Low
===

``overlong-utf8-accepted``
--------------------------

Overlong UTF-8 is decoded instead of rejected [see ``overlong-utf8``].

foot:
   ``vt.c`` ``action_utf8_33`` / ``action_utf8_44`` -- each carries the comment
   ``"the E0 range"`` / ``"the F0 range contains overlong encodings. We don't try
   to detect, as they'll still decode to valid UTF-32."`` foot rejects only
   surrogates (the 3-byte path) and code points > U+10FFFF (the 4-byte path); it
   accepts overlong 2/3/4-byte forms.

WHAT'S WRONG:
   RFC 3629 / Unicode TR36 say a decoder MUST reject overlong forms
   (a classic filter-bypass vector, e.g. an overlong ``/`` or NUL). The W3 Encoding
   Standard decoder (which VTE implements, with dedicated tests) rejects overlong
   -> U+FFFD. This is a deliberate foot shortcut, not an accident -- listed here
   because "accept overlong UTF-8" is a security-relevant error even if intentional.

Hypothesis:
   rejects overlong (and surrogate / >U+10FFFF) -> U+FFFD.

``xparsecolor-bad-digit-accepted``
----------------------------------

XParseColor treats a bad hex digit as 0 [see ``xparsecolor-bad-digit``].

foot:
   ``osc.c`` ``parse_rgb`` / ``parse_legacy_color`` -- ``if (!isxdigit(c))
   rgb[i] |= 0;`` then continues, accepting the malformed spec with a wrong colour.

WHAT'S WRONG:
   the real X11 ``XParseColor`` *fails* on a malformed spec; it never
   substitutes 0. Hypothesis and VTE both reject. Malformed input only.

Hypothesis:
   ``scale_channel`` / ``parse_legacy_color`` return ``None`` on a non-hex
   digit.

``xparsecolor-digit-overflow``
------------------------------

Unbounded hex-digit count is UB.

foot:
   ``osc.c`` ``parse_rgb`` caps neither ``digits[i]`` nor ``rgb[i]``; the
   rescale does ``1 << (4 * digits[i])``. ``parse_legacy_color`` does
   ``rgb[i] <<= 16 - (4 * digits)`` with ``digits = len/3`` unbounded.

WHAT'S WRONG:
   a channel with >= 8 hex digits (e.g. ``rgb:ffffffff/0/0``) makes
   ``4*digits >= 32``, so ``1 << (4*digits)`` shifts a 32-bit ``int`` by >= 32 ->
   **undefined behaviour**, and ``rgb[i]`` (an ``int``) overflows (signed-overflow
   UB). The legacy ``#`` form with >= 5 digits/channel makes ``16 - 4*digits``
   negative -> **negative shift count, UB**. Real ``XParseColor`` accepts only 1-4
   hex digits per channel. Pathological/garbage input only; in practice degrades to
   a wrong colour rather than a crash, but it is genuine C UB.

Hypothesis:
   rejects > 4 digits per channel (``scale_channel`` ``c.len() > 4``;
   ``parse_legacy_color`` ``digits > 4``) -- no UB, matches the X11 1-4-digit rule.
   (``xparsecolor-bad-digit``'s scope note flags the width leniency but not the UB.)

``legacy-empty-hex-reject``
---------------------------

An empty legacy ``#`` colour body is rejected, not accepted as black.

foot:
   ``osc.c`` ``parse_legacy_color`` -- after ``string++`` past ``#``,
   ``len = strlen(string)`` is 0, ``len % 3 == 0`` passes, ``digits = 0``, the
   per-channel loop runs zero times and ``rgb[i] <<= 16 - 0`` leaves 0, so it
   returns ``true`` with colour ``0x000000``. ``#`` alone (or ``[50]#``) silently
   sets the colour to black.

WHAT'S WRONG:
   the real X11 ``XParseColor`` and VTE both *fail* on an empty spec -- a ``#``
   with no digits is not a colour. Same malformed-input-accepted family as
   ``xparsecolor-bad-digit-accepted``. Malformed input only.

Hypothesis:
   ``terminal/osc.rs`` ``parse_legacy_color`` rejects an empty hex body
   (``hex.is_empty()``), returning ``None`` (test
   ``parses_rgb_and_legacy_forms``).

``rgb-empty-channel-reject``
----------------------------

An empty ``rgb:`` / ``rgba:`` colour channel is rejected, not accepted as 0.

foot:
   ``osc.c`` ``parse_rgb`` -- the per-channel inner loop ``for (rgb[i] = 0,
   digits[i] = 0; len > 0 && *string != '/'; ...)`` runs zero times for an empty
   field, leaving ``digits[i] == 0`` and ``rgb[i] == 0``; the rescale ``256 * (0 /
   (double)(1 << 0))`` is 0, so a full-length spec with an empty channel is
   accepted as 0 (``rgb:/ff/ff`` -> ``0x00ffff``, ``rgba:11/22/33/`` ->
   ``0x112233``). Only the up-front length guard rejects a too-short ``rgb://``.

WHAT'S WRONG:
   the real X11 ``XParseColor`` requires 1-4 hex digits per field, and VTE rejects
   an empty field too -- an empty channel is not a colour. Same
   malformed-input-accepted family as ``xparsecolor-bad-digit-accepted`` and
   ``legacy-empty-hex-reject``. Malformed input only.

Hypothesis:
   ``terminal/osc.rs`` ``scale_channel`` returns ``None`` on an empty field
   (``c.is_empty()``), rejecting the whole spec (test
   ``parses_rgb_and_legacy_forms``).

``hold-drag-hup-spin``
----------------------

A client that exits during an interactive resize spins the event loop at 100%
until the drag ends -- with or without ``hold-at-exit``.

foot:
   ``terminal.c`` ``term_ptmx_pause`` clears ``EPOLLIN`` on the ptmx for the length
   of the resize, and ``fdm_ptmx`` returns early on ``interactive_resizing.grid !=
   NULL``, above the ``hup`` branch that would ``fdm_del`` it.  The exit is meant
   to reach the terminal a second way: ``reaper.c`` catches ``SIGCHLD`` -- blocked
   everywhere but inside ``epoll_pwait`` -- and ``fdm_client_terminated``, the
   reaper callback for the client, calls ``term_shutdown`` unless ``hold_at_exit``
   is set, and records the status otherwise.

WHAT'S WRONG:
   ``EPOLLHUP`` is reported whatever the mask asks for, and level-triggered, so a
   hung-up ptmx is ready on every ``epoll_pwait`` while the early return skips it --
   ``fdm_poll`` returns at once in a loop, burning a core for as long as the user
   holds the window edge.  Verified against poll(2) and epoll(7) directly: an fd
   registered with an empty mask still reports ``POLLHUP``/``EPOLLHUP``, on every
   wait.

   The reaper does not cut it short.  The kernel delivers the signal the wait
   unblocks only when the wait would otherwise sleep: ``ep_poll`` hands back ready
   events before it looks at pending signals, and poll(2)'s ``do_poll`` does the
   same.  The hung-up ptmx keeps the wait from ever sleeping, so ``SIGCHLD`` stays
   pending until the drag settles and ``fdm_ptmx`` reads the hangup out of the set.
   Verified with ``ppoll`` on a pipe hung up under an empty mask: a pending
   ``SIGCHLD`` went undelivered for as long as the pipe stayed in the set.  So the
   spin is not narrowed to hold; without it the terminal goes when the drag ends
   rather than when the client exits.

Hypothesis:
   ``window.rs`` ``pty_pollfd`` drops the master from the poll set -- fd -1, which
   poll(2) ignores -- while a drag has the read paused *and* the master has
   reported a hangup, which the main loop remembers from the wake it would
   otherwise skip.  The wait can then sleep, ``SIGCHLD`` lands, and
   ``reap_children`` ends the terminal (or records the status under hold).
   Nothing is lost by not watching: the hangup, and whatever the child wrote on
   its way out, keep until the drag settles and ``POLLIN`` comes back to collect
   both (test ``a_hung_up_ptmx_stops_waking_the_loop_while_paused``).

``notif-done-before-eof``
-------------------------

A notification helper's reports are sent only once its stdout has been read to
EOF, not on its exit alone.

foot:
   ``notify.c`` ``notif_done`` -- the reaper callback for a ``notify-send``
   child -- sends the activation and close reports and frees the record on the
   child's exit, reading ``activated``, ``activated_button`` and ``xdg_token``
   from whatever ``fdm_notify_stdout`` has parsed by then.  The helper writes
   those as its last line, often without a trailing newline, so only the
   ``EPOLLHUP`` branch's ``consume_stdout(true)`` parses it.

WHAT'S WRONG:
   ``reaper.c`` ``fdm_reap`` collects every exited child in one ``waitpid(-1,
   WNOHANG)`` loop, and runs off any SIGCHLD.  The helper's own signal cannot get
   ahead of its output -- data in its pipe keeps ``epoll_pwait`` from sleeping,
   and the kernel delivers the signal only to a wait that would otherwise sleep
   -- but another child's can: its signal wakes the wait, and in the gap before
   ``waitpid`` runs the helper writes its last line and exits.  ``notif_done``
   then reports with the line unread: the activation is lost, and an ``a=focus``
   falls back to urgency for want of the token.  Two children exiting within
   microseconds of each other; rare, but the report the client asked for is what
   goes missing.

Hypothesis:
   ``window.rs`` ``finalize_exited_notifications`` requires ``eof`` as well as a
   collectable child, and runs from both the SIGCHLD pass (``reap_children``)
   and the drain that reaches EOF (``poll_notifications``), so whichever of the
   two comes second finalises.

``mouse-grab-release-reeval``
-----------------------------

Button grab state re-evaluated independently at release.

foot:
   ``input.c`` button release path::

       if (send_to_client && !term_mouse_grabbed(term, seat)) {
           term_mouse_up(...);
       }

   ``send_to_client`` is read from the press-time tracker (stored at press), but
   ``term_mouse_grabbed()`` is re-evaluated live at release time.

WHAT'S WRONG:
   if an application toggles mouse reporting (``?1000``) while a
   button is held, the grab state seen at release no longer matches the state that
   decided the press.  Two failure modes: (1) app *enables* reporting mid-drag --
   ``term_mouse_grabbed()`` flips false, ``!grabbed`` becomes true, so a
   ``mouse_up`` is sent to the client without a prior ``mouse_down``; (2) app
   *disables* reporting mid-drag -- ``!grabbed`` becomes false, the ``mouse_up`` is
   suppressed even though the client received a ``mouse_down``.  In both cases the
   client sees an unmatched event.  Mode changes while a button is held are
   admittedly unusual, but the press-time snapshot is the correct model: the
   decision at release should be consistent with the decision at press.

Hypothesis:
   ``window.rs::MouseButtonTracker`` stores ``grabbed`` at press time;
   release uses ``released.grabbed`` instead of re-evaluating.  Intentional
   divergence.


``single-shift-one-glyph``
--------------------------

A single shift (SS2/SS3) leaks into a locking shift across an intervening escape.

foot:
   ``terminal.c`` ``term_single_shift`` sets ``charsets.selected`` to G2/G3 and
   points ``ascii_printer`` at ``ascii_printer_single_shift``; *that* printer is
   what restores ``charsets.selected = charsets.saved`` after emitting one char.
   But ``term_update_ascii_printer`` reassigns ``ascii_printer`` to the fast or
   generic printer purely from ``bits_affecting_ascii_printer`` -- it never
   re-selects ``ascii_printer_single_shift``.

WHAT'S WRONG:
   ``term_update_ascii_printer`` runs on many state changes that can fall between
   the single shift and its glyph -- SGR (``sgr_reset`` and the underline cases),
   IRM (``CSI 4 h/l``), ``term_osc8_open``/``term_osc8_close``, and the sixel
   add/remove paths (``csi.c`` / ``terminal.c`` / ``sixel.c``). Any of them
   overwrites the pending one-shot printer while ``charsets.selected`` is still
   G2/G3, so the shift is never reverted and silently becomes a *locking* shift:
   every following glyph is translated through G2/G3. E.g. with G2 = graphics
   (``ESC * 0``), ``ESC N`` ``CSI 4 m`` ``qq`` draws two box-drawing glyphs in
   foot, where ECMA-48 single shifts (SS2/SS3) must affect only the next
   character. VTE confines a single shift to one glyph likewise.

Hypothesis:
   ``terminal/mod.rs`` ``single_shift`` records the shift in a
   ``single_shift_pending`` *flag*, and the ASCII printer (``action_print``) reverts
   it after one printed glyph; an intervening SGR/IRM/OSC-8 never touches the flag.
   ``charset_changed`` clears it only at the legitimate charset-change points
   (SI/SO, LS2/LS3, a G-set designation, DECRC and a reset), so SS2/SS3 affect
   one glyph and no more (tests
   ``single_shift_not_promoted_by_intervening_escape`` and
   ``single_shift_reverts_after_one_glyph``).


``ris-tab-reset``
-----------------

RIS resets tab stops to the 8-column default; foot leaves custom stops in place.

foot:
   ``terminal.c`` ``term_reset`` (the RIS / hard-reset path) never writes
   ``term->tab_stops``. Tab stops are populated only at window creation and rebuilt
   only on resize (``render.c``), so a custom layout set with HTS (``ESC H``) / TBC
   (``CSI g``) survives a full reset.

WHAT'S WRONG:
   RIS ("reset to initial state") restores the power-on defaults, which include a
   tab stop every 8 columns (DEC STD 070; the VT100..VT520 manuals). xterm resets
   them (``ReallyReset`` -> ``TabReset``) and so does VTE; foot is the outlier,
   leaving stale custom stops after a full reset.

Hypothesis:
   ``terminal/mod.rs`` ``reset`` reseeds the default 8-column stops explicitly,
   alongside the fields it transcribes from ``term_reset``; the soft reset
   (DECSTR) leaves them untouched, matching foot (test ``ris_resets_tab_stops``).


``osc99-query-id-order``
------------------------

The OSC 99 ``p=?`` capability reply echoes the requested ``i=`` id regardless of
where it appears; foot only echoes an ``i=`` that precedes ``p=?``.

foot:
   ``osc.c`` ``osc_dispatch`` parses OSC-99 metadata with a ``strtok_r`` loop and
   handles ``p=?`` *inline*: on hitting it, it builds the reply from ``id != NULL
   ? id : "0"`` and ``goto out``, so any ``i=`` after ``p=?`` is never parsed. A
   client that writes ``p=?:i=foo`` gets ``i=0`` back instead of ``i=foo``.

WHAT'S WRONG:
   OSC-99 metadata is a set of ``key=value`` pairs with no required order; the id
   exists so the client can correlate the reply with its request. Dropping it for
   a legal-but-unusual key order returns the wrong id.

Hypothesis:
   ``terminal/osc.rs`` ``osc_99`` parses all metadata first, then emits the reply,
   so the echoed id is order-independent (test ``osc99_query_id_order_independent``).


``osc52-set-serial``
--------------------

OSC 52 set passes the most-recent input serial to ``set_selection``; foot passes
the keyboard serial, which can be staler.

foot:
   ``osc.c`` ``osc_to_clipboard`` calls ``text_to_clipboard`` / ``text_to_primary``
   with ``seat->kbd.serial`` - the last *keyboard* event's serial. An OSC 52 set
   that arrives after the user last touched the *pointer* (no keyboard since) is
   bound to an older serial.

WHAT'S WRONG:
   ``wl_data_device.set_selection`` wants the serial of a recent input event from
   the seat; a compositor may reject one it considers stale. The keyboard serial
   can lag the most-recent input.

Hypothesis:
   ``window.rs`` tracks one ``last_serial`` updated on both keyboard and pointer
   events and uses it for the set, so the OSC 52 set always carries the freshest
   input serial - never staler than foot's, and the interactive copy / drag paths
   still bind to their own (keyboard / pointer) trigger serial as foot does.


``osc17-19-immediate-repaint``
------------------------------

An OSC 17/19 selection-colour change repaints the on-screen selection; foot
updates the colour but leaves the selection stale until the next redraw.

foot:
   ``osc.c`` ``osc_dispatch`` case 17/19 assigns ``colors.selection_bg`` /
   ``selection_fg`` and breaks with NO damage call - unlike case 10/11 (fg/bg,
   ``term_damage_color``) or case 12 (cursor, ``term_damage_cursor``). A visible
   selection keeps its old colour until something else triggers a redraw.

WHAT'S WRONG:
   The point of changing the highlight colour is to recolour the current
   selection; foot defers it to an unrelated later redraw.

Hypothesis:
   ``terminal/osc.rs`` ``dirty_default_color`` forces a full repaint for 17/19,
   so the highlight updates at once (test
   ``osc_selection_color_change_forces_repaint``).


``osc99-buttons-real-u2028``
----------------------------

OSC 99 button labels split on the real U+2028 separator; foot splits on its
individual UTF-8 bytes, fragmenting labels that contain other U+20xx punctuation.

foot:
   ``osc.c`` ``kitty_notification`` splits the ``p=buttons`` payload with
   ``strtok_r(payload, "\u2028", ...)``. ``strtok_r``'s delimiter argument is a
   set of *bytes*, and ``"\u2028"`` is the three bytes ``E2 80 A8``, so it breaks
   on any of those bytes individually. An em dash (U+2014 = ``E2 80 94``), bullet
   (U+2022) or curly quote (U+2019) in a label all contain ``E2``/``80`` and are
   split mid-character.

WHAT'S WRONG:
   Button labels are arbitrary UTF-8; only the U+2028 line separator should split
   them. foot's byte-splitting corrupts common punctuation.

Hypothesis:
   ``terminal/osc.rs`` ``osc_99`` holds the payload as UTF-8 and splits on the
   real ``'\u{2028}'`` character, so a label keeps its U+20xx punctuation (test
   ``osc99_buttons_split_on_real_u2028``).


``composed-fold-forced-dedup``
------------------------------

Re-folding a combining mark onto an OSC-66 forced-width cluster reuses the one
composed entry; foot allocates a duplicate every time, leaking toward the cap.

foot:
   ``terminal.c`` looks up the fold with ``composed_lookup_without_collision(...,
   wc, 0)`` - forced_width ``0`` - but inserts ``new_cc->forced_width =
   composed->forced_width`` (the inherited, non-zero width). ``composed_lookup_*``
   matches on ``cc->forced_width == forced_width``, so the next identical fold
   (looked up with 0) never finds the entry it stored with a non-zero width and
   allocates a fresh duplicate. The composed table (capped at ``CELL_COMB_CHARS_HI
   - CELL_COMB_CHARS_LO``) fills with duplicates.

WHAT'S WRONG:
   Two folds producing the same cluster (same chars, same forced width) should map
   to one entry; foot's lookup and insert use different forced_width keys, so they
   never dedup.

Hypothesis:
   ``terminal/mod.rs`` ``Composed::intern`` keys on ``(chars, forced_width)`` with
   the inherited forced width on both lookup and insert, so an identical re-fold
   hits the existing entry (test ``osc66_forced_fold_dedups_composed_entry``).


``osc99-invisible-occlusion``
-----------------------------

``o=invisible`` notifications are gated on the surface actually being hidden; foot
gates only on keyboard focus and never checks occlusion.

foot:
   ``notify.c`` ``notify_notify`` suppresses a notification only via
   ``(inhibit_when_focused || when != NOTIFY_ALWAYS) && kbd_focus`` - a focus
   test. It has no concept of the window being occluded / off-screen, so an
   ``o=invisible`` notification fires whenever the window is merely unfocused, even
   if fully visible.

WHAT'S WRONG:
   ``o=invisible`` means "notify only when the window is not visible". Equating
   "not visible" with "not focused" fires for a visible-but-unfocused window.

Hypothesis:
   ``notify.rs`` ``notification_should_show`` gates ``NotifyWhen::Invisible`` on
   real surface visibility (``window.rs``'s ``surface_outputs`` - whether any
   output currently shows the surface), honouring the protocol's literal semantic (test
   ``notification_visibility_gating_matches_foot``).


``osc777-notify-prefix-match``
------------------------------

OSC 777 ``notify`` is matched as a prefix, so ``not;..`` or even ``;..`` fires.

foot:
   ``osc.c`` ``osc_dispatch`` case 777 dispatches when
   ``strncmp(string, "notify", param_brk - string) == 0`` - the length is
   ``param_brk - string``, the span of the command field *before* the first ``;``.

WHAT'S WRONG:
   ``strncmp`` with that length compares only as many bytes as the command field
   holds, so any prefix of ``notify`` matches: ``not;t;b`` and an empty command
   field (``;t;b``, length 0, ``strncmp`` returns 0) both trigger a notification.
   foot's own comment says it recognises only the ``notify`` command, so the prefix
   match is unintended. Malformed/unusual input only.

Hypothesis:
   ``terminal/osc.rs`` ``osc_dispatch`` case 777 requires the field to equal
   ``notify`` exactly (``&payload[..sep] == b"notify"``), so a prefix or empty
   command field is ignored (test ``osc777_notify_command_only``).


``osc4-104-nonnumeric-index``
-----------------------------

OSC 4 / 104 parse a colour index with no digit check, applying a garbage index.

foot:
   ``osc.c`` ``osc_dispatch`` cases 4 and 104 parse each index with a bare digit
   loop - ``idx = idx * 10 + (c - '0')`` - and never call ``isdigit``. The only
   guard is ``idx >= ALEN(table)`` (256): case 4 ``break``s, case 104 ``continue``s.

WHAT'S WRONG:
   a non-numeric index byte is folded in as ``c - '0'`` (e.g. ``4;1a;red`` ->
   ``idx = 1 * 10 + ('a' - '0') = 59``), so foot sets / resets a *wrong* palette
   slot whenever the garbage value lands below 256. An OSC 4 index is by definition
   a decimal number; a non-digit is not a valid index and should reject, not
   mis-apply. Malformed input only.

Hypothesis:
   ``terminal/osc.rs`` ``osc_color_table`` / ``osc_reset_table`` parse the index
   with ``parse::<usize>()``, so a non-numeric index is rejected - OSC 4 abandons
   the rest of the batch, OSC 104 skips that token. The out-of-range (``>= 256``)
   path matches foot.


``xtgettcap-os-name-runtime``
-----------------------------

XTGETTCAP ``query-os-name`` is answered at run-time; foot bakes it at build time.

foot:
   ``scripts/generate-builtin-terminfo.py`` injects the pseudo-cap with
   ``StringCapability('query-os-name', os.uname().sysname)`` -- evaluated when the
   built-in terminfo is generated -- so a foot binary reports the *build* machine's
   OS kernel name, frozen at compile time.

WHAT'S WRONG:
   ``query-os-name`` is meant to describe the OS the terminal runs on; baking it at
   build time reports the wrong OS for a cross-built binary (built on one OS, run on
   another). Identical for a native build/run, so only the cross-build case differs.

Hypothesis:
   ``terminal/dcs.rs`` ``special_capability`` -> ``os_sysname`` answers from
   ``uname(2)`` at run-time, so it always reports the OS actually running.


``decaln-styled-underline-keep``
--------------------------------

DECALN strands stale styled-underline ranges over the alignment 'E's.

foot:
   ``terminal.c`` ``term_fill`` gates its post-loop styled-underline erase on the
   *live* pen being trivial (``term->vt.underline.style <= UNDERLINE_SINGLE &&
   color_src == COLOR_DEFAULT``), independently of the ``use_sgr_attrs`` argument,
   while gating the per-cell underline *put* on ``use_sgr_attrs``. DECALN
   (``ESC # 8``) is the only caller passing ``use_sgr_attrs == false``.

WHAT'S WRONG:
   run DECALN while a styled/coloured underline pen is active and foot does neither
   the put (gated off by ``use_sgr_attrs == false``) nor the erase (its gate sees
   the non-trivial live pen), so pre-existing styled-underline ranges survive over
   the freshly-filled 'E' cells. DECALN restores the power-on alignment pattern;
   the 'E's carry default attributes with no underline, so a leftover styled
   underline is a stale artifact (foot's own ``term_fill`` carries a "why print
   then erase" TODO over this code). Reachable only via DECALN with an active
   styled underline.

Hypothesis:
   ``terminal/mod.rs`` ``fill`` derives the underline from ``use_sgr_attrs``, so
   DECALN takes the trivial branch and erases any styled-underline ranges over the
   fill, giving a clean alignment screen (test
   ``decaln_scrubs_styled_underline_ranges``). The ``use_sgr_attrs == true``
   (DECFRA) path uses the live pen exactly as foot.

``negative-thickness-uint16-wrap``
----------------------------------

A negative configured thickness wraps through ``uint16_t`` and floods the cell.
Nothing a user does should reach it, and a negative thickness is an obviously
wrong thing to write, so it stays Low.

foot:
   ``config.c`` ``value_to_pt_or_px`` checks a value's form, never its sign, so
   ``cursor.beam-thickness``, ``cursor.underline-thickness``,
   ``strikeout-thickness`` and ``underline-thickness`` all accept a negative point
   value.  ``term_pt_or_px_as_pixels`` is a bare ``roundf`` into an ``int``, and
   every draw site hands that to a ``uint16_t`` ``pixman_rectangle16_t`` field --
   ``width`` in ``render.c`` ``draw_beam_cursor``, ``height`` in
   ``draw_underline_cursor``, ``draw_strikeout`` and ``draw_underline``.  Only the
   point form gets that far: every knob but ``cursor.beam-thickness`` reads
   ``.px >= 0`` as "set", so ``strikeout-thickness=-3px`` falls back to the font
   metric where ``strikeout-thickness=-3`` wraps.

WHAT'S WRONG:
   the conversion is modulo 2^16, so ``-3`` is drawn as 65533.  pixman's
   ``PIXMAN_OP_SRC`` fast path clips to the destination's clip region when it has
   one and to nothing at all otherwise, never to the image's own bounds.
   ``render_cell`` sets a per-cell clip, so there it is cosmetic -- the decoration
   floods to the bottom of its cell.  ``render_ime_preedit_for_seat`` sets none,
   and its ``draw_beam_cursor`` bar writes past the end of the shm mapping
   (reproduced under ASan, pixman 0.46.4).

Hypothesis:
   ``render.rs`` ``Surface::clipped`` intersects with the clip and returns ``None``
   when nothing survives, so ``fill`` drops any rectangle of non-positive width or
   height: a negative thickness draws nothing, which is what foot does with a zero
   one.  There is no unclipped path either -- ``fill`` only walks the intersected
   box.  ``config/user.rs`` carries the point form alone (``Option<f32>``), so
   foot's split reading of a negative has no counterpart.  ``underline-thickness``
   is floored at a pixel rather than dropped, for the reason in
   ``dotted-underline-zero-thickness-divide``.

``wide-wrap-spacers-not-repainted``
-----------------------------------

The columns a wrapping wide glyph pads with spacers are not repainted.

foot:
   ``terminal.c`` ``term_print`` pads with ``print_spacer`` over the columns a
   double-width glyph cannot fill, sets ``grid->cursor.lcf`` and wraps.  Only
   then does it read ``struct row *row = grid->cur_row`` and set
   ``row->dirty = true`` -- on the row it wrapped *to*.  Neither ``print_spacer``
   nor the padding loop touches the dirty flag of the row being left behind.

WHAT'S WRONG:
   the spacer cells themselves come out dirty (``print_spacer`` assigns
   all-zero attributes, which clears ``clean``), but ``render.c`` ``grid_render``
   skips a row outright when ``!row->dirty``, so those cells are never reached.
   Whatever the padded columns were showing stays on screen until something
   unrelated repaints the row -- a resize, a scroll, a full redraw.  It takes a
   row that is already clean, so a cursor jump into the last columns of a row
   presented in an earlier frame (``CSI 1;80H`` then a double-width glyph)
   rather than ordinary sequential output.

Hypothesis:
   ``terminal/mod.rs`` ``print_spacer`` dirties the row it writes, so the
   spacers reach the renderer in the frame that wrote them (test
   ``a_wrapping_wide_glyph_repaints_the_columns_it_pads``).  The flag sits with
   the write rather than in ``print_wide_wrap``, so a future third caller cannot
   reintroduce it.  Note that Hypothesis's ``print_insert`` dirties the row where
   foot's does not, which masked the insert-mode half of this until it grew an
   early return for a zero-length shift.


Performance
===========

Output stays correct, but foot defeats its own fast path.

``render-margins-flag-sticky``
------------------------------

``term->render.margins`` is set and never cleared, so one margin refresh pins
foot to a full repaint for the rest of the session.

foot:
   ``terminal.c`` ``term_damage_margins`` sets ``term->render.margins = true``,
   and ``render.c`` ``grid_render`` reads it as one of the conditions forcing
   ``force_full_repaint``. Across the whole tree that field is written in exactly
   one place and read in exactly one, and nothing sets it back to false -- unlike
   ``render.urgency``, the field declared directly beneath it in the same struct,
   which ``term_kbd_focus_in`` does clear.

WHAT'S WRONG:
   ``terminal.h`` documents it as "Someone explicitly requested a refresh of the
   margins" -- a one-shot request that nothing consumes. Nine call sites set it,
   several of them routine: OSC 11 / 111 (default background set and reset),
   DECSCNM, XTPOPCOLORS, the light/dark theme switch, and the urgency-margin
   fallback. After any one of them every later frame takes the
   ``force_full_repaint`` branch, so ``reapply_old_damage`` never runs again: the
   buffer-age reconcile is dead and every frame repaints and damages the whole
   surface for the life of the terminal. No wrong pixels -- the incremental path
   simply stops, silently, on input a theme-aware program emits routinely.

Hypothesis:
   the equivalent flags are one-shot. ``Terminal::take_render_full``
   ``mem::take``\ s ``render.render_full`` and ``present`` clears
   ``present.force_full`` as it reads it, so a margin-affecting change repaints
   every cell once -- ``render_margin`` covers the margin slivers -- and the
   next frame is incremental again.

``osc99-category-join-quadratic``
---------------------------------

foot rebuilds the whole notification category string for every repeated ``t=``,
which is quadratic in a payload nothing bounds.  It does this on two paths.

foot:
   ``osc.c`` ``osc_notify``'s ``case 't'`` joins a repeated type with
   ``category = xstrjoin3(old_category, ",", decoded)`` and frees ``old_category``
   -- a fresh allocation and a full copy of everything so far, per repeat.  The
   tail of the same function merges that category into the notification being
   assembled with ``xstrjoin3(notif->category, ",", category)``, per escape.

WHAT'S WRONG:
   nothing caps how many ``t=`` an escape carries, and the OSC payload accumulates
   until its terminator, so one sequence can hold arbitrarily many.  The output is
   correct; it just takes minutes to build.  One escape into a 24x80 grid:

      ====== ========= =========
      input  foot      Hypothesis
      ====== ========= =========
      224 KB    95 ms    2.4 ms
      448 KB   341 ms    4.1 ms
      896 KB  1512 ms    8.5 ms
      1.8 MB  5473 ms   16.3 ms
      ====== ========= =========

   The cross-escape merge is worse, being bounded in neither direction: the
   notification accumulates until an escape carries ``d=1``, which a program need
   never send.  Repeated ``t=`` escapes, same grid:

      ====== ================= ================
      input  foot              Hypothesis
      ====== ================= ================
      980 KB   61 ms,  267 MB   41 ms,   2 MB
      1.9 MB  140 ms,  1.0 GB   82 ms,   4 MB
      3.9 MB  353 ms,  4.2 GB  163 ms,   8 MB
      7.8 MB 1205 ms, 16.8 GB  326 ms,  17 MB
      ====== ================= ================

Hypothesis:
   ``terminal/osc.rs`` appends in place on both paths -- ``osc_99``'s ``b't'`` arm
   within an escape, and the merge into ``builder.note`` across escapes
   (``cur.push(',')`` then ``cur.push_str(&new)``) -- each amortised O(1) per
   repeat, linear in both.  The joined string is identical to foot's, including the
   empty-value case where both emit a leading separator (tests
   ``osc99_repeated_type_joins_comma_separated``,
   ``osc99_type_joins_across_escapes``).

Audited clean (no foot bug found)
*********************************

- ``grid.c`` / ``terminal.c``: cursor moves + DECOM clamping, scroll up/reverse
  + region clamps, erase (incl. SGR-bg keep + linebreak-on-full-row), IL/DL/ICH/
  DCH/ECH count clamps + memmove direction, tabs/HT + LCF preservation, autowrap
  + deferred-wrap, backspace reverse-wrap region guard, DECSTBM validation,
  origin-aware DSR, mouse encoding (SGR/urxvt/pixel, motion coalescing, wheel
  buttons, >255 normal-mode drop), resize-without-reflow ring re-indexing + the
  wide-char truncation guard. Hypothesis matches foot on every edge case checked.
- ``input.c`` / ``keymap.h``: modifier-parameter math (``1 + mods``), SS3->CSI
  demotion for modified cursor/F1-F4 keys, function-key tilde numbers,
  application-keypad finals, Backspace ``0x08`` vs ``0x7f``, Alt/meta ESC-prefix.
  Match terminfo, VTE, and Hypothesis. (The Shift/Ctrl+Escape CSI-27 emission is a
  deliberate foot policy; CSI-27/modifyOtherKeys IS in Hypothesis scope and matches
  foot -- see the ``ctrl-digit-csi27`` / ``ctrl-punct-csi27`` /
  ``return-mods-csi27`` entries above.)
- ``vt.c`` / ``csi.c`` (aside from the fixes above): parser state tables,
  rectangular-area bounds, DECFRA/DECERA/DECCARA/DECRARA, DA/DSR/DECRQM/DECSCUSR,
  SGR 38/48/58 parsing. Faithful; no additional foot-only error.
- ``dcs.c``, and ``osc.c`` (aside from the fixes above): OSC param parsing, OSC
  4/10-19 query reply buffers, colour rescale round-trip, DECRQSS, XTGETTCAP.
  Clean.

Deliberate non-fixes
====================

``bell-burst-uncapped``
-----------------------

Nothing collapses a burst of ``BEL`` bytes. Deliberate, and the same in foot.

foot:
   ``terminal.c`` ``term_bell`` runs per ``BEL``: ``wayl_win_ring_bell`` (the
   compositor's ``xdg_system_bell``), ``notify_notify`` under ``bell.notify``,
   ``term_flash`` under ``bell.flash``.  None of them dedups; only
   ``wayl_win_set_urgent`` does, and only because a pending activation token is
   already outstanding.

Hypothesis:
   ``terminal/mod.rs`` ``Terminal::bell`` counts each one into
   ``bells_pending``, and ``window.rs`` rings that many times.  A program that
   writes 240 KB of ``BEL`` in one go therefore asks the compositor for a
   quarter of a million rings, and with ``bell.notify`` on spawns that many
   helpers -- exactly what foot does with the same input.  The urgency hint
   collapses (foot's guard, ported), the flash collapses (one pending slot,
   last write winning), and the mode 1042 gate turns the whole thing off.
   Capping the rest would be a divergence chosen against the source of truth to
   defend against a program that is already free to spawn processes through the
   shell it was started to host.  Leave as-is.

``osc99-payload-uncapped``
--------------------------

Nothing caps how much one OSC 99 notification accumulates. Deliberate, and the
same in foot.

foot:
   ``osc.c`` ``osc_notify`` -- ``p=title``, ``p=body`` and ``p=icon`` append
   across the escapes assembling one notification; neither the payload nor the
   escape count is bounded.

Hypothesis:
   ``terminal/osc.rs`` ``osc_99`` -- likewise. Growth is linear at 1x (measured),
   not the wrong complexity class that made ``osc99-category-join-quadratic``
   worth fixing, and nothing outliving the notification is unbounded: the icon
   cache evicts FIFO and a reset discards the in-progress one, in both. Delivery
   bounds the text fields anyway -- an argv entry over ``MAX_ARG_STRLEN`` fails
   the ``notify-send`` spawn with ``E2BIG``. ``p=icon`` must not be capped at
   all: arbitrary image bytes are the point of it, and it goes to a temp file
   rather than argv.

``shm-scroll-punch-vacated``
----------------------------

An SHM scroll releases only the pool range the window vacated; foot releases
everything from the start of the pool on every scroll.

foot:
   ``shm.c`` ``shm_scroll_forward`` trims ``trim_ofs = 0, trim_len =
   new_offset`` after each scroll (``shm_scroll_reverse`` the mirror of it, from
   the buffer's new end to the end of the pool). Every step therefore re-punches
   the holes the steps before it made, and the range grows as the window walks
   the pool.

Hypothesis:
   ``window.rs`` ``vacated_range`` -- the part of where the window was that where
   it is does not cover, which after a wrap is the whole of the old window. The
   pool ends up in the same state: each step already released what it passed, and
   the quarter of the pool below the starting offset was never written, so
   everything behind the window is a hole either way.

   Why diverge: the cost of ``fallocate(FALLOC_FL_PUNCH_HOLE)`` scales with the
   range, and foot's range grows without bound until the wrap. Measured on a
   512 MB pool with a 4K window: punching from the start of the pool is 0.04 ms
   early in the walk and 0.08 ms late, against 0.001 ms flat for the vacated
   sliver. 0.08 ms is about what the whole of the rest of a scrolled frame costs
   (``plans/FINDINGS_PERF.rst``), so foot's form would roughly double it late in
   a walk. Nothing observable changes -- the same pages are resident either way.
