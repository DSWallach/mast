use super::*;
use mast_theme::{Color, OutlineColor, RoleColorKey, RoleColors};

use crate::settings::{self, SavePolicy};
use crate::theme::{ROLE_HUE_GAP, contrast_ratio, hue_distance};

/// Every role in the role list, then Pinned, in the order the section lists them.
pub(super) const VISIBLE_ROLES: [RoleColorKey; 8] = [
    RoleColorKey::Coordinator,
    RoleColorKey::ProjectManager,
    RoleColorKey::SpaceManager,
    RoleColorKey::Lead,
    RoleColorKey::Verifier,
    RoleColorKey::Reviewer,
    RoleColorKey::Worker,
    RoleColorKey::Pinned,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Highlight,
    Border,
}

impl Channel {
    fn label(self) -> &'static str {
        match self {
            Self::Highlight => "Highlight",
            Self::Border => "Border",
        }
    }

    fn value(self, colors: &mut RoleColors) -> &mut OutlineColor {
        match self {
            Self::Highlight => &mut colors.highlight,
            Self::Border => &mut colors.border,
        }
    }
}

pub(super) struct Picker {
    key: RoleColorKey,
    channel: Channel,
    custom: Option<CustomEditor>,
}

struct CustomEditor {
    light: Entity<ComposerInput>,
    dark: Entity<ComposerInput>,
    same: bool,
    invalid: bool,
}

fn colour_label(colour: OutlineColor) -> &'static str {
    match colour {
        OutlineColor::ThemeDefault => "Theme default",
        OutlineColor::Off => "Off",
        OutlineColor::Preset(preset) => preset.label(),
        OutlineColor::Custom { .. } => "Custom",
    }
}

fn action(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    widgets::ghost_action(theme)
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .tab_index(0)
        .focus(|style| style.bg(theme.element_active))
        .hover(|style| widgets::ghost_hover(theme, style))
        .child(label)
}

/// Managers and Leads share the Manager hue by design.
fn shares_manager_hue(a: RoleColorKey, b: RoleColorKey) -> bool {
    let family = [RoleColorKey::ProjectManager, RoleColorKey::Lead];
    family.contains(&a) && family.contains(&b)
}

fn role_colour_warnings(theme: &Theme) -> Vec<SharedString> {
    let mut warnings = Vec::new();
    for (index, key) in VISIBLE_ROLES.into_iter().enumerate() {
        let fill = theme.role_strip(key);
        for other in &VISIBLE_ROLES[..index] {
            if shares_manager_hue(*other, key) {
                continue;
            }
            let other_fill = theme.role_strip(*other);
            // Only a colour the user changed is judged, against the other
            // roles' current colours; untouched defaults never warn (their
            // spacing is held by the theme's all-theme test).
            let changed = |key: RoleColorKey| theme.role_colors(key).highlight != OutlineColor::ThemeDefault;
            if !changed(key) && !changed(*other) {
                continue;
            }
            if fill.s >= 0.15 && other_fill.s >= 0.15 && hue_distance(fill, other_fill) < ROLE_HUE_GAP {
                warnings.push(SharedString::from(format!(
                    "{} and {} have similar highlights.",
                    other.label(),
                    key.label()
                )));
            }
        }
        if theme
            .role_border(key)
            .is_some_and(|border| contrast_ratio(border, theme.bg) < 1.5)
        {
            warnings.push(SharedString::from(format!(
                "The {} border has low contrast.",
                key.label()
            )));
        }
    }
    warnings
}

