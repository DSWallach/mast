//! The Item tab of the right pane: the same item Details the Overview shows,
//! laid out as stacked section cards for a 420px pane, the same for every
//! chat kind. It reuses every section renderer; only the frame, the order,
//! the role tree and the Pull requests section (the item's PRs and its
//! chats', D-161) differ. Also the instruction draft the tab shares with the
//! Overview page through `AppState`.
use super::*;
use crate::state::instruction_drafts::{DraftSync, SharedInstructionDraft, plan_draft_sync};
use crate::work_outline::section_state::DetailKind;

/// Section order of the tab, for the tests and the doc: title and status,
/// required actions, pull requests, plan and artifacts, description,
/// instructions, children, references, and coordination (roles) last.
#[cfg(test)]
pub(crate) const TAB_SECTION_ORDER: [&str; 9] = [
    "title-status",
    "required-actions",
    "pull-requests",
    "artifacts",
    "description",
    "instructions",
    "children",
    "references",
    "coordination",
];

impl WorkItemDetails {
    /// The tab's copy of the item Details, beside `chat_id`.
    pub(crate) fn new_embedded(
        state: Entity<AppState>,
        shell: WeakEntity<Shell>,
        space_id: String,
        item_id: String,
        chat_id: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut details = Self::new(state, shell, space_id, item_id, cx);
        details.embedded = true;
        details.role_chat_id = Some(chat_id);
        details
    }

    /// Replace the tab's pull requests; `true` when they changed.
    pub(crate) fn set_item_prs(&mut self, prs: Vec<mast_proto::PullRequestRef>) -> bool {
        if self.item_prs == prs {
            return false;
        }
        self.item_prs = prs;
        true
    }

    /// The Pull requests section: one live chip per PR of the item and its
    /// chats. Open by default; absent when there are none.
    fn render_item_prs_section(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.item_prs.is_empty() {
            return None;
        }
        let prs = self.item_prs.clone();
        let summary = prs
            .iter()
            .map(|pr| crate::components::SummaryChip::neutral(format!("#{}", pr.number)))
            .collect();
        Some(self.accordion_section("pull-requests", "Pull requests", summary, true, theme, cx, move |this, cx| {
            let shell = this.shell.clone();
            let entries: Vec<_> = {
                let state = this.state.read(cx);
                prs.iter().map(|pr| state.github.status(pr).cloned()).collect()
            };
            div()
                .debug_selector(|| "details-tab-prs".into())
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .children(prs.iter().zip(entries).map(|(pr, entry)| {
                    crate::github::chip::pr_chip(
                        format!("details-tab-pr-{}-{}-{}", pr.owner, pr.repo, pr.number),
                        pr,
                        entry.as_ref(),
                        Some(shell.clone()),
                        theme,
                    )
                }))
                .into_any_element()
        }))
    }

    /// Open an instruction editor holding `text` that differs from where it
    /// started (shell tests need a dirty draft).
    #[cfg(test)]
    pub(crate) fn start_dirty_instruction(&mut self, text: &str, cx: &mut Context<Self>) {
        self.instruction_draft = Some(InstructionDraft {
            instruction_id: None,
            original: String::new(),
            op: Default::default(),
        });
        self.set_instruction_text(text, cx);
        self.sync_shared_draft(cx);
    }

    pub(crate) fn is_embedded(&self) -> bool {
        self.embedded
    }

    /// Bring this surface level with the shared instruction draft: publish a
    /// new or edited local draft, adopt the other surface's, and follow an
    /// end (save, cancel, discard) on either side.
    pub(crate) fn sync_shared_draft(&mut self, cx: &mut Context<Self>) {
        if self.is_space_root() {
            return;
        }
        let local = self
            .instruction_draft
            .as_ref()
            .map(|_| self.instruction_input.read(cx).text().to_string());
        let shared = self.state.read(cx).instruction_draft(&self.space_id, &self.item_id).cloned();
        match plan_draft_sync(local.as_deref(), shared.as_ref(), self.draft_seen.as_deref()) {
            DraftSync::Nothing => {}
            DraftSync::Write => {
                let (Some(draft), Some(text)) = (self.instruction_draft.as_ref(), local) else {
                    return;
                };
                let shared = SharedInstructionDraft {
                    instruction_id: draft.instruction_id.clone(),
                    original: draft.original.clone(),
                    text: text.clone(),
                };
                let (space, item) = (self.space_id.clone(), self.item_id.clone());
                self.state.update(cx, |state, _| state.set_instruction_draft(&space, &item, shared));
                self.draft_seen = Some(text);
            }
            DraftSync::Adopt => {
                let Some(shared) = shared else { return };
                match self.instruction_draft.as_mut() {
                    Some(draft) => {
                        draft.instruction_id = shared.instruction_id.clone();
                        draft.original = shared.original.clone();
                    }
                    None => {
                        self.instruction_draft = Some(InstructionDraft {
                            instruction_id: shared.instruction_id.clone(),
                            original: shared.original.clone(),
                            op: Default::default(),
                        });
                        self.reveal_section("instructions", cx);
                    }
                }
                self.instruction_input.update(cx, |input, cx| input.set_text(shared.text.clone(), cx));
                self.draft_seen = Some(shared.text);
            }
            DraftSync::Clear => self.clear_shared_draft(cx),
            DraftSync::Drop => {
                self.instruction_draft = None;
                self.draft_seen = None;
            }
        }
    }

