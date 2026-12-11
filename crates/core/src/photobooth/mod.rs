//! Hardware-independent logic for the standalone Phomemo M02 Pro photobooth.
//!
//! This module contains the BLE printer wire protocol, advertisement parsing,
//! 1-bit monochrome bitmap composition, contrast enhancement, Atkinson
//! dithering, and vintage Art Deco card layout. Everything here is `no_std`
//! and runs on the host for unit testing.

pub mod font;
pub mod image;
pub mod protocol;
