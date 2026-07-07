//! Strongly-typed identifiers for the semantic layer.
//!
//! Same newtype pattern as `rook-core::ids` — UUID v7 derived u64 so log /
//! database ordering is roughly chronological and the compiler catches
//! object-id / pass-id mix-ups.

use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! id_newtype {
    ($name:ident, $display:literal) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl $name {
            pub fn next() -> Self {
                let u = uuid::Uuid::now_v7();
                let (hi, lo) = u.as_u64_pair();
                Self(hi ^ lo)
            }

            pub fn from_u64(v: u64) -> Self {
                Self(v)
            }

            pub fn nil() -> Self {
                Self(0)
            }

            pub fn is_nil(&self) -> bool {
                self.0 == 0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($display, "({:016x})"), self.0)
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::nil()
            }
        }
    };
}

id_newtype!(SemanticObjectId, "semobj");
id_newtype!(AnalysisPassId, "anpass");