    /// The instruction draft ended on this side: end it for the other too.
    pub(super) fn clear_shared_draft(&mut self, cx: &mut Context<Self>) {
        let (space, item) = (self.space_id.clone(), self.item_id.clone());
        self.state.update(cx, |state, _| state.clear_instruction_draft(&space, &item));
        self.draft_seen = None;
    }

    /// The tab body: a header card (title, status chips, actions and "Open
    /// item page"), then the sections in the tab's order. No close button,
    /// breadcrumb, role strip (D-68) or footer: the tab is sticky, and Archive
    /// stays on the Overview page.
    pub(super) fn render_details_tab(
        &mut self,
        frame: gpui::Stateful<gpui::Div>,
        item: &WorkItemView,
        snapshot: &Arc<WorkOutlineSnapshot>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let _ = window;
        let title = self.render_title(item, theme, cx);
        let chips = self.render_header_chips(item, snapshot, theme, cx);
        let actions = self.render_action_bar(item, snapshot, theme, cx);
        let (space_id, item_id) = (self.space_id.clone(), item.id.clone());
        let open_page = crate::work_outline::hints::details_button("details-tab-open-item", "Open item page", theme)
            .debug_selector(|| "details-tab-open-item".into())
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(DetailsEvent::OpenItem { space_id: space_id.clone(), item_id: item_id.clone() })
            }));
        let header = div()
            .id("details-tab-header")
            .debug_selector(|| "details-tab-header".into())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .min_w_0()
            .child(title)
            .child(chips)
            .child(actions)
            .child(div().flex().child(open_page));
        let nodes = self.prepare_tab_attention(item, snapshot, cx);
        let coordination = self.render_coordination_item(&nodes, theme, cx);
        // Required Actions first, under the header; the role tree last.
        let sections = vec![
            self.render_required_actions_section(snapshot, theme, cx),
            self.render_item_prs_section(theme, cx),
            self.render_manager_section(snapshot, theme, cx),
            self.render_artifacts_section(item, snapshot, theme, cx),
            self.render_description_section(item, snapshot, theme, cx),
            self.render_instructions_section(Some(item), snapshot, theme, cx),
            self.render_effective_section(item, snapshot, theme, cx),
            self.render_items_section(item, snapshot, theme, cx),
            self.render_references_section(item, snapshot, theme, cx),
            coordination,
        ];
        let error = self.error.clone();
        frame.child(
            crate::components::outline_details_body(theme)
                .child(header)
                .children(crate::components::explainer(&crate::guided_help::ITEM_PANE, theme, cx))
                .children(sections.into_iter().flatten())
                .when_some(error, |el, error| {
                    el.child(
                        crate::components::outline_detail_text(error, 11.0, theme.warning, theme)
                            .debug_selector(|| "work-item-details-error".into()),
                    )
                }),
        )
    }
}

/// How an accordion item looks: its icon and the colour of its badge.
#[derive(Clone, Copy)]
enum SectionTone {
    Info,
    Danger,
    Warning,
    Success,
    Muted,
    Accent,
    Role(mast_theme::RoleColorKey),
}

