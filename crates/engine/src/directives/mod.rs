//! The directive ledger (instruction supersession, IS-T1;
//! `docs/internal/directives.md`). Rows and their status rules live in the
//! registry (`mast_doc::registry::work_outline::directives`) and the shared
//! resolver in `mast_proto::directives`; this module holds the engine-side
//! reads, the conflict matcher and the set diff.

pub mod conflicts;
pub mod diff;
pub mod import;
pub mod ledger;
pub mod memory;
pub mod retire;
