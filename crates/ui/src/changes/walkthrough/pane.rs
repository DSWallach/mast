//! The review pane (R17, mockup 08): the walkthrough, agent review, checks
//! and your review beside the diff.
//!
//! Minimal and Guided put the pane on the right at [`PANE_WIDTH`] on the pane
//! fill, the diff (file list and hunks) on the page background to its left.
//! Compact (`StyleBehavior::pane_dock`, D-70) makes the pane the main window
//! with the diff docked under it at [`DOCK_HEIGHT`]; ⌘J expands the dock and
//! esc or Close shuts the pane so the diff gets the window back.
use super::{Theme, Walkthrough};
use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};
use mast_proto::{ReviewDraft, ReviewRisk, ReviewStep};

/// The review pane's width beside the diff (mockup `.rp`).
pub(super) const PANE_WIDTH: f32 = 380.0;
/// The docked diff's height in Compact (mockup `.main.dock`).
pub(super) const DOCK_HEIGHT: f32 = 188.0;

/// Below this page width (the review in the right sidebar, about 650 px)
/// the side pane would leave the diff under 380 px, so the pane stacks above
/// the diff instead: the pane plus the narrowest useful diff.
pub(super) const STACK_BELOW: f32 = PANE_WIDTH * 2.0;
/// The stacked pane's share of the page height.
const STACKED_PANE_SHARE: f32 = 0.45;

/// Whether a page this wide stacks the pane above the diff (`0.0`: not
/// measured yet, so the side layout).
pub(super) fn stacks(width: f32) -> bool {
    width > 0.0 && width < STACK_BELOW
}

/// The pane's own state: whether Close shut it, whether ⌘J expanded the
/// Compact dock, and the page width the last paint measured.
#[derive(Debug, Clone, Default)]
pub(super) struct PaneState {
    pub(super) closed: bool,
    pub(super) dock: crate::pane_dock::PaneDock,
    pub(super) page_width: std::rc::Rc<std::cell::Cell<f32>>,
}

/// The steps the pane lists: every step, or (Compact) only the current one.
pub(super) fn listed_steps(
    len: usize,
    selected: usize,
    current_only: bool,
) -> std::ops::Range<usize> {
    if len == 0 {
        return 0..0;
    }
    if current_only {
        let selected = selected.min(len - 1);
        selected..selected + 1
    } else {
        0..len
    }
}

/// Steps flagged medium or high risk.
pub(super) fn risk_count(steps: &[ReviewStep]) -> usize {
    steps
        .iter()
        .filter(|step| matches!(step.risk, ReviewRisk::Med | ReviewRisk::High))
        .count()
}

/// The risk chip's colour: warning when a step is flagged, the muted chip
/// at 0 risks.
pub(super) fn risk_tone(count: usize, warning: gpui::Hsla) -> Option<gpui::Hsla> {
    (count > 0).then_some(warning)
}

/// A section chip: `5 steps` with words (Guided), `5` otherwise.
pub(super) fn count_label(count: usize, singular: &str, plural: &str, words: bool) -> String {
    if !words {
        return count.to_string();
    }
    format!("{count} {}", if count == 1 { singular } else { plural })
}

/// Where a draft sits: the file's name and its first line (`rows.rs:260`).
pub(super) fn draft_place(draft: &ReviewDraft) -> String {
    let file = draft
        .anchor
        .file
        .rsplit('/')
        .next()
        .unwrap_or(&draft.anchor.file);
    format!("{file}:{}", draft.anchor.start_line)
}

/// The stale-head banner. Guided adds what the re-anchoring means.
pub(super) fn stale_text(review_head: &str, head: &str, detail: bool) -> String {
    let before: String = review_head.chars().take(7).collect();
    let after: String = head.chars().take(7).collect();
    if detail {
        format!(
            "Head moved to {after} since this walkthrough (was {before}). Steps are matched to the new head; hunks that no longer match are listed under Not in the tour."
        )
    } else {
        format!("Head moved {before} → {after}")
    }
}

