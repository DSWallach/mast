use super::*;

/// How a summary chip on a closed section reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryTone {
    Neutral,
    /// Something needs the user: a blue outline.
    Attention,
    Success,
    Warning,
}

/// A short fact shown on a section's header row, readable while it is closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryChip {
    pub label: SharedString,
    pub tone: SummaryTone,
    /// Test selector for the chip, for a caller that needs to find it.
    pub selector: Option<&'static str>,
}

impl SummaryChip {
    pub fn new(label: impl Into<SharedString>, tone: SummaryTone) -> Self {
        Self { label: label.into(), tone, selector: None }
    }

    pub fn with_selector(mut self, selector: &'static str) -> Self {
        self.selector = Some(selector);
        self
    }

    pub fn neutral(label: impl Into<SharedString>) -> Self {
        Self::new(label, SummaryTone::Neutral)
    }

    pub fn attention(label: impl Into<SharedString>) -> Self {
        Self::new(label, SummaryTone::Attention)
    }
}

fn summary_chip(chip: &SummaryChip, theme: &Theme) -> Div {
    let (text, border) = match chip.tone {
        SummaryTone::Neutral => (theme.text_muted, theme.border),
        SummaryTone::Attention => (theme.accent, theme.accent),
        SummaryTone::Success => (theme.success, theme.success.opacity(0.5)),
        SummaryTone::Warning => (theme.warning, theme.warning.opacity(0.5)),
    };
    let selector = chip.selector;
    div()
        .when_some(selector, |el, selector| el.debug_selector(move || selector.to_owned()))
        .flex_none()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(border)
        .text_size(crate::typography::ui_rems(10.0 + layout_type_adjustment(theme)))
        .text_color(text)
        .child(chip.label.clone())
}

/// How many summary chips a section header shows: Minimal keeps one on a
/// closed section; open sections and the other layouts show them all.
pub fn visible_summary_chips(count: usize, open: bool, theme: &Theme) -> usize {
    if !open && theme.ui_style.behavior.single_summary_chip {
        count.min(1)
    } else {
        count
    }
}

/// The chips a section header shows. When Minimal keeps one, it is the first
/// attention chip, so a closed section never hides something that needs you.
pub fn shown_summary_chips<'a>(summary: &'a [SummaryChip], open: bool, theme: &Theme) -> &'a [SummaryChip] {
    if visible_summary_chips(summary.len(), open, theme) < summary.len() {
        let lead = summary.iter().position(|chip| chip.tone == SummaryTone::Attention).unwrap_or(0);
        &summary[lead..=lead]
    } else {
        summary
    }
}

/// A collapsible item-details section: a header row with a chevron, the title
/// and summary chips (always readable, open or closed), and a body.
///
/// The component holds no state. The caller supplies `open` and `on_toggle`,
/// and `body` is only called while `open`, so a closed section does no body
/// work. Selectors: the section is `detail-section-<id>` and its header
/// `detail-section-<id>-toggle`.
pub fn detail_section(
    id: &'static str,
    title: impl Into<SharedString>,
    summary: Vec<SummaryChip>,
    open: bool,
    on_toggle: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    body: impl FnOnce() -> gpui::AnyElement,
    theme: &Theme,
) -> Stateful<Div> {
    detail_section_with_header(id, None, title, summary, open, on_toggle, body, theme)
}

/// What makes a section header reachable from the keyboard: the focus handle
/// the caller owns (this component holds no state) and the key handler that
/// runs the same toggle a click does.
pub struct SectionKeyboard {
    pub focus: gpui::FocusHandle,
    pub on_key_down: SectionKeyHandler,
}

/// The handler a section header runs on a key press.
pub type SectionKeyHandler = Box<dyn Fn(&gpui::KeyDownEvent, &mut gpui::Window, &mut gpui::App) + 'static>;

/// Whether `event` is a plain Enter or Space, the keys that toggle a header.
pub fn is_toggle_key(event: &gpui::KeyDownEvent) -> bool {
    let modifiers = event.keystroke.modifiers;
    matches!(event.keystroke.key.as_str(), "enter" | "space")
        && !(modifiers.platform || modifiers.control || modifiers.alt || modifiers.shift)
}

/// [`detail_section`] with the header selector overridden. The Tracker uses it
/// to keep its existing `tracker-section-{key}` selectors.
#[allow(clippy::too_many_arguments)]
pub fn detail_section_with_header(
    id: &'static str,
    header_selector: Option<SharedString>,
    title: impl Into<SharedString>,
    summary: Vec<SummaryChip>,
    open: bool,
    on_toggle: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    body: impl FnOnce() -> gpui::AnyElement,
    theme: &Theme,
) -> Stateful<Div> {
    detail_section_keyed(id, header_selector, title, summary, open, on_toggle, None, body, theme)
}

