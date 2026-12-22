//! The compact bar is a translucent capsule with a narrow illuminated rim.
//! All effects are drawn in the app, independent of compositor blur support.
use super::*;

pub(super) const GUTTER: i8 = 7;
pub(super) const VOICE_WIDTH: f32 = 184.;
pub(super) const PROMPT: &str = "freefall-prompt";

pub(super) fn shadow() -> egui::epaint::Shadow {
    egui::epaint::Shadow {
        offset: [0, 2],
        blur: 10,
        spread: 0,
        color: Color32::from_black_alpha(66),
    }
}

fn glass(painter: &egui::Painter, rect: egui::Rect, p: &Palette, live: bool) {
    let radius = (rect.height() / 2.).min(f32::from(PILL_RADIUS));
    if radius <= 4. || rect.width() < radius * 2. {
        return;
    }
    let rounded = CornerRadius::same(radius.round() as u8);
    painter.add(shadow().as_shape(rect, rounded));
    let rgb = Color32::from_rgb;
    let (top, middle, bottom) = match (p.dark, live) {
        (true, true) => (rgb(59, 96, 150), rgb(31, 57, 100), rgb(92, 100, 157)),
        (true, false) => (rgb(57, 65, 79), rgb(33, 38, 49), rgb(49, 55, 68)),
        (false, true) => (rgb(227, 245, 255), rgb(196, 225, 255), rgb(210, 212, 255)),
        (false, false) => (rgb(255, 255, 255), rgb(242, 246, 252), rgb(223, 232, 245)),
    };
    // Horizontal strips follow the rounded ends. Extra samples near the
    // poles keep the outline smooth on fractionally scaled outputs.
    let mut mesh = egui::Mesh::default();
    let mut row = |dy: f32, inset: f32| {
        let n = mesh.vertices.len() as u32;
        let t = dy / rect.height();
        let color = if t < 0.55 {
            mix(top, middle, t / 0.55)
        } else {
            mix(middle, bottom, (t - 0.55) / 0.45)
        };
        let color = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 239);
        mesh.colored_vertex(Pos2::new(rect.left() + inset, rect.top() + dy), color);
        mesh.colored_vertex(Pos2::new(rect.right() - inset, rect.top() + dy), color);
        if n > 0 {
            mesh.add_triangle(n - 2, n - 1, n);
            mesh.add_triangle(n, n - 1, n + 1);
        }
    };
    for i in 0..=16 {
        let (sin, cos) = (i as f32 * std::f32::consts::FRAC_PI_2 / 16.).sin_cos();
        row(radius * (1. - cos), radius * (1. - sin));
    }
    for i in 0..=16 {
        let (sin, cos) = (i as f32 * std::f32::consts::FRAC_PI_2 / 16.).sin_cos();
        row(rect.height() - radius * (1. - sin), radius * (1. - cos));
    }
    painter.add(mesh);
    painter.rect_stroke(
        rect.expand(0.5),
        rounded,
        Stroke::new(1., Color32::from_black_alpha(54)),
        StrokeKind::Outside,
    );
    for (inset, alpha) in [(0., 148), (1., 46), (2., 23), (3., 12)] {
        painter.rect_stroke(
            rect.shrink(inset),
            CornerRadius::same((radius - inset).round() as u8),
            Stroke::new(1., Color32::from_white_alpha(alpha)),
            StrokeKind::Inside,
        );
    }
}

impl BarApp {
    pub(super) fn voice_capsule(&self) -> bool {
        self.state.connection == ConnectionState::Connected
            && self.state.mic_wave_active()
            && !self.state.expanded
            && !self.prompt_open
            && self.state.prompt_draft.is_empty()
            && self.state.pending_confirm.is_none()
            && self.state.planner_status.is_none()
            && !self.state.sign_in.is_visible()
            && !self.state.update.show_banner()
            && !self.status_needs_attention(Instant::now())
    }

    pub(super) fn paint_compact(&self, ui: &egui::Ui) {
        let rect = ui.max_rect().shrink(f32::from(GUTTER));
        glass(
            ui.painter(),
            rect,
            &self.palette,
            self.state.connection == ConnectionState::Connected,
        );
    }

    pub(super) fn listening_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.;
            self.microphone_ui(ui);
            let label = ui
                .add(
                    egui::Label::new(
                        RichText::new("Listening")
                            .size(15.)
                            .variation("wght", 610.)
                            .color(p.text),
                    )
                    .sense(Sense::click_and_drag()),
                )
                .on_hover_cursor(egui::CursorIcon::Text)
                .on_hover_text("Click to type or drag to move");
            self.start_bar_drag(&label);
            if label.clicked() {
                self.prompt_open = true;
                ctx.memory_mut(|mem| mem.request_focus(egui::Id::unique(PROMPT)));
                ctx.request_repaint();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.session_ui(ui);
            });
        });
    }
}

/// Stroke icons for the control drawer, sized independently of OS fonts.
pub(super) fn pane_icon(painter: &egui::Painter, center: Pos2, pane: BarPane, color: Color32) {
    let pen = Stroke::new(1.4, color);
    let at = |x, y| center + Vec2::new(x, y);
    let line = |x, y, u, v| {
        painter.line_segment([at(x, y), at(u, v)], pen);
    };
    match pane {
        BarPane::Context => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, Vec2::new(12., 14.)),
                3,
                pen,
                StrokeKind::Inside,
            );
            line(-3., -2., 3., -2.);
            line(-3., 1.5, 1., 1.5);
        }
        BarPane::Planner => {
            for (x, y) in [(-5., 4.), (5., -4.)] {
                painter.circle_stroke(at(x, y), 2., pen);
            }
            painter.add(egui::Shape::line(
                vec![at(-5., 2.), at(-5., 0.), at(5., 0.), at(5., -2.)],
                pen,
            ));
        }
        BarPane::Log => {
            for y in [-4., 0., 4.] {
                painter.circle_filled(at(-5.5, y), 1., color);
                line(-2., y, 6., y);
            }
        }
        BarPane::Settings => {
            for (x, y) in [(2., -3.), (-2., 3.)] {
                line(-7., y, x - 2., y);
                line(x + 2., y, 7., y);
                painter.circle_stroke(at(x, y), 1.9, pen);
            }
        }
    }
}
