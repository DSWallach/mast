//! Collapse state for the Tracker tab's sections. Each section has its own
//! key and its own heading toggle, so collapsing one never moves another.
//! The user's choice, either way, is saved in `UiSettings::tracker_sections`
//! and survives a tab switch and a restart. A section the user never touched
//! shows its default, which is what the Tracker showed before the setting
//! existed.
use super::*;

/// The settings key of a lifecycle group's section.
pub(super) fn stage_section_key(stage: LifecycleStage) -> &'static str {
    match stage {
        LifecycleStage::NotStarted => "stage-not-started",
        LifecycleStage::Building => "stage-building",
        LifecycleStage::CodeReview => "stage-code-review",
        LifecycleStage::PrReview => "stage-pr-review",
        LifecycleStage::ReadyToMerge => "stage-ready-to-merge",
        LifecycleStage::Done => "stage-done",
    }
}

impl Shell {
    /// Whether the section is collapsed: the user's saved choice, else `default_collapsed`.
    pub(in crate::shell) fn tracker_section_collapsed(&self, key: &str, default_collapsed: bool) -> bool {
        self.settings.tracker_sections.get(key).copied().unwrap_or(default_collapsed)
    }

    pub(in crate::shell) fn toggle_tracker_section(&mut self, key: &str, default_collapsed: bool, cx: &mut Context<Self>) {
        let collapsed = self.tracker_section_collapsed(key, default_collapsed);
        self.settings.tracker_sections.insert(key.to_owned(), !collapsed);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Whether a Tracker section is open: the user's saved choice, else its default.
    pub(super) fn tracker_section_open(&self, key: &str, default_collapsed: bool) -> bool {
        !self.tracker_section_collapsed(key, default_collapsed)
    }

    /// Whether the Needs You section is open. It is forced open while anything
    /// needs an answer, whatever was saved; otherwise the saved choice, default open.
    pub(in crate::shell) fn tracker_attention_open(&self, needs_answer: bool) -> bool {
        needs_answer || self.tracker_section_open(super::ATTENTION_SECTION, false)
    }

    /// A Tracker section: a `detail_section` whose header keeps the section's
    /// `tracker-section-{key}` selector and whose open state is the saved
    /// `tracker_sections` entry. `pinned` rows stay visible while the section is
    /// closed (shown just below the header) and lead the body while it is open.
    /// `body` is only used while open, so callers build it only then.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tracker_section(
        &self,
        key: &'static str,
        label: &'static str,
        summary: Vec<SummaryChip>,
        default_collapsed: bool,
        pinned: Vec<AnyElement>,
        body: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let open = self.tracker_section_open(key, default_collapsed);
        self.tracker_section_with_state(key, label, None, summary, open, false, default_collapsed, pinned, body, theme, cx)
    }

    /// [`Self::tracker_section`] whose header keeps a selector other than `tracker-section-{key}`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tracker_section_with_selector(
        &self,
        key: &'static str,
        label: &'static str,
        header_selector: &'static str,
        summary: Vec<SummaryChip>,
        default_collapsed: bool,
        pinned: Vec<AnyElement>,
        body: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let open = self.tracker_section_open(key, default_collapsed);
        self.tracker_section_with_state(key, label, Some(header_selector), summary, open, false, default_collapsed, pinned, body, theme, cx)
    }

    /// [`Self::tracker_section`] with the open state decided by the caller. While
    /// `forced_open` the header does not toggle and nothing is saved.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tracker_section_with_state(
        &self,
        key: &'static str,
        label: &'static str,
        header_selector: Option<&'static str>,
        summary: Vec<SummaryChip>,
        open: bool,
        forced_open: bool,
        default_collapsed: bool,
        pinned: Vec<AnyElement>,
        body: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (inside, outside) = if open { (pinned.into_iter().chain(body).collect::<Vec<_>>(), Vec::new()) } else { (Vec::new(), pinned) };
        let gap = px(Theme::SPACE_XS);
        let section = crate::components::detail_section_with_header(
            key,
            Some(match header_selector {
                Some(selector) => SharedString::from(selector),
                None => SharedString::from(format!("tracker-section-{key}")),
            }),
            label,
            summary,
            open,
            cx.listener(move |this, _, _, cx| {
                if !forced_open {
                    this.toggle_tracker_section(key, default_collapsed, cx);
                }
            }),
            move || div().flex().flex_col().gap(gap).children(inside).into_any_element(),
            theme,
        );
        div().flex().flex_col().gap(gap).child(section).children(outside)
    }
}
