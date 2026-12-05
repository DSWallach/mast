//! The contents rail's index sections (R18, mockup 09): under the section
//! list, the plan's questions and the comments, and in Guided the revisions
//! and where the artifact is stored. The rail sits on the right of the
//! document on the page background behind a border; Compact folds it away.
use gpui::{AnyElement, SharedString, div, prelude::*, px};
use mast_proto::ArtifactView;
use mast_proto::PlanQuestionStatus;

use super::ArtifactTab;
use crate::artifacts::comments::CommentState;
use crate::theme::Theme;

/// Whether the rail is open: the toggle flips the layout's default, and
/// Compact (`pane_dock`) starts folded.
pub(super) fn rail_open(toggled_open: bool, fold_by_default: bool) -> bool {
    toggled_open != fold_by_default
}

/// A rail row's text: the first line, cut to `max` characters.
pub(super) fn short_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        return line.to_string();
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// A Guided revision row: `rev 3 · 2h · agent · note` (the note cut to 20
/// characters). A revision with no time (`at` 0, stored before revisions
/// carried one) leaves the age out.
pub(super) fn revision_line(revision: &mast_proto::ArtifactRevision, now: i64) -> String {
    let mut parts = vec![format!("rev {}", revision.id)];
    if revision.at > 0 {
        parts.push(crate::artifacts::model::age_label(now, revision.at));
    }
    parts.push(
        match revision.by.kind {
            mast_proto::WorkOutlineActorKind::User => "you",
            mast_proto::WorkOutlineActorKind::Agent => "agent",
            mast_proto::WorkOutlineActorKind::System => "Mast",
        }
        .to_string(),
    );
    let note = short_line(&revision.note, 20);
    if !note.is_empty() {
        parts.push(note);
    }
    parts.join(" · ")
}

impl ArtifactTab {
    /// Questions, Comments and (Guided) Revisions and Stored, for the rail.
    pub(super) fn rail_extras(
        &mut self,
        artifact: &ArtifactView,
        theme: &Theme,
        cx: &mut gpui::Context<Self>,
    ) -> Vec<AnyElement> {
        let guided = theme.ui_style.behavior.detail_columns;
        let header = |label: &'static str| {
            crate::components::table_parts::rail_label(theme)
                .child(label)
                .into_any_element()
        };
        let row = |selector: String,
                   text: String,
                   mark: Option<(&'static str, gpui::Hsla)>,
                   muted: bool| {
            div()
                .debug_selector(move || selector.clone())
                .px(px(8.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                .text_color(if muted {
                    theme.text_faint
                } else {
                    theme.text_muted
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(SharedString::from(text)),
                )
                .children(
                    mark.map(|(glyph, color)| div().flex_none().text_color(color).child(glyph)),
                )
        };
        let mut out = Vec::new();
        let questions = self.plan_questions(artifact.kind);
        if !questions.is_empty() {
            out.push(header("Questions"));
            for question in &questions {
                let open = question.status == PlanQuestionStatus::Open;
                let mark = (open && question.blocking).then_some(("!", theme.danger));
                let selector = format!("artifact-rail-question-{}", question.id);
                let id = question.id.clone();
                out.push(
                    row(
                        selector.clone(),
                        format!("{} {}", question.id, short_line(&question.text, 28)),
                        mark,
                        !open,
                    )
                    .id(SharedString::from(selector))
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.text))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.goto_question(&id, window, cx)),
                    )
                    .into_any_element(),
                );
            }
        }
        let comments = self.comment_rows(artifact);
        if !comments.is_empty() {
            out.push(header("Comments"));
            for comment in &comments {
                let state = match comment.state {
                    CommentState::Open => None,
                    CommentState::Outdated => Some(("outdated", theme.warning)),
                    CommentState::Resolved => Some(("addressed", theme.text_faint)),
                };
                let selector = format!("artifact-rail-comment-{}", comment.comment.id);
                let id = comment.comment.id.clone();
                let quote = Some(comment.comment.anchor.exact.clone())
                    .filter(|exact| !exact.trim().is_empty())
                    .unwrap_or_else(|| comment.comment.quote.clone());
                out.push(
                    row(
                        selector.clone(),
                        short_line(&comment.comment.text, 28),
                        state,
                        comment.state == CommentState::Resolved,
                    )
                    .id(SharedString::from(selector))
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.text))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.focus_comment(&id, cx);
                        this.goto_comment_quote(&quote, cx);
                        this.focus_document(window, cx);
                    }))
                    .into_any_element(),
                );
            }
        }
        if guided {
            if !artifact.revisions.is_empty() {
                out.push(header("Revisions"));
                let now = crate::artifacts::model::now_ms();
                for revision in artifact.revisions.iter().take(5) {
                    let text = revision_line(revision, now);
                    out.push(
                        row(
                            format!("artifact-rail-revision-{}", revision.id),
                            text,
                            None,
                            revision.id != artifact.current_revision,
                        )
                        .into_any_element(),
                    );
                }
            }
            out.push(header("Stored"));
            out.push(
                crate::components::table_parts::rail_note(theme)
                    .debug_selector(|| "artifact-rail-stored".into())
                    .child(SharedString::from(format!(
                        "{} · not in git",
                        artifact.stored_path
                    )))
                    .into_any_element(),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_rows_carry_age_and_author() {
        let mut revision = mast_proto::ArtifactRevision {
            id: 3,
            note: "Tighten the rollout section".into(),
            at: 1_000_000,
            ..Default::default()
        };
        revision.by.kind = mast_proto::WorkOutlineActorKind::Agent;
        assert_eq!(
            revision_line(&revision, 1_000_000 + 2 * 3_600_000),
            "rev 3 · 2h · agent · Tighten the rollout…"
        );
        revision.at = 0;
        revision.note.clear();
        revision.by.kind = mast_proto::WorkOutlineActorKind::User;
        assert_eq!(revision_line(&revision, 5), "rev 3 · you");
    }

    #[test]
    fn compact_starts_folded_and_the_toggle_flips_it() {
        assert!(rail_open(true, false));
        assert!(!rail_open(false, false));
        assert!(!rail_open(true, true));
        assert!(rail_open(false, true));
    }

    #[test]
    fn rail_rows_keep_the_first_line_and_cut_long_text() {
        assert_eq!(short_line("Which density?\nmore", 28), "Which density?");
        assert_eq!(short_line("abcdefghij", 5), "abcd…");
        assert_eq!(short_line("", 5), "");
    }
}