impl Walkthrough {
    /// Whether ⌘J and esc belong to the review's own dock (Compact, pane open).
    pub(crate) fn dock_owns_keys(&self, cx: &gpui::App) -> bool {
        crate::pane_dock::owns_keys(
            crate::ui_style::current(cx).behavior.pane_dock,
            !self.pane.closed,
        )
    }

    /// Whether esc closes the pane: it is open, in any layout (its Close
    /// button shows the esc chip everywhere).
    pub(crate) fn esc_closes_pane(&self) -> bool {
        !self.pane.closed
    }

    /// ⌘J and the dock header's control.
    pub(crate) fn toggle_dock(&mut self, cx: &mut Context<Self>) {
        if self
            .pane
            .dock
            .apply(crate::pane_dock::DockEvent::ToggleExpand, !self.pane.closed)
        {
            cx.notify();
        }
    }

    /// esc or Close: the diff gets the window back.
    pub(crate) fn close_pane(&mut self, cx: &mut Context<Self>) {
        self.pane.closed = true;
        self.pane
            .dock
            .apply(crate::pane_dock::DockEvent::PaneClosed, false);
        cx.notify();
    }

    pub(super) fn open_pane(&mut self, cx: &mut Context<Self>) {
        self.pane.closed = false;
        self.pane
            .dock
            .apply(crate::pane_dock::DockEvent::PaneOpened, true);
        cx.notify();
    }

    /// The pane's header: Review, the target and Close.
    pub(super) fn pane_header(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("review-pane-header")
            .flex_none()
            .h(px(36.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Review"),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.text_muted)
                    .child(SharedString::from(self.review.label.clone())),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("review-pane-close")
                    .debug_selector(|| "review-pane-close".into())
                    .child(crate::components::dock_parts::pane_close(theme))
                    .on_click(cx.listener(|this, _, _, cx| this.close_pane(cx))),
            )
            .into_any_element()
    }

    /// Agent review, Checks and Your review, under the walkthrough.
    pub(super) fn review_sections(&self, drafts: &[ReviewDraft], theme: &Theme, cx: &gpui::App) -> Vec<AnyElement> {
        let words = theme.ui_style.behavior.detail_columns;
        let empty = |selector: &'static str, text: &'static str| {
            div()
                .debug_selector(move || selector.into())
                .text_color(theme.text_muted)
                .child(text)
                .into_any_element()
        };
        let header = |label: &'static str, chip: Option<String>| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                .text_color(theme.text_faint)
                .child(label)
                .children(chip.map(|chip| crate::components::table_parts::chip(theme, chip, None)))
                .into_any_element()
        };
        let mut sections = vec![
            // Data gap: the engine doesn't send the cross-family reviewer's
            // verdict or findings to this page.
            header("Agent review", None),
        ];
        sections.extend(crate::components::explainer(&crate::guided_help::REVIEW_AGENT, theme, cx));
        sections.extend([
            empty("review-agent-empty", "No agent review is shown here yet."),
            // Data gap: no CI or build check results reach the review page.
            header("Checks", None),
            empty("review-checks-empty", "No checks are shown here yet."),
            header(
                "Your review",
                Some(count_label(drafts.len(), "draft", "drafts", words)),
            ),
        ]);
        if drafts.is_empty() {
            sections.push(empty(
                "review-drafts-empty",
                "No drafts. Comments you write on the diff stay here until you submit.",
            ));
        } else {
            sections.push(
                div()
                    .id("review-drafts")
                    .debug_selector(|| "review-drafts".into())
                    .flex()
                    .flex_wrap()
                    .gap(px(4.0))
                    .children(drafts.iter().map(|draft| {
                        crate::components::table_parts::chip(theme, draft_place(draft), None)
                    }))
                    .into_any_element(),
            );
        }
        if words {
            sections.push(
                div()
                    .text_color(theme.text_faint)
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .child(format!(
                        "Submit review… in the diff toolbar posts the drafts as one review against head {}. Nothing reaches GitHub until then.",
                        self.review.head.chars().take(7).collect::<String>()
                    ))
                    .into_any_element(),
            );
        }
        sections
    }