impl AppearancePage {
    pub(super) fn render_role_colours(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let rows = VISIBLE_ROLES
            .into_iter()
            .map(|key| {
                let mut colors = theme.role_colors(key);
                let worker_off = key == RoleColorKey::Worker && !theme.worker_colour_enabled();
                let customised = colors != RoleColors::default();
                let controls =
                    [Channel::Highlight, Channel::Border].map(|channel| {
                        let selected = *channel.value(&mut colors);
                        let id = format!("role-colour-{key:?}-{}", channel.label());
                        let label = format!("{} · {}", channel.label(), colour_label(selected));
                        action(
                            theme,
                            SharedString::from(id.clone()),
                            SharedString::from(label),
                        )
                        .debug_selector(move || id.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.role_colour_picker.as_ref().is_some_and(|picker| {
                                picker.key == key && picker.channel == channel
                            }) {
                                this.role_colour_picker = None;
                            } else {
                                this.role_colour_picker = Some(Picker {
                                    key,
                                    channel,
                                    custom: None,
                                });
                            }
                            cx.notify();
                        }))
                    });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .px(px(12.0))
                    .py(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .child(widgets::row_title(theme, key.label()))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .when(key == RoleColorKey::Worker, |el| {
                                        el.child(self.render_worker_toggle(theme, cx))
                                    })
                                    .when(!worker_off, |el| el.children(controls))
                                    .when(customised && !worker_off, |el| {
                                        el.child(self.render_role_reset(theme, key, cx))
                                    }),
                            ),
                    )
                    .when(worker_off, |row| {
                        row.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child("Worker rows stay plain. Turn on the Worker colour to give them a rail."),
                        )
                    })
                    .when_some(
                        self.role_colour_picker
                            .as_ref()
                            .filter(|picker| picker.key == key),
                        |row, picker| row.child(self.render_role_colour_picker(theme, picker, cx)),
                    )
            })
            .collect::<Vec<_>>();

        let preview = div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .children(VISIBLE_ROLES.into_iter().map(|key| {
                let id = format!("role-colour-preview-{key:?}");
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id.clone())
                    .relative()
                    .px(px(12.0))
                    .py(px(3.0))
                    .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(4.0)))
                    .border_1()
                    .border_color(
                        theme
                            .role_border(key)
                            .unwrap_or_else(|| theme.border.opacity(0.0)),
                    )
                    .when_some(
                        crate::components::role_accent_strip(theme.role_strip(key), theme),
                        |el, strip| el.child(strip),
                    )
                    .text_color(theme.text)
                    .child(
                        if key == RoleColorKey::Worker && !theme.worker_colour_enabled() {
                            SharedString::from("Worker · plain")
                        } else {
                            SharedString::from(key.label())
                        },
                    )
            }));
        let warnings = role_colour_warnings(theme);

        div()
            .id("role-colours")
            .debug_selector(|| "role-colours".into())
            .tab_group()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .child(widgets::field_label(theme, "Role colours"))
                    .child(
                        action(theme, "role-colours-reset", "Reset to defaults")
                            .debug_selector(|| "role-colours-reset".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.role_colour_picker = None;
                                settings::update(SavePolicy::Immediate, cx, |settings| {
                                    settings.role_colors.clear();
                                    settings.worker_role_colour = false;
                                });
                                cx.notify();
                            })),
                    ),
            )
            .child(widgets::section_card(theme).children(rows))
            .child(widgets::field_label(theme, "Preview"))
            .child(preview)
            .children(
                warnings
                    .into_iter()
                    .map(|message| widgets::warning_strip(theme, message)),
            )
    }

    fn render_worker_toggle(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let on = theme.worker_colour_enabled();
        widgets::ghost_action(theme)
            .id("role-colour-worker-toggle")
            .debug_selector(|| "role-colour-worker-toggle".into())
            .role(gpui::Role::Switch)
            .aria_label("Worker colour")
            .aria_toggled(if on {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .tab_index(0)
            .focus(|style| style.bg(theme.element_active))
            .hover(|style| widgets::ghost_hover(theme, style))
            .gap(px(8.0))
            .child("Worker colour")
            .child(widgets::toggle_switch(theme, on))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.role_colour_picker
                    .take_if(|picker| picker.key == RoleColorKey::Worker);
                settings::update(SavePolicy::Immediate, cx, |settings| {
                    settings.worker_role_colour = !on;
                });
                cx.notify();
            }))
    }

    fn render_role_reset(
        &self,
        theme: &Theme,
        key: RoleColorKey,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = format!("role-colour-{key:?}-reset");
        action(theme, SharedString::from(id.clone()), "Reset")
            .debug_selector(move || id.clone())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.role_colour_picker.take_if(|picker| picker.key == key);
                settings::update(SavePolicy::Immediate, cx, |settings| {
                    settings.role_colors.remove(&key);
                });
                cx.notify();
            }))
    }

    fn render_role_colour_picker(
        &self,
        theme: &Theme,
        picker: &Picker,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let Picker {
            key,
            channel,
            ref custom,
        } = *picker;
        let selected = *channel.value(&mut theme.role_colors(key));
        let choices = std::iter::once(OutlineColor::ThemeDefault)
            .chain((channel == Channel::Border).then_some(OutlineColor::Off))
            .chain(AccentPreset::ALL.map(OutlineColor::Preset));
        let choices = choices
            .map(|colour| {
                let label = colour_label(colour);
                let id = format!("role-colour-{key:?}-{}-{label}", channel.label());
                action(theme, SharedString::from(id.clone()), label)
                    .debug_selector(move || id.clone())
                    .when(colour == selected, |el| el.bg(theme.element_active))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.save_role_colour(key, channel, colour, cx);
                    }))
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div().flex().flex_wrap().children(choices).child(
                    action(theme, "role-colour-custom", "Custom")
                        .when(
                            matches!(selected, OutlineColor::Custom { .. }) || custom.is_some(),
                            |el| el.bg(theme.element_active),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let (light, dark) = match selected {
                                OutlineColor::Custom { light, dark } => (light, dark),
                                _ => (
                                    AccentPreset::Mast.color(mast_theme::Appearance::Light),
                                    AccentPreset::Mast.color(mast_theme::Appearance::Dark),
                                ),
                            };
                            let light_input = cx.new(|cx| {
                                let mut input =
                                    ComposerInput::with_context("#RRGGBB", "PaletteSearch", cx)
                                        .with_single_line();
                                input.set_text(light.to_string(), cx);
                                input
                            });
                            let dark_input = cx.new(|cx| {
                                let mut input =
                                    ComposerInput::with_context("#RRGGBB", "PaletteSearch", cx)
                                        .with_single_line();
                                input.set_text(dark.to_string(), cx);
                                input
                            });
                            light_input.read(cx).focus_handle(cx).focus(window, cx);
                            if let Some(picker) = this.role_colour_picker.as_mut() {
                                picker.custom = Some(CustomEditor {
                                    light: light_input,
                                    dark: dark_input,
                                    same: light == dark,
                                    invalid: false,
                                });
                            }
                            cx.notify();
                        })),
                ),
            )
            .when_some(custom.as_ref(), |el, custom| {
                el.child(self.render_custom_role_colour(theme, custom, cx))
            })
    }

    fn render_custom_role_colour(
        &self,
        theme: &Theme,
        editor: &CustomEditor,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let field = |label, input: &Entity<ComposerInput>| {
            div()
                .flex_1()
                .min_w(px(100.0))
                .child(widgets::field_label(theme, label))
                .child(popover::search_input_frame(
                    theme,
                    input.clone().into_any_element(),
                ))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(field(
                        if editor.same {
                            "Light and dark hex"
                        } else {
                            "Light hex"
                        },
                        &editor.light,
                    ))
                    .when(!editor.same, |el| el.child(field("Dark hex", &editor.dark))),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(
                        action(theme, "role-colour-same", "Same for both")
                            .child(widgets::toggle_switch(theme, editor.same))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(editor) = this
                                    .role_colour_picker
                                    .as_mut()
                                    .and_then(|picker| picker.custom.as_mut())
                                {
                                    editor.same = !editor.same;
                                    editor.invalid = false;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        action(theme, "role-colour-apply", "Apply").on_click(
                            cx.listener(|this, _, _, cx| this.apply_custom_role_colour(cx)),
                        ),
                    ),
            )
            .when(editor.invalid, |el| {
                el.child(widgets::error_strip(
                    theme,
                    "Enter a hex colour such as #5b43e8.",
                ))
            })
    }

    fn apply_custom_role_colour(&mut self, cx: &mut Context<Self>) {
        let Some(Picker {
            key,
            channel,
            custom: Some(editor),
        }) = self.role_colour_picker.as_mut()
        else {
            return;
        };
        let parse = |input: &Entity<ComposerInput>| {
            input
                .read(cx)
                .text()
                .parse::<Color>()
                .ok()
                .map(|color| Color::rgb(color.r, color.g, color.b))
        };
        let light = parse(&editor.light);
        let dark = if editor.same {
            light
        } else {
            parse(&editor.dark)
        };
        let (Some(light), Some(dark)) = (light, dark) else {
            editor.invalid = true;
            cx.notify();
            return;
        };
        let (key, channel) = (*key, *channel);
        self.save_role_colour(key, channel, OutlineColor::Custom { light, dark }, cx);
    }

    fn save_role_colour(
        &mut self,
        key: RoleColorKey,
        channel: Channel,
        colour: OutlineColor,
        cx: &mut Context<Self>,
    ) {
        settings::update(SavePolicy::Immediate, cx, |settings| {
            let colors = settings.role_colors.entry(key).or_default();
            *channel.value(colors) = colour;
            if *colors == RoleColors::default() {
                settings.role_colors.remove(&key);
            }
        });
        self.role_colour_picker = None;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_theme::{AccentPreset, AccentSelection, SurfacePreference, ThemeRegistry};

    /// A colour the user changed is judged at the full gap against the other
    /// roles' current colours, defaults included.
    #[test]
    fn a_changed_role_colour_still_warns_next_to_a_default() {
        for appearance in [crate::theme::Appearance::Light, crate::theme::Appearance::Dark] {
            let theme = Theme::for_appearance(appearance);
            let space_manager = theme.role_strip(RoleColorKey::SpaceManager);
            let nearest = AccentPreset::ALL
                .into_iter()
                .map(|preset| {
                    let mut custom = theme.clone();
                    custom.set_role_colors_for_test(
                        RoleColorKey::Reviewer,
                        RoleColors { highlight: OutlineColor::Preset(preset), border: OutlineColor::ThemeDefault },
                    );
                    let distance = hue_distance(custom.role_strip(RoleColorKey::Reviewer), space_manager);
                    (custom, distance)
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap();
            assert!(nearest.1 < ROLE_HUE_GAP, "{appearance:?}: no preset near the Space Manager hue");
            let warnings = role_colour_warnings(&nearest.0);
            assert!(
                warnings.iter().any(|warning| warning.as_ref() == "Space Manager and Reviewer have similar highlights."),
                "{appearance:?}: {warnings:?}"
            );
        }
    }

    #[test]
    fn default_role_colours_show_no_similar_highlight_warning() {
        for appearance in [mast_theme::Appearance::Light, mast_theme::Appearance::Dark] {
            for variant in ThemeRegistry::builtin().variants_for(appearance) {
                let theme = Theme::from_variant(
                    variant,
                    AccentSelection::ThemeDefault,
                    SurfacePreference::Opaque,
                );
                for worker_colour in [false, true] {
                    let theme = theme.clone().with_worker_colour(worker_colour);
                    let warnings = role_colour_warnings(&theme);
                    assert!(
                        warnings.is_empty(),
                        "{} worker colour {worker_colour}: {warnings:?}",
                        variant.id
                    );
                }
            }
        }
    }

    #[test]
    fn worker_colour_setting_reads_off_from_older_files_and_persists() {
        use crate::settings::UiSettings;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r##"{"roleColors":{"itemManager":{"highlight":{"preset":"pink"}}}}"##,
        )
        .unwrap();
        let mut settings = UiSettings::load(dir.path());
        assert!(!settings.worker_role_colour);
        assert_eq!(
            settings.role_colors[&RoleColorKey::Lead].highlight,
            OutlineColor::Preset(AccentPreset::Pink)
        );
        settings.save(dir.path()).unwrap();
        let saved = std::fs::read_to_string(UiSettings::path(dir.path())).unwrap();
        assert!(!saved.contains("workerRoleColour"), "off is not written: {saved}");

        settings.worker_role_colour = true;
        settings.save(dir.path()).unwrap();
        assert!(UiSettings::load(dir.path()).worker_role_colour);
    }

    #[test]
    fn role_colours_section_lists_every_role() {
        let labels = VISIBLE_ROLES.map(RoleColorKey::label);
        assert_eq!(
            labels,
            ["Coordinator", "Manager", "Space Manager", "Lead", "Verifier", "Reviewer", "Worker", "Pinned"]
        );
        // Each entry gets a light and a dark value from every preset.
        for key in VISIBLE_ROLES {
            for appearance in [mast_theme::Appearance::Light, mast_theme::Appearance::Dark] {
                let theme = Theme::from_variant(
                    ThemeRegistry::builtin()
                        .variants_for(appearance)
                        .next()
                        .expect("a built-in variant"),
                    AccentSelection::ThemeDefault,
                    SurfacePreference::Opaque,
                )
                .with_worker_colour(true);
                for preset in AccentPreset::ALL {
                    let mut painted = theme.clone();
                    painted.set_role_colors_for_test(key, RoleColors {
                        highlight: OutlineColor::Preset(preset),
                        border: OutlineColor::Preset(preset),
                    });
                    assert_eq!(painted.role_strip(key).a, 1.0, "{key:?} {preset:?}");
                    assert!(painted.role_border(key).is_some(), "{key:?} {preset:?}");
                }
            }
        }
    }
}
