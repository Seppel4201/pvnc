//! Software video path (OpenH264) used where no hardware pipeline exists yet.

pub(crate) mod convert;
mod pipeline;

pub use pipeline::{Capturer, HostStream};
