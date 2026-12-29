//! Reads container image archives and answers what each layer contains,
//! including files that a later layer replaced or deleted.

pub mod archive;
mod decode;
pub mod model;
mod tarball;
