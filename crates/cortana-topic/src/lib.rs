//! Topic selection and context compaction across and within runs.
#![warn(missing_docs)]

mod compactor;
mod context;
mod topic;

pub use compactor::Compactor;
pub use topic::Topic;
