//! Harness-neutral early compaction for autonomous worker and review runs.
//! The engine marks such a run (`AgentToolsInjection::autonomous_leaf`); each
//! adapter maps this threshold onto its own compaction setting.

/// Compact when a run has used this share of its configured context window.
const THRESHOLD_PERCENT: u64 = 85;

/// Tokens at which an autonomous run should compact, for its configured
/// window.
pub(crate) fn threshold_tokens(window: u64) -> u64 {
    window * THRESHOLD_PERCENT / 100
}