/// Icon and badge colour per section id (Details C). A section not listed
/// takes the document icon in the muted tone.
const SECTION_LOOKS: &[(&str, &str, SectionTone)] = &[
    ("coordination", crate::icons::FILE_TREE, SectionTone::Role(mast_theme::RoleColorKey::Coordinator)),
    ("manager", crate::icons::BOT, SectionTone::Role(mast_theme::RoleColorKey::ProjectManager)),
    ("required-actions", crate::icons::BELL, SectionTone::Danger),
    ("pull-requests", crate::icons::PULL_REQUEST, SectionTone::Info),
    ("artifacts", crate::icons::PAPERCLIP, SectionTone::Warning),
    ("description", crate::icons::DOCUMENT, SectionTone::Muted),
    ("instructions", crate::icons::PEN, SectionTone::Accent),
    ("effective", crate::icons::CHECKLIST, SectionTone::Accent),
    ("items", crate::icons::LIST, SectionTone::Success),
    ("references", crate::icons::GLOBAL, SectionTone::Info),
    ("space-manager-projects", crate::icons::FOLDER, SectionTone::Role(mast_theme::RoleColorKey::SpaceManager)),
    ("space-manager-instructions", crate::icons::SHIELD, SectionTone::Role(mast_theme::RoleColorKey::SpaceManager)),
];

/// Every accordion section the tab can draw. Expand all and Collapse all
/// set each one; a section this item lacks keeps an unused entry.
const TAB_ACCORDION: &[&str] = &[
    "required-actions",
    "pull-requests",
    "manager",
    "directives",
    "proposals",
    "artifacts",
    "description",
    "space-manager-instructions",
    "instructions",
    "effective",
    "items",
    "references",
    "space-manager-projects",
    "coordination",
];

/// The tab sections whose attention changes episode by episode, so their
/// folds are stored per episode and pruned.
const TAB_EPISODIC: &[&str] = &["coordination", "items", "required-actions"];

/// An accordion header: the gap between its parts, its vertical padding, its
/// icon badge and the badge's icon, and the chevron.
const HEAD_GAP: f32 = 10.0;
const HEAD_PAD_Y: f32 = 9.0;
const BADGE_SIZE: f32 = 28.0;
const BADGE_ICON_SIZE: f32 = 14.0;
const CHEVRON_SIZE: f32 = 12.0;
/// Vertical padding of an open section's body.
const BODY_PAD_Y: f32 = 10.0;

/// Sections whose forcing rule is an open editor or draft rather than
/// attention: they stay open, and cannot be folded, while it lasts.
const HELD_OPEN_WHEN_FORCED: &[&str] =
    &["instructions", "description", "references", "container-template", "project", "approval-rules"];

fn section_look(id: &str) -> (&'static str, SectionTone) {
    SECTION_LOOKS
        .iter()
        .find(|(look_id, _, _)| *look_id == id)
        .map_or((crate::icons::DOCUMENT, SectionTone::Muted), |(_, icon, tone)| (*icon, *tone))
}

fn tone_colour(tone: SectionTone, theme: &Theme) -> gpui::Hsla {
    match tone {
        SectionTone::Info => theme.accent,
        SectionTone::Danger => theme.danger,
        SectionTone::Warning => theme.warning,
        SectionTone::Success => theme.success,
        SectionTone::Muted => theme.text_muted,
        SectionTone::Accent => theme.accent,
        SectionTone::Role(key) => Some(theme.role_strip(key)).filter(|c| c.a > 0.0).unwrap_or(theme.accent),
    }
}

/// The stored-choice id of a tab section on one item. A section that needs
/// attention keys its choice by the attention episode, a hash of what needs
/// attention (`tab_episodes`, or the open requests): closing it while calm
/// does not hide a blocker, closing a blocker keeps it closed while that
/// episode lasts, and a later blocker or request is a new episode, so it
/// opens again even if the earlier one ended while the tab was elsewhere.
pub(crate) fn tab_section_key(item_id: &str, id: &str, episode: Option<u64>) -> String {
    match episode {
        Some(episode) => format!("tab/{item_id}/{id}/attention/{episode:016x}"),
        None => format!("tab/{item_id}/{id}"),
    }
}

/// FNV-1a over `parts`: a hash that stays the same across builds, since the
/// episode it names is stored on disk.
fn episode_hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain([0xff]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// The attention episode of each section in `tab_attention`: which roles need
/// attention and why, or which children wait on the user.
pub(crate) fn tab_episodes(
    item: &WorkItemView,
    snapshot: &WorkOutlineSnapshot,
    nodes: &[super::role_tree_section::RoleTreeNode],
) -> HashMap<&'static str, u64> {
    let roles: Vec<String> = nodes
        .iter()
        .filter(|node| node.needs_attention() || node.review_due())
        .map(|node| {
            let who = node.chat_id.as_deref().unwrap_or(&node.title);
            format!("{}:{who}:{}:{}", node.role.slug(), node.state, node.blockers)
        })
        .collect();
    let mut waiting: Vec<&str> = item
        .child_ids
        .iter()
        .filter_map(|id| snapshot.item(id))
        .filter(|child| {
            child.archived_at.is_none()
                && (child.rollup.unresolved_user_action_count > 0
                    || child.effective_status == mast_proto::WorkItemEffectiveStatus::UserActionRequired)
        })
        .map(|child| child.id.as_str())
        .collect();
    waiting.sort_unstable();
    HashMap::from([
        ("coordination", episode_hash(roles.iter().map(String::as_str))),
        ("items", episode_hash(waiting)),
    ])
}

