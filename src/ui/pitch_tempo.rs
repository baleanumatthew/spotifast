//! Local playback's pitch and tempo popup, anchored above its bar button.

use egui::{Align, Layout, Rect, pos2};

use crate::app::{App, Target};
use crate::i18n::gettext;
use crate::model::Action;
use crate::pitch_tempo::Settings;
use crate::theme;

pub const BUTTON_RECT_ID: &str = "pitch-tempo-button-rect";

pub fn popup(app: &mut App, ctx: &egui::Context) {
    if !app.show_pitch_tempo {
        return;
    }
    let Some(button) = ctx.data(|data| data.get_temp::<Rect>(egui::Id::unique(BUTTON_RECT_ID)))
    else {
        return;
    };
    let palette = app.palette;
    let locale = app.locale;
    let now = app.now_playing();
    let (mut settings, generation, ready) = app
        .pitch_memory
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .view(now.as_ref().map(|now| now.uri.as_str()));
    let before = settings;
    let target_local = matches!(app.target(), Target::Local);
    // Demo mode has no decoder. Real playback edits belong to the song the
    // decoder selected, never the previous song while a new one is loading.
    let local = target_local && (ready || app.offline);
    let width = 440.0_f32.min((ctx.content_rect().width() - 40.0).max(240.0));
    let position = pos2(
        (button.right() - width).max(8.0),
        (button.top() - 12.0).max(8.0),
    );
    let area = egui::Area::new(egui::Id::unique("pitch-tempo-popup"))
        .order(egui::Order::Foreground)
        .fixed_pos(position)
        .pivot(egui::Align2::LEFT_BOTTOM)
        .show(ctx, |ui| {
            super::widgets::menu_frame(&palette).show(ui, |ui| {
                ui.set_width(width);
                // Reserve the same width for every row's buttons and numeric value.
                ui.spacing_mut().slider_width = (width - 120.0).max(120.0);
                theme::text(
                    ui,
                    gettext(locale, "Pitch and tempo").as_ref(),
                    theme::bold(16.0),
                    palette.text,
                );
                ui.add_space(12.0);
                ui.add_enabled_ui(local, |ui| {
                    row(
                        ui,
                        &gettext(locale, "Pitch (semitones)"),
                        &mut settings.semitones,
                        -12.0..=12.0,
                        1.0,
                        0.01,
                    );
                    row(
                        ui,
                        &gettext(locale, "Pitch (cents)"),
                        &mut settings.cents,
                        -100.0..=100.0,
                        1.0,
                        0.1,
                    );
                    row(
                        ui,
                        &gettext(locale, "Playback speed (%)"),
                        &mut settings.speed,
                        50.0..=200.0,
                        1.0,
                        0.1,
                    );
                    ui.add_space(4.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if ui.button(gettext(locale, "Reset")).clicked() {
                                settings = Settings::default();
                            }
                        },
                    );
                });
                if !target_local {
                    ui.add_space(6.0);
                    theme::subtle(
                        ui,
                        &palette,
                        &gettext(locale, "Select this computer to change pitch and tempo."),
                    );
                }
            });
        });
    if settings != before {
        app.actions.push(Action::SetPitchTempo {
            settings,
            generation,
        });
    }
    let close = ctx.input(|input| {
        input.key_pressed(egui::Key::Escape)
            || (input.pointer.any_pressed()
                && input
                    .pointer
                    .interact_pos()
                    .is_some_and(|pos| !area.response.rect.contains(pos) && !button.contains(pos)))
    });
    if close {
        app.actions.push(Action::SetPitchTempoPopup(false));
    }
}

fn row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    snap: f32,
    fine: f64,
) {
    ui.label(label);
    ui.horizontal(|ui| {
        let minus = ui.button("−").on_hover_text(format!("{label}: −{snap}"));
        minus.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                ui.is_enabled(),
                format!("{label}: −{snap}"),
            )
        });
        if minus.clicked() {
            *value = ((*value / snap).ceil() - 1.0) * snap;
        }
        let slider = ui.add(
            egui::Slider::new(value, range.clone())
                .step_by(fine)
                .fixed_decimals(2),
        );
        slider.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), f64::from(*value), label));
        let plus = ui.button("+").on_hover_text(format!("{label}: +{snap}"));
        plus.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                ui.is_enabled(),
                format!("{label}: +{snap}"),
            )
        });
        if plus.clicked() {
            *value = ((*value / snap).floor() + 1.0) * snap;
        }
        *value = value.clamp(*range.start(), *range.end());
    });
    ui.add_space(12.0);
}