/// [`detail_section_with_header`] whose header can also take focus and toggle
/// from Enter or Space when the caller supplies a [`SectionKeyboard`].
#[allow(clippy::too_many_arguments)]
pub fn detail_section_keyed(
    id: &'static str,
    header_selector: Option<SharedString>,
    title: impl Into<SharedString>,
    summary: Vec<SummaryChip>,
    open: bool,
    on_toggle: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    keyboard: Option<SectionKeyboard>,
    body: impl FnOnce() -> gpui::AnyElement,
    theme: &Theme,
) -> Stateful<Div> {
    let section_selector: SharedString = format!("detail-section-{id}").into();
    let header_selector: SharedString =
        header_selector.unwrap_or_else(|| format!("detail-section-{id}-toggle").into());
    let header_id = header_selector.clone();
    let title: SharedString = title.into();
    let header = div()
        .id(header_id)
        .debug_selector({
            let selector = header_selector.to_string();
            move || selector.clone()
        })
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(4.0 * layout_spacing(theme)))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(
            theme.ui_style.tokens.label_size.unwrap_or(11.0) + layout_type_adjustment(theme),
        ))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
        .hover(|el| el.text_color(theme.text))
        .child(
            crate::icons::icon(if open { crate::icons::ALT_ARROW_DOWN } else { crate::icons::ALT_ARROW_RIGHT })
                .size(px(10.0))
                .text_color(theme.text_muted),
        )
        .child(div().min_w(px(0.0)).child(title))
        .child(div().flex_1())
        .children(shown_summary_chips(&summary, open, theme).iter().map(|chip| summary_chip(chip, theme)))
        .when_some(keyboard, |el, keyboard| {
            let SectionKeyboard { focus, on_key_down } = keyboard;
            el.track_focus(&focus).focus_visible(|style| style.border_1().border_color(theme.accent)).on_key_down(
                move |event, window, cx| {
                    if is_toggle_key(event) {
                        cx.stop_propagation();
                        on_key_down(event, window, cx);
                    }
                },
            )
        })
        .on_click(on_toggle);
    let mut frame = div()
        .id(section_selector.clone())
        .debug_selector({
            let selector = section_selector.to_string();
            move || selector.clone()
        })
        .flex()
        .flex_col()
        .gap(px(4.0 * layout_spacing(theme)))
        .child(header);
    if open {
        frame = frame.child(body());
    }
    frame
}

/// A small toast with one action, for a result the user can take back. The
/// caller owns its lifetime and supplies the click handlers.
pub fn action_toast(
    id: &'static str,
    text: impl Into<SharedString>,
    action_label: Option<SharedString>,
    on_action: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    on_close: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    theme: &Theme,
) -> Stateful<Div> {
    action_toast_with_selectors(
        id,
        format!("{id}-action"),
        format!("{id}-close"),
        text,
        action_label,
        on_action,
        on_close,
        theme,
    )
}

/// [`action_toast`] with the selectors of its action and close controls named
/// by the caller instead of derived from the toast's own.
#[allow(clippy::too_many_arguments)]
pub fn action_toast_with_selectors(
    id: &'static str,
    action_selector: String,
    close_selector: String,
    text: impl Into<SharedString>,
    action_label: Option<SharedString>,
    on_action: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    on_close: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    theme: &Theme,
) -> Stateful<Div> {
    let selector = id.to_owned();
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.element_hover)
        .text_size(crate::typography::ui_rems(11.0 + layout_type_adjustment(theme)))
        .text_color(theme.text)
        .child(div().flex_1().child(text.into()))
        .when_some(action_label, |el, label| {
            el.child(
                div()
                    .id(SharedString::from(action_selector.clone()))
                    .debug_selector(move || action_selector.clone())
                    .cursor_pointer()
                    .text_color(theme.accent)
                    .child(label)
                    .on_click(on_action),
            )
        })
        .child(
            div()
                .id(SharedString::from(close_selector.clone()))
                .debug_selector(move || close_selector.clone())
                .cursor_pointer()
                .text_color(theme.text_muted)
                .child("\u{2715}")
                .on_click(on_close),
        )
}

/// Small text label above a group of Tracker or item-page sections (ATTENTION,
/// WORK, MAINTENANCE).
pub fn detail_group_label(selector: &'static str, label: &'static str, theme: &Theme) -> Div {
    div()
        .debug_selector(move || selector.into())
        .pt(px(6.0))
        .text_size(crate::typography::ui_rems(10.0 + layout_type_adjustment(theme)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_faint)
        .child(SharedString::from(crate::popover::tracked_upper(label)))
}
