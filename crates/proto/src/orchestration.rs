//! The spec orchestration state: where a Manager is in the `S0`-`S7` loop for
//! one project. Persisted under `KIND_ORCHESTRATION_STATES`, so a rotated or
//! restarted Manager resumes at the same stage instead of starting over.

use serde::{Deserialize, Serialize};

/// Most remediation loops a spec audit may send work back for.
pub const MAX_AUDIT_REMEDIATIONS: u8 = 3;

/// A stage of the spec loop, in order. `S3` and `S4` may repeat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SpecStage {
    #[default]
    S0IngestSpec,
    S1ClarifyBlockers,
    S2DecomposeAndTrace,
    S3ExecuteAndTrack,
    S4LeadSubtreeMerge,
    S5ProjectIntegrate,
    S6SpecAudit,
    S7CloseoutArchive,
    /// Closeout finished; nothing is left to do.
    Done,
    /// A stage this build does not know (a row written by a newer one). The
    /// loop stops on it and never rewrites the row.
    #[serde(other)]
    Unknown,
}

impl SpecStage {
    /// The short name used in prompts and logs, such as `S6`.
    pub fn code(self) -> &'static str {
        match self {
            Self::S0IngestSpec => "S0",
            Self::S1ClarifyBlockers => "S1",
            Self::S2DecomposeAndTrace => "S2",
            Self::S3ExecuteAndTrack => "S3",
            Self::S4LeadSubtreeMerge => "S4",
            Self::S5ProjectIntegrate => "S5",
            Self::S6SpecAudit => "S6",
            Self::S7CloseoutArchive => "S7",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }
}

/// How much machinery a spec needs (plan P5), chosen at `S2`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionScale {
    /// One or two files, at most 150 lines, one worker and no Lead.
    DirectSingleAgent,
    /// Two to six disjoint tickets in one subsystem: up to 4 workers, no Lead,
    /// and `S4` is skipped.
    FlatSwarm,
    /// More than six tickets or two or more subsystems: up to 4 Leads.
    #[default]
    HierarchicalSwarm,
}

impl ExecutionScale {
    /// Most Leads this scale may create.
    pub fn max_leads(self) -> u8 {
        match self {
            Self::DirectSingleAgent | Self::FlatSwarm => 0,
            Self::HierarchicalSwarm => 4,
        }
    }

    /// Whether `S4` (the Lead subtree merge) runs.
    pub fn has_lead_merge(self) -> bool {
        self.max_leads() > 0
    }
}

/// One project's place in the loop. Everything a successor Manager needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrchestrationState {
    pub space_id: String,
    pub project_id: String,
    /// The artifact holding the spec, verbatim.
    pub spec_artifact_id: String,
    /// Hash of the spec text pinned at `S0`. A changed spec stops the run.
    pub spec_sha256: String,
    pub stage: SpecStage,
    /// `REQ-1..N`, as traced at `S2`.
    pub req_ids: Vec<String>,
    /// Chosen at `S2`. A state saved before this field existed runs fully
    /// hierarchical, the safe default.
    pub execution_scale: ExecutionScale,
    /// The one upfront decision sheet was raised (`S1`).
    pub decision_sheet_raised: bool,
    /// How many times `S3`/`S4` ran, counting the first pass.
    pub execution_rounds: u32,
    /// Remediation loops the audit has caused so far.
    pub audit_loops: u8,
    /// Gaps the last audit found, by `REQ` id and note, still to remediate.
    pub open_gaps: Vec<String>,
    /// Why the loop stopped, if it did. Cleared when it resumes.
    pub blocked: Option<String>,
    /// The "Ready to merge" hand-off raised at closeout.
    pub ready_handoff_id: Option<String>,
    /// The Manager stopped the driver. Nothing runs again until it calls
    /// `spec_loop` start; the loop never starts or resumes by itself.
    pub halted: bool,
    pub updated_at: i64,
}