/// The tab's sections that need attention from the item and its role tree:
/// coordination when a role is blocked, failing or holds blockers, or a
/// review is due; items when a child waits on the user. Required actions and
/// drafts open through their renderers' own forcing rule.
pub(crate) fn tab_attention(
    item: &WorkItemView,
    snapshot: &WorkOutlineSnapshot,
    nodes: &[super::role_tree_section::RoleTreeNode],
) -> HashSet<&'static str> {
    let mut attention = HashSet::new();
    if nodes.iter().any(|node| node.needs_attention() || node.review_due()) {
        attention.insert("coordination");
    }
    let child_waits = item.child_ids.iter().filter_map(|id| snapshot.item(id)).any(|child| {
        child.archived_at.is_none()
            && (child.rollup.unresolved_user_action_count > 0
                || child.effective_status == mast_proto::WorkItemEffectiveStatus::UserActionRequired)
    });
    if child_waits {
        attention.insert("items");
    }
    attention
}

impl WorkItemDetails {
    fn tab_role_nodes(&self, snapshot: &WorkOutlineSnapshot, cx: &gpui::App) -> Vec<super::role_tree_section::RoleTreeNode> {
        super::role_tree_section::role_tree_nodes(
            snapshot,
            &self.item_id,
            &self.swarm.digests,
            &self.chats,
            &super::role_tree_section::launch_role_map(&self.state.read(cx).chats),
            self.role_chat_id.as_deref(),
        )
    }

    /// The Coordination item: the connector tree, summed up as the root
    /// role, the number of roles and their blockers when folded.
    pub(super) fn render_coordination_item(
        &mut self,
        nodes: &[super::role_tree_section::RoleTreeNode],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let root = nodes.first()?.role.label();
        let blockers: usize = nodes.iter().map(|node| node.blockers).sum();
        let failing = nodes.iter().filter(|node| node.needs_attention()).count();
        let mut summary = vec![
            crate::components::SummaryChip::neutral(root),
            crate::components::SummaryChip::neutral(format!(
                "{} role{}",
                nodes.len(),
                if nodes.len() == 1 { "" } else { "s" }
            )),
        ];
        if blockers > 0 {
            summary.push(crate::components::SummaryChip::new(
                format!("{blockers} blocker{}", if blockers == 1 { "" } else { "s" }),
                crate::components::SummaryTone::Attention,
            ));
        } else if failing > 0 {
            summary.push(crate::components::SummaryChip::new(
                format!("{failing} need{} you", if failing == 1 { "s" } else { "" }),
                crate::components::SummaryTone::Attention,
            ));
        }
        let nodes = nodes.to_vec();
        Some(self.accordion_section("coordination", "Coordination", summary, false, theme, cx, move |this, cx| {
            this.render_connector_tree(&nodes, theme, cx).unwrap_or_else(|| div().into_any_element())
        }))
    }

    /// Whether a tab section is open: held open by an editor, else the
    /// user's choice for this item, else open exactly when it needs attention.
    pub(crate) fn tab_section_open(&mut self, id: &str, forced_open: bool, cx: &Context<Self>) -> bool {
        if forced_open && HELD_OPEN_WHEN_FORCED.contains(&id) {
            return true;
        }
        let attention = forced_open || self.tab_attention.contains(id);
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let key = self.tab_key(id, forced_open, cx);
        self.sections.choice(DetailKind::Item, &key).unwrap_or(attention)
    }

    /// The key a tab section's choice lives under now: its attention
    /// episode's while it needs attention, else its calm key.
    fn tab_key(&self, id: &str, forced_open: bool, cx: &Context<Self>) -> String {
        let attention = forced_open || self.tab_attention.contains(id);
        tab_section_key(&self.item_id, id, attention.then(|| self.attention_episode(id, cx)))
    }