    /// An invisible layer that records the page width while it paints and
    /// repaints when it changes, so a narrow page can stack the pane. Every
    /// layout draws it (closed, docked and with no diff too), so the width
    /// stays current when the pane opens or undocks.
    fn page_width_probe(&self, cx: &mut Context<Self>) -> AnyElement {
        let measured = self.pane.page_width.clone();
        let view = cx.entity_id();
        gpui::canvas(
            move |bounds, _, cx| {
                let width = f32::from(bounds.size.width);
                if (measured.get() - width).abs() >= 1.0 {
                    measured.set(width);
                    cx.notify(view);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    /// The page: diff beside the pane, the pane above the diff when the page
    /// is narrow, or (Compact) the pane over the docked diff.
    pub(super) fn layout(
        &self,
        diff: Option<AnyElement>,
        pane: AnyElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let behavior = theme.ui_style.behavior;
        let Some(diff) = diff else {
            // No diff loaded: the pane is the page.
            return div()
                .size_full()
                .relative()
                .child(self.page_width_probe(cx))
                .child(pane)
                .into_any_element();
        };
        if self.pane.closed {
            let reopen = div()
                .id("review-pane-open")
                .debug_selector(|| "review-pane-open".into())
                .flex_none()
                .h(px(28.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_color(theme.text_muted)
                .border_b_1()
                .border_color(theme.border)
                .child("▸ Review")
                .on_click(cx.listener(|this, _, _, cx| this.open_pane(cx)));
            return div()
                .size_full()
                .relative()
                .flex()
                .flex_col()
                .child(self.page_width_probe(cx))
                .child(reopen)
                .child(div().flex_1().min_h_0().child(diff))
                .into_any_element();
        }
        let split = self.pane.dock.layout(behavior.pane_dock, true);
        if !split.is_docked() && self.pane.page_width.get() <= 0.0 {
            // Not measured yet (the first paint): only the probe, so a
            // narrow page never flashes the side layout before it stacks.
            return div()
                .size_full()
                .relative()
                .child(self.page_width_probe(cx))
                .into_any_element();
        }
        if !split.is_docked() && stacks(self.pane.page_width.get()) {
            // Narrow (the right sidebar): the pane above the diff, so the
            // diff keeps the full width.
            return div()
                .size_full()
                .relative()
                .flex()
                .flex_col()
                .child(self.page_width_probe(cx))
                .child(
                    div()
                        .id("review-pane")
                        .debug_selector(|| "review-pane".into())
                        .flex_none()
                        .w_full()
                        .h(gpui::relative(STACKED_PANE_SHARE))
                        .border_b_1()
                        .border_color(theme.border)
                        .when(behavior.pane_fill, |el| el.bg(theme.pane_bg()))
                        .child(pane),
                )
                .child(div().flex_1().min_h_0().w_full().child(diff))
                .into_any_element();
        }
        if !split.is_docked() {
            return div()
                .size_full()
                .relative()
                .flex()
                .child(self.page_width_probe(cx))
                .child(div().flex_1().min_w_0().h_full().child(diff))
                .child(
                    div()
                        .id("review-pane")
                        .debug_selector(|| "review-pane".into())
                        .flex_none()
                        .w(px(PANE_WIDTH))
                        .h_full()
                        .border_l_1()
                        .border_color(theme.border)
                        .when(behavior.pane_fill, |el| el.bg(theme.pane_bg()))
                        .child(pane),
                )
                .into_any_element();
        }
        let expanded = split == crate::pane_dock::DockLayout::Expanded;
        let key: SharedString = "⌘J".into();
        let control =
            crate::components::dock_parts::dock_expand_control(theme, "Diff", key, expanded)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_dock(cx)));
        let dock = div()
            .id("review-diff-dock")
            .debug_selector(|| "review-diff-dock".into())
            .w_full()
            .flex()
            .flex_col()
            .when(expanded, |el| el.flex_1().min_h_0())
            .when(!expanded, |el| el.flex_none().h(px(DOCK_HEIGHT)))
            .child(crate::components::dock_parts::dock_header(
                theme,
                control,
                SharedString::from(self.review.label.clone()),
            ))
            .child(div().flex_1().min_h_0().child(diff));
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .child(self.page_width_probe(cx))
            .when(!expanded, |el| {
                el.child(
                    div()
                        .id("review-pane")
                        .debug_selector(|| "review-pane".into())
                        .flex_1()
                        .min_h_0()
                        .child(pane),
                )
            })
            .child(dock)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_narrow_page_stacks_the_pane_above_the_diff() {
        assert!(!stacks(0.0), "unmeasured: the side layout");
        assert!(stacks(650.0), "the right sidebar stacks");
        assert!(
            !stacks(STACK_BELOW),
            "the diff keeps at least the pane's width beside it"
        );
        assert!(!stacks(1200.0));
    }

    fn step(risk: ReviewRisk) -> ReviewStep {
        serde_json::from_value(serde_json::json!({
            "id": "s", "title": "t", "file": "a.rs", "hunks": [],
            "what": "", "why": "", "risk": "low", "riskNote": "", "tags": []
        }))
        .map(|mut step: ReviewStep| {
            step.risk = risk;
            step
        })
        .unwrap()
    }

    #[test]
    fn compact_lists_only_the_current_step() {
        assert_eq!(listed_steps(5, 2, false), 0..5);
        assert_eq!(listed_steps(5, 2, true), 2..3);
        // A selection past the end clamps to the last step.
        assert_eq!(listed_steps(5, 9, true), 4..5);
        assert_eq!(listed_steps(0, 0, true), 0..0);
    }

    #[test]
    fn risks_count_medium_and_high_steps() {
        let steps = [
            step(ReviewRisk::None),
            step(ReviewRisk::Low),
            step(ReviewRisk::Med),
            step(ReviewRisk::High),
        ];
        assert_eq!(risk_count(&steps), 2);
    }

    #[test]
    fn the_risk_chip_is_muted_at_zero_risks() {
        let warning = gpui::hsla(0.1, 0.8, 0.5, 1.0);
        assert_eq!(risk_tone(0, warning), None);
        assert_eq!(risk_tone(2, warning), Some(warning));
    }

    #[test]
    fn chips_carry_words_only_in_guided() {
        assert_eq!(count_label(5, "step", "steps", true), "5 steps");
        assert_eq!(count_label(1, "draft", "drafts", true), "1 draft");
        assert_eq!(count_label(4, "draft", "drafts", false), "4");
    }

    #[test]
    fn a_draft_is_placed_by_file_name_and_line() {
        let draft: ReviewDraft = serde_json::from_value(serde_json::json!({
            "id": "d", "target": "pr:o/r#1",
            "anchor": {"file": "crates/ui/src/rows.rs", "side": "right", "startLine": 260, "endLine": 260},
            "body": "b", "source": "user", "createdAt": 0
        }))
        .unwrap();
        assert_eq!(draft_place(&draft), "rows.rs:260");
    }

    #[test]
    fn the_stale_banner_explains_re_anchoring_in_guided() {
        assert_eq!(
            stale_text("9f1e2c0aa", "a683ce9bb", false),
            "Head moved 9f1e2c0 → a683ce9"
        );
        let detail = stale_text("9f1e2c0aa", "a683ce9bb", true);
        assert!(detail.starts_with("Head moved to a683ce9 since this walkthrough (was 9f1e2c0)."));
        assert!(detail.contains("Not in the tour"));
    }
}
