//! Pointer authentication (FEAT_PAuth and its extensions), from the Arm ARM
//! pseudocode in `shared/functions/pac/`. Issue #292.

pub mod pointer;
pub mod qarma;

pub use pointer::{
    add_pac, add_pac_ga, auth, strip, PacException, PacKey, PauthFeatures, PauthImpl,
};
pub use qarma::{compute_pac, PacAlgorithm};