    /// Open a tab section for this session only (not stored), as
    /// `reveal_section` does on the Overview page.
    pub(super) fn reveal_tab_section(&mut self, id: &str, cx: &Context<Self>) {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let key = self.tab_key(id, self.forced_sections.contains(id), cx);
        self.sections.reveal(DetailKind::Item, &key);
    }

    /// Expand all or Collapse all on the tab: every accordion section of this
    /// item, under the keys the tab reads. The Overview page's folds stay.
    pub(super) fn set_all_tab_sections(&mut self, open: bool, cx: &mut Context<Self>) {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        for &id in TAB_ACCORDION {
            let forced = self.forced_sections.contains(id);
            if forced && HELD_OPEN_WHEN_FORCED.contains(&id) {
                continue;
            }
            if !open && self.tab_section_open(id, forced, cx) {
                self.collapse_nested(id, cx);
            }
            let key = self.tab_key(id, forced, cx);
            self.sections.set(DetailKind::Item, &key, open, dir.as_deref());
        }
        cx.notify();
    }

    /// Work out attention before any section renders (`section()` reads it to
    /// decide what opens), then prune past episodes' folds. Returns the role
    /// tree's nodes.
    pub(super) fn prepare_tab_attention(
        &mut self,
        item: &WorkItemView,
        snapshot: &Arc<WorkOutlineSnapshot>,
        cx: &mut Context<Self>,
    ) -> Vec<super::role_tree_section::RoleTreeNode> {
        let nodes = self.tab_role_nodes(snapshot, cx);
        self.tab_attention = tab_attention(item, snapshot, &nodes);
        self.tab_episode = tab_episodes(item, snapshot, &nodes);
        // The Required Actions episode is its open requests: feed the list
        // before pruning, or a fresh tab would prune the real episode's fold.
        self.feed_required_actions(snapshot, cx);
        self.prune_tab_episodes(item, snapshot, cx);
        nodes
    }

    /// Whether a section's episode inputs have loaded, so pruning is safe:
    /// Required Actions has open requests, coordination has its chats, items
    /// has every child in the snapshot.
    fn episode_inputs_loaded(
        &self,
        id: &str,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        cx: &Context<Self>,
    ) -> bool {
        match id {
            // An empty list is indistinguishable from requests not yet loaded.
            "required-actions" => !self.required_actions.read(cx).rows().open.is_empty(),
            "coordination" => !self.chats.is_empty(),
            "items" => item.child_ids.iter().all(|child| snapshot.item(child).is_some()),
            _ => false,
        }
    }

    /// Forget the stored folds of this item's attention episodes other than
    /// the current one, so they do not pile up in the section file; a calm
    /// section forgets them all. A section is pruned only once every input to
    /// its episode has loaded, never against an empty or unknown list, so a
    /// first render before the data arrives keeps the fold.
    fn prune_tab_episodes(&mut self, item: &WorkItemView, snapshot: &WorkOutlineSnapshot, cx: &Context<Self>) {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        for &id in TAB_EPISODIC {
            if !self.episode_inputs_loaded(id, item, snapshot, cx) {
                continue;
            }
            let prefix = format!("{}/attention/", tab_section_key(&self.item_id, id, None));
            // Calm with its inputs loaded: every episode is over, so the next
            // one opens even when it hashes the same as an earlier one.
            let keep = if id == "required-actions" || self.tab_attention.contains(id) {
                tab_section_key(&self.item_id, id, Some(self.attention_episode(id, cx)))
            } else {
                String::new()
            };
            self.sections.prune_prefix(DetailKind::Item, &prefix, &keep, dir.as_deref());
        }
    }

    /// The current attention episode of a tab section: the open requests for
    /// Required Actions, else what `tab_episodes` found this frame.
    fn attention_episode(&self, id: &str, cx: &Context<Self>) -> u64 {
        if id == "required-actions" {
            let rows = self.required_actions.read(cx).rows();
            let mut open: Vec<&str> = rows.open.iter().map(|row| row.request_id.as_str()).collect();
            open.sort_unstable();
            return episode_hash(open);
        }
        self.tab_episode.get(id).copied().unwrap_or(0)
    }

    /// Fold or unfold a tab section and remember it for this item.
    pub(crate) fn toggle_tab_section(&mut self, id: &'static str, forced_open: bool, cx: &mut Context<Self>) {
        if forced_open && HELD_OPEN_WHEN_FORCED.contains(&id) {
            return;
        }
        let open = self.tab_section_open(id, forced_open, cx);
        let key = self.tab_key(id, forced_open, cx);
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.set(DetailKind::Item, &key, !open, dir.as_deref());
        if open {
            self.collapse_nested(id, cx);
        }
        cx.notify();
    }

