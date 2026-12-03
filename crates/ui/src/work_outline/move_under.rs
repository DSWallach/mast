//! The "Move under…" pop-up's target model: the chats a row can be moved
//! under, grouped by project, with a filter and a keyboard cursor. Pure and
//! GUI-free; `shell::work_outline_menu_ui` renders it.

use crate::popover;

/// One chat the row can move under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MoveTarget {
    pub id: String,
    pub title: String,
    /// The project header the target is listed under.
    pub group: String,
    /// The row's present parent: shown, but greyed and not selectable.
    pub current: bool,
}

/// One line of the pop-up's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MoveRow {
    Header(String),
    /// An index into [`MoveUnder::targets`].
    Target(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MoveUnder {
    pub chat_id: String,
    targets: Vec<MoveTarget>,
    filter: String,
    /// Keyboard cursor: an index into `targets`, always an enabled, visible one.
    active: Option<usize>,
}

impl MoveUnder {
    /// Targets keep their given order within a project; projects keep the
    /// order they first appear in.
    pub(crate) fn new(chat_id: String, targets: Vec<MoveTarget>) -> Self {
        let mut groups: Vec<String> = Vec::new();
        for target in &targets {
            if !groups.contains(&target.group) {
                groups.push(target.group.clone());
            }
        }
        let mut grouped = Vec::with_capacity(targets.len());
        for group in &groups {
            grouped.extend(targets.iter().filter(|t| &t.group == group).cloned());
        }
        let mut model = Self {
            chat_id,
            targets: grouped,
            filter: String::new(),
            active: None,
        };
        model.reset_active();
        model
    }

    pub(crate) fn targets(&self) -> &[MoveTarget] {
        &self.targets
    }

    pub(crate) fn filter(&self) -> &str {
        &self.filter
    }

    pub(crate) fn active(&self) -> Option<usize> {
        self.active
    }

    /// Whether any target can actually be chosen (not just the current parent).
    pub(crate) fn has_choice(&self) -> bool {
        self.targets.iter().any(|t| !t.current)
    }

    /// Indices of the targets the filter keeps, in list order.
    fn visible(&self) -> Vec<usize> {
        (0..self.targets.len())
            .filter(|&ix| popover::match_rank(&self.filter, &self.targets[ix].title).is_some())
            .collect()
    }

    fn selectable(&self) -> Vec<usize> {
        self.visible()
            .into_iter()
            .filter(|&ix| !self.targets[ix].current)
            .collect()
    }

    /// Header and target lines, a header only above targets that survive the filter.
    pub(crate) fn rows(&self) -> Vec<MoveRow> {
        let mut rows = Vec::new();
        let mut last: Option<&str> = None;
        for ix in self.visible() {
            let group = self.targets[ix].group.as_str();
            if last != Some(group) {
                rows.push(MoveRow::Header(group.to_owned()));
                last = Some(group);
            }
            rows.push(MoveRow::Target(ix));
        }
        rows
    }

    fn reset_active(&mut self) {
        self.active = self.selectable().first().copied();
    }

    pub(crate) fn set_filter(&mut self, filter: &str) {
        self.filter = filter.to_owned();
        self.reset_active();
    }

    pub(crate) fn push_filter(&mut self, text: &str) {
        let next = format!("{}{text}", self.filter);
        self.set_filter(&next);
    }

    pub(crate) fn pop_filter(&mut self) {
        let mut next = self.filter.clone();
        next.pop();
        self.set_filter(&next);
    }

    /// Move the cursor over selectable targets only, wrapping.
    pub(crate) fn step(&mut self, delta: isize) {
        let selectable = self.selectable();
        let at = self
            .active
            .and_then(|a| selectable.iter().position(|&ix| ix == a));
        self.active = popover::menu_step(at, selectable.len(), delta).map(|pos| selectable[pos]);
    }

    /// Point the cursor at `ix` (a hover); disabled or filtered-out rows are ignored.
    pub(crate) fn hover(&mut self, ix: usize) {
        if self.selectable().contains(&ix) {
            self.active = Some(ix);
        }
    }

    pub(crate) fn selected(&self) -> Option<&MoveTarget> {
        self.active.and_then(|ix| self.targets.get(ix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(id: &str, title: &str, group: &str, current: bool) -> MoveTarget {
        MoveTarget {
            id: id.into(),
            title: title.into(),
            group: group.into(),
            current,
        }
    }

    fn model() -> MoveUnder {
        MoveUnder::new(
            "chat".into(),
            vec![
                target("a", "Alpha", "Masts", true),
                target("b", "Beta", "Personal", false),
                target("c", "Gamma", "Masts", false),
                target("d", "Delta", "Masts", false),
            ],
        )
    }

    fn titles(model: &MoveUnder) -> Vec<String> {
        model
            .rows()
            .into_iter()
            .map(|row| match row {
                MoveRow::Header(h) => format!("# {h}"),
                MoveRow::Target(ix) => model.targets()[ix].title.clone(),
            })
            .collect()
    }

    #[test]
    fn groups_by_project_in_first_seen_order() {
        assert_eq!(
            titles(&model()),
            ["# Masts", "Alpha", "Gamma", "Delta", "# Personal", "Beta"]
        );
    }

    #[test]
    fn current_parent_is_listed_but_never_selected() {
        let mut m = model();
        assert_eq!(m.selected().map(|t| t.id.as_str()), Some("c"));
        assert!(m.targets()[0].current);
        for _ in 0..8 {
            m.step(1);
            assert_ne!(m.selected().map(|t| t.id.as_str()), Some("a"));
        }
        m.hover(0);
        assert_ne!(m.selected().map(|t| t.id.as_str()), Some("a"));
    }

    #[test]
    fn filter_keeps_matches_and_drops_empty_groups() {
        let mut m = model();
        m.push_filter("be");
        assert_eq!(titles(&m), ["# Personal", "Beta"]);
        assert_eq!(m.selected().map(|t| t.id.as_str()), Some("b"));
        m.pop_filter();
        m.pop_filter();
        assert_eq!(titles(&m).len(), 6);
        m.set_filter("zzz");
        assert!(m.rows().is_empty());
        assert!(m.selected().is_none());
    }

    #[test]
    fn filter_matching_only_the_current_parent_selects_nothing() {
        let mut m = model();
        m.set_filter("alp");
        assert_eq!(titles(&m), ["# Masts", "Alpha"]);
        assert!(m.selected().is_none());
    }

    #[test]
    fn keyboard_steps_skip_disabled_rows_and_wrap() {
        let mut m = model();
        assert_eq!(m.selected().unwrap().id, "c");
        m.step(1);
        assert_eq!(m.selected().unwrap().id, "d");
        m.step(1);
        assert_eq!(m.selected().unwrap().id, "b");
        m.step(1);
        assert_eq!(m.selected().unwrap().id, "c");
        m.step(-1);
        assert_eq!(m.selected().unwrap().id, "b");
    }

    #[test]
    fn has_choice_is_false_with_only_the_current_parent() {
        let m = MoveUnder::new("chat".into(), vec![target("a", "Alpha", "Masts", true)]);
        assert!(!m.has_choice());
        assert!(model().has_choice());
    }
}
