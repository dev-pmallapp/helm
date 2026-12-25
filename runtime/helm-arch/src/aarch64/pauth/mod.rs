//! Pointer authentication (FEAT_PAuth and its extensions), from the Arm ARM
//! pseudocode in `shared/functions/pac/`. Issue #292.

pub mod qarma;

pub use qarma::{compute_pac, PacAlgorithm};
