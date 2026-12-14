//! Infrastructure layer: platform implementations of the application's
//! contracts. Windows/NTFS only.

pub mod cache;
pub mod elevation;
pub mod fileops;
pub mod icons;
pub mod indexing;
pub mod locked_dir;
pub mod ntfs;
pub mod service;
