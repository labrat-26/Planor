//! Planor desktop recorder and frame-exact GPU/live visual verifier.
//!
//! Captures every monitor with DXGI desktop duplication, verifies compositions live on the GPU
//! (`verify`) or against scenario contracts (`watch`), records/dumps rolling clips (`record`,
//! `ring`), and builds a single QPC-correlated SQLite database (`rundb`).

pub mod capture;
pub mod contract;
pub mod events;
pub mod image;
pub mod pattern;
pub mod pipe;
pub mod prune;
pub mod record;
pub mod ring;
pub mod rundb;
pub mod timeline;
pub mod util;
pub mod verify;
pub mod watch;

pub use util::Rect;
