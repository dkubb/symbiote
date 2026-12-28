//! Standalone black-box property test binary for `symbiote-atlas`.

extern crate alloc;

#[cfg(feature = "routing")]
mod action;
mod catalog;
mod combinators;
mod id;
mod pattern;
#[cfg(feature = "routing")]
mod routing;
#[cfg(feature = "routing")]
mod sdlc;