    /// One accordion item (Details C): a card whose header holds the
    /// section's icon badge, its title, a one-line summary while folded, any
    /// attention counts and a chevron; the body shows only while open. It
    /// keeps the `detail-section-{id}` selectors of the Overview's sections.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn accordion_section(
        &mut self,
        id: &'static str,
        title: &'static str,
        summary: Vec<crate::components::SummaryChip>,
        forced_open: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        body: impl FnOnce(&mut Self, &mut Context<Self>) -> AnyElement,
    ) -> AnyElement {
        let open = self.tab_section_open(id, forced_open, cx);
        // Nested sections fold when a forcing rule (a draft, an open request)
        // ends, as on the full page.
        self.note_forced_open(id, forced_open, open, cx);
        let built = open.then(|| body(self, cx));
        let (icon, tone) = section_look(id);
        let tone = tone_colour(tone, theme);
        let focus = self.section_focus.entry(id).or_insert_with(|| cx.focus_handle()).clone();
        let on_key = cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
            if crate::components::is_toggle_key(event) {
                cx.stop_propagation();
                this.toggle_tab_section(id, forced_open, cx);
            }
        });
        let line: Vec<String> = summary.iter().map(|chip| chip.label.to_string()).collect();
        // Screen readers (and the UI driver) read the header as one button:
        // its title, then its summary.
        let label = if line.is_empty() { title.to_owned() } else { format!("{title}: {}", line.join(", ")) };
        let counts: Vec<SharedString> = summary
            .iter()
            .filter(|chip| matches!(chip.tone, crate::components::SummaryTone::Attention))
            .map(|chip| chip.label.clone())
            .collect();
        let mut text = div().flex_1().min_w_0().flex().flex_col().gap(px(Theme::TEXT_STACK_GAP)).child(
            div()
                .text_size(crate::typography::ui_rems(crate::settings::widgets::ROW_TITLE_SIZE))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title),
        );
        if !open && !line.is_empty() {
            text = text.child(
                div()
                    .debug_selector(move || format!("detail-section-{id}-summary"))
                    .truncate()
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(line.join(" \u{b7} "))),
            );
        }
        let head = div()
            .id(SharedString::from(format!("detail-section-{id}-toggle")))
            .debug_selector(move || format!("detail-section-{id}-toggle"))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(HEAD_GAP))
            .px(px(Theme::SPACE_MD))
            .py(px(HEAD_PAD_Y))
            .cursor_pointer()
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(label))
            .hover(|el| el.bg(theme.element_hover))
            .track_focus(&focus)
            // The focus ring: the theme's focus border, inset so nothing moves.
            .focus_visible(|style| style.shadow(super::role_tree_section::focus_ring(theme)))
            .on_key_down(on_key)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_tab_section(id, forced_open, cx)))
            .child(
                div()
                    .flex_none()
                    .size(px(BADGE_SIZE))
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(tone.opacity(0.16))
                    .child(crate::icons::icon(icon).size(px(BADGE_ICON_SIZE)).text_color(tone)),
            )
            .child(text)
            .children(counts.into_iter().map(|label| {
                div()
                    .flex_none()
                    .px(px(Theme::SPACE_SM))
                    .py(px(Theme::TEXT_STACK_GAP))
                    .rounded_full()
                    .bg(tone.opacity(0.14))
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(tone)
                    .child(label)
            }))
            .child(
                crate::icons::icon(if open { crate::icons::ALT_ARROW_DOWN } else { crate::icons::ALT_ARROW_RIGHT })
                    .size(px(CHEVRON_SIZE))
                    .text_color(theme.text_muted),
            );
        div()
            .id(SharedString::from(format!("detail-section-{id}")))
            .debug_selector(move || format!("detail-section-{id}"))
            .flex()
            .flex_col()
            .flex_none()
            .overflow_hidden()
            .rounded(px(Theme::PANEL_RADIUS))
            .border_1()
            .border_color(if open { theme.accent.opacity(0.35) } else { theme.border })
            .bg(theme.surface_card)
            .child(head)
            .when_some(built, |el, built| {
                el.child(
                    div()
                        .debug_selector(move || format!("detail-section-{id}-body"))
                        .border_t_1()
                        .border_color(theme.border)
                        .px(px(Theme::SPACE_MD))
                        .py(px(BODY_PAD_Y))
                        .child(built),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "details_tab_tests.rs"]
mod tests;
