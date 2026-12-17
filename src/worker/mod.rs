//! Worker releases: configuration flattening, bundling, packing and metadata.

pub mod flatten;

pub use flatten::{flatten, routes_declared, IGNORED_DEFAULT_KEYS};
