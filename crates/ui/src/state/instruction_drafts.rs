//! The instruction draft the Overview Details page and the right-pane Details
//! tab share, keyed by (space, item): typing in one shows in the other, and
//! ending the draft in one ends it in both.
use super::*;

/// One open instruction editor, as the two surfaces share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedInstructionDraft {
    /// `None` = a new instruction.
    pub instruction_id: Option<String>,
    /// The saved text the draft started from (dirty = `text` differs).
    pub original: String,
    pub text: String,
}

/// What one surface does to bring itself level with the shared store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DraftSync {
    Nothing,
    /// Publish the local draft.
    Write,
    /// Take the shared draft (and its text) as the local one.
    Adopt,
    /// The local draft ended: drop the shared one.
    Clear,
    /// The other surface ended the draft: drop the local one.
    Drop,
}

/// `local`: whether this surface has a draft and its text. `seen`: the text
/// this surface last saw in the store (`None` = it has not shared one).
pub(crate) fn plan_draft_sync(
    local: Option<&str>,
    shared: Option<&SharedInstructionDraft>,
    seen: Option<&str>,
) -> DraftSync {
    match (local, shared) {
        (None, None) => DraftSync::Nothing,
        (None, Some(_)) if seen.is_some() => DraftSync::Clear,
        (None, Some(_)) => DraftSync::Adopt,
        (Some(_), None) if seen.is_some() => DraftSync::Drop,
        (Some(_), None) => DraftSync::Write,
        (Some(text), Some(shared)) => {
            if seen != Some(text) {
                DraftSync::Write
            } else if shared.text != text {
                DraftSync::Adopt
            } else {
                DraftSync::Nothing
            }
        }
    }
}

impl AppState {
    pub(crate) fn instruction_draft(&self, space_id: &str, item_id: &str) -> Option<&SharedInstructionDraft> {
        self.instruction_drafts.get(&(space_id.to_owned(), item_id.to_owned()))
    }

    /// Publish a draft. Deliberately no notify: both surfaces re-render on
    /// their own edits, and a write during render must not loop.
    pub(crate) fn set_instruction_draft(&mut self, space_id: &str, item_id: &str, draft: SharedInstructionDraft) {
        self.instruction_drafts.insert((space_id.to_owned(), item_id.to_owned()), draft);
    }

    pub(crate) fn clear_instruction_draft(&mut self, space_id: &str, item_id: &str) {
        self.instruction_drafts.remove(&(space_id.to_owned(), item_id.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(text: &str) -> SharedInstructionDraft {
        SharedInstructionDraft { instruction_id: None, original: String::new(), text: text.into() }
    }

    #[test]
    fn a_new_local_draft_is_published_then_a_peer_adopts_it() {
        assert_eq!(plan_draft_sync(Some("a"), None, None), DraftSync::Write);
        assert_eq!(plan_draft_sync(None, Some(&shared("a")), None), DraftSync::Adopt);
    }

    #[test]
    fn typing_in_one_surface_shows_in_the_other() {
        // The tab typed "ab" (seen "a"): it writes. The overview, which saw "a", adopts "ab".
        assert_eq!(plan_draft_sync(Some("ab"), Some(&shared("a")), Some("a")), DraftSync::Write);
        assert_eq!(plan_draft_sync(Some("a"), Some(&shared("ab")), Some("a")), DraftSync::Adopt);
        assert_eq!(plan_draft_sync(Some("ab"), Some(&shared("ab")), Some("ab")), DraftSync::Nothing);
    }

    #[test]
    fn ending_the_draft_in_one_surface_ends_it_in_both() {
        assert_eq!(plan_draft_sync(None, Some(&shared("a")), Some("a")), DraftSync::Clear);
        assert_eq!(plan_draft_sync(Some("a"), None, Some("a")), DraftSync::Drop);
        assert_eq!(plan_draft_sync(None, None, Some("a")), DraftSync::Nothing);
    }
}
