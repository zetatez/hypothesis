// SPDX-License-Identifier: MIT

//! Unicode data tables, each a complete transcription of a table foot or fcft
//! generates from the Unicode data files:
//!
//! - [`emoji_data`]: the emoji properties of a code point.
//! - [`emoji_vs`]: which emoji variation sequences a base code point has.
//! - [`precompose`]: the canonical pre-composition of a base and a combining
//!   mark.

pub mod emoji_data;
pub mod emoji_vs;
pub mod precompose;
