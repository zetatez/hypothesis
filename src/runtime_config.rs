//! Optional runtime configuration file.
//!
//! Hypothesis's defaults are the built-in literals, optionally overridden at
//! *build* time by `config/user.rs`. This module adds a *runtime* layer on top
//! for the settings that are useful to tweak without a rebuild: the font lists
//! and their default size.
//!
//! Precedence, lowest to highest: built-in defaults, `config/user.rs`, this
//! file, command line. [`load`] reads the file once at startup; [`apply`] fills
//! the fields the file sets before CLI parsing (so CLI flags still win), and
//! [`apply_font_size`] fills sizes that were left implicit after parsing (so a
//! bare `--font 'JetBrains Mono'` also picks up the configured size).
//!
//! File format: one `key = value` per line, `#` starts a comment (whole-line or
//! after whitespace), blank lines are ignored. Unknown keys and malformed
//! values are reported on stderr per line and skipped; the rest of the file
//! still applies, so one typo never stops the terminal from starting.
//!
//! Path: `$HYPOTHESIS_CONFIG` when set, else
//! `$XDG_CONFIG_HOME/hypothesis/config`, else `~/.config/hypothesis/config`.
//! A missing default file means "no runtime config"; a missing file named by
//! `$HYPOTHESIS_CONFIG` is warned about, since that path was explicit.

use std::env;
use std::path::{Path, PathBuf};

use crate::args::{Args, FontEntry, FontSpec, parse_font};

/// A parsed runtime config: every field is `None` unless the file set it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RuntimeConfig {
    /// Regular font list (`font`).
    pub font: Option<FontSpec>,
    /// Default font size in points (`font-size`), for every list entry without
    /// an explicit `:size=`/`:pixelsize=`.
    pub font_size_pt: Option<f32>,
    /// Bold font list (`font-bold`).
    pub font_bold: Option<FontSpec>,
    /// Italic font list (`font-italic`).
    pub font_italic: Option<FontSpec>,
    /// Bold-italic font list (`font-bold-italic`).
    pub font_bold_italic: Option<FontSpec>,
}

impl RuntimeConfig {
    /// Read and parse the configured file, if there is one. Never fails: read
    /// errors are reported and treated as an empty config.
    pub fn load() -> Self {
        let Some((path, explicit)) = config_path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&path, &text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !explicit => Self::default(),
            Err(err) => {
                eprintln!("hypothesis: cannot read config '{}': {err}", path.display());
                Self::default()
            }
        }
    }

    /// Parse config text. `path` is only used to label warnings.
    pub fn parse(path: &Path, text: &str) -> Self {
        let mut cfg = Self::default();
        for (index, raw) in text.lines().enumerate() {
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            let line_no = index + 1;
            let warn = |what: String| {
                eprintln!("hypothesis: {}:{line_no}: {what}", path.display());
            };
            let Some((key, value)) = line.split_once('=') else {
                warn(format!("expected 'key = value', got '{line}'"));
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            if value.is_empty() {
                warn(format!("'{key}' has no value"));
                continue;
            }
            // Accept '-' and '_' interchangeably, as both spellings show up in
            // foot's docs (hyphen) and in Rust configs (underscore).
            let key = key.replace('_', "-");
            let font = |value: &str| match parse_font(value) {
                Ok(spec) if !spec.fonts.is_empty() => Some(spec),
                Ok(_) => {
                    warn(format!("'{key}' has no font entry"));
                    None
                }
                Err(token) => {
                    warn(format!("invalid font specification '{token}' for '{key}'"));
                    None
                }
            };
            match key.as_str() {
                "font" => {
                    if let Some(spec) = font(value) {
                        cfg.font = Some(spec);
                    }
                }
                "font-bold" => {
                    if let Some(spec) = font(value) {
                        cfg.font_bold = Some(spec);
                    }
                }
                "font-italic" => {
                    if let Some(spec) = font(value) {
                        cfg.font_italic = Some(spec);
                    }
                }
                "font-bold-italic" => {
                    if let Some(spec) = font(value) {
                        cfg.font_bold_italic = Some(spec);
                    }
                }
                "font-size" => match value.parse::<f32>() {
                    Ok(size) if size.is_finite() && size > 0.0 => {
                        cfg.font_size_pt = Some(size);
                    }
                    _ => warn(format!(
                        "'font-size' expects a positive number of points, got '{value}'"
                    )),
                },
                _ => warn(format!("unknown key '{key}'")),
            }
        }
        cfg
    }

    /// Apply the font lists before CLI parsing. Any field the file did not set
    /// is left untouched, so the compile-time config (already folded into
    /// `Args::default`) survives.
    pub fn apply(&self, args: &mut Args) {
        if let Some(font) = &self.font {
            args.font = font.clone();
        }
        if let Some(font) = &self.font_bold {
            args.font_bold = Some(font.clone());
        }
        if let Some(font) = &self.font_italic {
            args.font_italic = Some(font.clone());
        }
        if let Some(font) = &self.font_bold_italic {
            args.font_bold_italic = Some(font.clone());
        }
    }

    /// Give every list entry without an explicit size the configured default
    /// size. Run *after* CLI parsing, so a `--font` without a size gets it too.
    /// An empty regular list becomes a family-less sized entry, letting
    /// `font-size` alone resize the built-in default font.
    pub fn apply_font_size(&self, args: &mut Args) {
        let Some(size) = self.font_size_pt else {
            return;
        };
        fill_size(&mut args.font, size);
        for spec in [
            &mut args.font_bold,
            &mut args.font_italic,
            &mut args.font_bold_italic,
        ]
        .into_iter()
        .flatten()
        {
            fill_size(spec, size);
        }
    }
}

/// Set `size_pt` on entries that carry no size of their own. A list with no
/// entries gets one family-less entry (the system default family at `size`).
fn fill_size(spec: &mut FontSpec, size: f32) {
    if spec.fonts.is_empty() {
        spec.fonts.push(FontEntry {
            size_pt: Some(size),
            ..FontEntry::default()
        });
        return;
    }
    for entry in &mut spec.fonts {
        if entry.size_px.is_none() && entry.size_pt.is_none() {
            entry.size_pt = Some(size);
        }
    }
}

/// Cut a trailing `#` comment. A `#` only starts one at the beginning of the
/// line or after whitespace, so a family name like `Foo#Bar` survives.
fn strip_comment(line: &str) -> &str {
    let mut prev_ws = true;
    for (index, ch) in line.char_indices() {
        if ch == '#' && prev_ws {
            return &line[..index];
        }
        prev_ws = ch.is_whitespace();
    }
    line
}

/// The config file to read, and whether it was named explicitly by
/// `$HYPOTHESIS_CONFIG` (so a missing file is worth a warning).
fn config_path() -> Option<(PathBuf, bool)> {
    if let Some(path) = env::var_os("HYPOTHESIS_CONFIG").filter(|v| !v.is_empty()) {
        return Some((PathBuf::from(path), true));
    }
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some((base.join("hypothesis").join("config"), false))
}

#[cfg(test)]
#[path = "runtime_config_tests.rs"]
mod tests;
