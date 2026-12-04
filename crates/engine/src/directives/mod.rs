//! The directive ledger (instruction supersession, IS-T1;
//! `docs/internal/directives.md`). Rows and their status rules live in the
//! registry (`mast_doc::registry::work_outline::directives`) and the shared
//! resolver in `mast_proto::directives`; this module holds the engine-side
//! reads, the conflict matcher, the set diff and (IS-T2) what a hand-off adds
//! for the successor.

pub mod card;
pub mod conflicts;
pub mod diff;
pub mod import;
pub mod lapse;
pub mod ledger;
pub mod memory;
pub mod migrate;
pub(crate) mod nudge;
pub mod render;
pub mod retire;
pub mod retirement_notice;
pub mod routing;
