//! The look of the main chat screen (ticket #66): glossy light blue panels
//! with compact controls.
//!
//! The widgets are the ones of `carbonis-ui`; [`Glass`] is only a theme for
//! them. It takes everything from the app's Material theme and overrides the
//! sizes, radii and fills that make the chat screen. The dialogs and the other
//! central views keep the Material theme.

use std::sync::Arc;

use carbonis_ui::theme::{
    ButtonStyle, CardStyle, IconButtonStyle, Interaction, ListRowStyle, ListSectionStyle,
    SliderStyle, TextFieldStyle, Theme, Tokens,
};
use carbonis_ui::{with_theme, Button, ButtonVariant, Icon, Material};
use egui::epaint::{Mesh, RectShape};
use egui::text::{LayoutJob, TextWrapping};
use egui::{
    Align2, Color32, CornerRadius, FontFamily, Frame, Margin, Rect, Response, RichText, Role,
    Sense, Shadow, Shape, Stroke, StrokeKind, TextStyle, Ui, UiBuilder, Vec2, Widget, WidgetInfo,
};

use crate::app::{BRAND, BRAND_ON, GLASS_COLORS};

/// The window behind the panels, from top to bottom.
const BACKDROP_TOP: Color32 = Color32::from_rgb(0x5E, 0x9C, 0xEA);
const BACKDROP_BOTTOM: Color32 = Color32::from_rgb(0xBC, 0xDA, 0xFA);
/// The glass of a panel, from top to bottom.
const PANEL_TOP: Color32 = Color32::from_rgb(0xE4, 0xF0, 0xFF);
const PANEL_BOTTOM: Color32 = Color32::from_rgb(0xF6, 0xFA, 0xFF);
/// The bright edge of glass.
const EDGE: Color32 = Color32::from_rgb(0xFA, 0xFD, 0xFF);
/// The line around controls.
const CONTROL_LINE: Color32 = Color32::from_rgb(0x9C, 0xBE, 0xE8);
/// Behind the selected channel or conversation.
const SELECTED: Color32 = Color32::from_rgb(0xA9, 0xCB, 0xF5);
/// The shine over the upper half of a glossy control.
const SHINE: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 46);

const PANEL_RADIUS: u8 = 10;

/// Avatar colours, picked by name so a person always has the same one. All are
/// dark enough for white initials.
const AVATARS: [Color32; 6] = [
    Color32::from_rgb(0xC9, 0x3A, 0x6E),
    Color32::from_rgb(0x3F, 0x85, 0x1C),
    Color32::from_rgb(0xAD, 0x61, 0x06),
    Color32::from_rgb(0x7B, 0x4F, 0xC4),
    Color32::from_rgb(0x0B, 0x7F, 0x8C),
    Color32::from_rgb(0xB8, 0x46, 0x2E),
];

/// Which part of the chat screen a [`Glass`] theme is for.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    /// The sidebars, the message header and the message list.
    Panel,
    /// A row of the sidebar that is open.
    SelectedRow,
    /// The server buttons.
    Rail,
    /// Small buttons next to a message, a member or a voice participant.
    Mini,
    /// [`Part::Mini`] for labels with an emoji, which needs a larger size and
    /// the dark text colour to be legible.
    Emoji,
    /// The box around the message field.
    Composer,
}

struct Glass {
    base: Material,
    tokens: Tokens,
    part: Part,
}

impl Glass {
    fn theme(part: Part) -> Arc<dyn Theme> {
        let base = Material::new(false).with_colors(GLASS_COLORS);
        let mut tokens = *base.tokens();
        tokens.body_size = 15.0;
        tokens.spacing = 6.0;
        tokens.card_radius = 8;
        tokens.control_radius = 6;
        tokens.touch_target = 32.0;
        match part {
            Part::Mini => {
                tokens.label_size = 12.0;
                tokens.touch_target = 24.0;
            }
            Part::Emoji => {
                tokens.label_size = 17.0;
                tokens.touch_target = 24.0;
            }
            Part::Rail => tokens.touch_target = 46.0,
            // A text field always has a label line above it. The composer's
            // label is empty, so its line is made as low as possible.
            Part::Composer => tokens.caption_size = 1.0,
            Part::Panel | Part::SelectedRow => {}
        }
        Arc::new(Self { base, tokens, part })
    }

    /// The compact shape and the line of a button, over its Material colours.
    fn shape(&self, variant: ButtonVariant, line: Color32, style: ButtonStyle) -> ButtonStyle {
        let (radius, padding_x) = match self.part {
            Part::Rail => (0.5 * self.tokens.touch_target, 4.0),
            Part::Mini | Part::Emoji => (5.0, 8.0),
            _ => (6.0, 14.0),
        };
        ButtonStyle {
            stroke: match variant {
                ButtonVariant::Filled | ButtonVariant::Tonal => Stroke::new(1.0, line),
                ButtonVariant::Outlined | ButtonVariant::Text => style.stroke,
            },
            radius,
            height: self.tokens.touch_target,
            padding_x,
            ..style
        }
    }
}

impl Theme for Glass {
    fn tokens(&self) -> &Tokens {
        &self.tokens
    }

    fn font(&self, style: &TextStyle) -> FontFamily {
        self.base.font(style)
    }

    fn button(&self, variant: ButtonVariant, state: Interaction) -> ButtonStyle {
        let line = if variant == ButtonVariant::Filled {
            Color32::from_rgb(0x2B, 0x62, 0xB4)
        } else {
            CONTROL_LINE
        };
        let mut style = self.base.button(variant, state);
        if self.part == Part::Emoji && variant == ButtonVariant::Text {
            style.text = GLASS_COLORS.on_surface;
        }
        self.shape(variant, line, style)
    }

    fn destructive_button(&self, variant: ButtonVariant, state: Interaction) -> ButtonStyle {
        let style = self.base.destructive_button(variant, state);
        self.shape(variant, GLASS_COLORS.error, style)
    }

    fn icon_button(&self, state: Interaction) -> IconButtonStyle {
        let style = self.base.icon_button(state);
        IconButtonStyle {
            // On the backdrop, an icon alone would be hard to see.
            fill: if self.part == Part::Rail {
                SHINE.blend(style.fill)
            } else {
                style.fill
            },
            size: self.tokens.touch_target,
            icon_size: if self.part == Part::Mini { 17.0 } else { 20.0 },
            ..style
        }
    }

    fn card(&self) -> CardStyle {
        CardStyle {
            fill: Color32::from_rgb(0xD0, 0xE3, 0xFB),
            stroke: Stroke::new(1.0, EDGE),
            shadow: Shadow {
                offset: [0, 1],
                blur: 4,
                spread: 0,
                color: Color32::from_rgba_unmultiplied_const(0x2B, 0x62, 0xB4, 60),
            },
            radius: self.tokens.card_radius,
            padding: 10,
        }
    }

    fn text_field(&self, state: Interaction, error: bool) -> TextFieldStyle {
        let style = self.base.text_field(state, error);
        TextFieldStyle {
            // The composer's box is the frame of its field.
            stroke: if self.part == Part::Composer && !state.focused {
                Stroke::new(1.0, Color32::TRANSPARENT)
            } else {
                Stroke::new(1.0, style.stroke.color)
            },
            padding: Vec2::new(10.0, 6.0),
            height: 36.0,
            ..style
        }
    }

    fn slider(&self, state: Interaction) -> SliderStyle {
        self.base.slider(state)
    }

    fn list_row(&self, state: Interaction) -> ListRowStyle {
        ListRowStyle {
            height_one_line: 30.0,
            height_two_lines: 44.0,
            padding_x: 10.0,
            padding_y: 4.0,
            gap: 8.0,
            ..self.base.list_row(state)
        }
    }

    fn list_section(&self) -> ListSectionStyle {
        ListSectionStyle {
            fill: if self.part == Part::SelectedRow {
                SELECTED
            } else {
                Color32::TRANSPARENT
            },
            radius: 6,
            gap: 0.0,
            ..self.base.list_section()
        }
    }
}

/// Add the contents of a sidebar, the message header or the message list.
pub fn panel<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    with_theme(ui, Glass::theme(Part::Panel), add)
}

/// Add small buttons that belong to a message, a member or a participant.
pub fn mini<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    with_theme(ui, Glass::theme(Part::Mini), add)
}

/// Add small buttons with an emoji in their label.
pub fn emoji<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    with_theme(ui, Glass::theme(Part::Emoji), add)
}

/// Add a round server button.
pub fn rail<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    with_theme(ui, Glass::theme(Part::Rail), add)
}

/// Add one row of the sidebar.
pub fn row<R>(ui: &mut Ui, selected: bool, add: impl FnOnce(&mut Ui) -> R) -> R {
    let part = if selected {
        Part::SelectedRow
    } else {
        Part::Panel
    };
    with_theme(ui, Glass::theme(part), add)
}

/// The height of a panel that holds only a [`composer`].
pub const COMPOSER_HEIGHT: f32 = 104.0;
/// The width of the Send button.
const SEND_WIDTH: f32 = 72.0;

/// The white box holding the message field and, below it, a [`toolbar`].
pub fn composer<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, CONTROL_LINE))
        .corner_radius(8.0)
        .inner_margin(Margin {
            left: 6,
            right: 6,
            top: 3,
            bottom: 6,
        })
        .show(ui, |ui| with_theme(ui, Glass::theme(Part::Composer), add))
        .inner
}

/// The row below the message field: the buttons that `add` adds, `width` wide
/// in total, and the Send button at the right edge. Returns whether Send was
/// clicked.
pub fn toolbar(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) -> bool {
    let line = ui.available_rect_before_wrap();
    ui.painter()
        .hline(line.x_range(), line.top(), Stroke::new(1.0, CONTROL_LINE));
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.add_space((ui.available_width() - width - SEND_WIDTH).max(0.0));
        add(ui);
        let send = ui.add(Button::filled("Send").min_width(SEND_WIDTH));
        shine(ui, send.rect, 6.0);
        send.clicked()
    })
    .inner
}

/// The frame of a panel, without a fill: [`paint_panel`] paints it.
pub fn panel_frame() -> Frame {
    Frame::new()
        .outer_margin(Margin::same(4))
        .inner_margin(Margin::same(8))
}

/// Text that names a person, a channel or a server.
pub fn name(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text)
        .text_style(TextStyle::Button)
        .size(size)
        .strong()
}

/// Paint the window behind the panels.
pub fn paint_backdrop(ui: &Ui) {
    gradient(ui, ui.max_rect(), 0, BACKDROP_TOP, BACKDROP_BOTTOM);
}

/// Paint the glass behind the contents of a panel with a [`panel_frame`]. Call
/// it first in the panel.
pub fn paint_panel(ui: &Ui) {
    let rect = ui.max_rect().expand(8.0);
    gradient(ui, rect, PANEL_RADIUS, PANEL_TOP, PANEL_BOTTOM);
    ui.painter().rect_stroke(
        rect,
        PANEL_RADIUS,
        Stroke::new(1.0, EDGE),
        StrokeKind::Inside,
    );
}

/// Fill a rounded rectangle with a vertical gradient. The rounded ends are
/// plain and the part between them is a mesh.
fn gradient(ui: &Ui, rect: Rect, radius: u8, top: Color32, bottom: Color32) {
    // The panel's own clip rectangle ends at its contents.
    let painter = ui.painter().with_clip_rect(rect);
    let r = f32::from(radius);
    if r > 0.0 {
        let caps = [
            (
                Rect::from_min_max(rect.min, egui::pos2(rect.right(), rect.top() + r)),
                CornerRadius {
                    nw: radius,
                    ne: radius,
                    sw: 0,
                    se: 0,
                },
                top,
            ),
            (
                Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - r), rect.max),
                CornerRadius {
                    nw: 0,
                    ne: 0,
                    sw: radius,
                    se: radius,
                },
                bottom,
            ),
        ];
        for (cap, corners, color) in caps {
            painter.add(RectShape::filled(cap, corners, color));
        }
    }
    let middle = rect.shrink2(Vec2::new(0.0, r));
    let mut mesh = Mesh::default();
    mesh.colored_vertex(middle.left_top(), top);
    mesh.colored_vertex(middle.right_top(), top);
    mesh.colored_vertex(middle.right_bottom(), bottom);
    mesh.colored_vertex(middle.left_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(mesh);
}

/// Paint a shine over the upper half of a control.
pub fn shine(ui: &Ui, rect: Rect, radius: f32) {
    let upper = Rect::from_min_max(
        rect.min + Vec2::splat(1.0),
        egui::pos2(rect.right() - 1.0, rect.center().y),
    );
    let top = radius.min(upper.height()) as u8;
    ui.painter().rect_filled(
        upper,
        CornerRadius {
            nw: top,
            ne: top,
            sw: 0,
            se: 0,
        },
        SHINE,
    );
}

/// A round glossy avatar with initials, or with the user's or server's picture
/// when there is one (ticket #69). The signed-in user's is in the brand colour.
pub fn avatar(
    ui: &mut Ui,
    name: &str,
    initials: &str,
    size: f32,
    own: bool,
    picture: Option<&egui::TextureHandle>,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if let Some(texture) = picture {
        egui::Image::new(egui::load::SizedTexture::new(
            texture.id(),
            Vec2::splat(size),
        ))
        .corner_radius(0.5 * size)
        .paint_at(ui, rect);
        ui.painter()
            .circle_stroke(rect.center(), 0.5 * size - 0.5, Stroke::new(1.0, EDGE));
        return;
    }
    let fill = if own { BRAND } else { avatar_color(name) };
    let painter = ui.painter();
    painter.circle_filled(rect.center(), 0.5 * size, fill);
    painter.add(Shape::ellipse_filled(
        rect.center() - Vec2::new(0.0, 0.22 * size),
        Vec2::new(0.36, 0.23) * size,
        SHINE,
    ));
    painter.circle_stroke(rect.center(), 0.5 * size - 0.5, Stroke::new(1.0, EDGE));
    let mut font = TextStyle::Button.resolve(ui.style());
    font.size = 0.38 * size;
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials,
        font,
        BRAND_ON,
    );
}

/// One person under a voice channel: avatar, name and what they are doing. The
/// avatar gets a `ring` while they speak. `marks` are the icons at the right
/// edge, each with whether it is shown and what it means.
#[allow(clippy::too_many_arguments)]
pub fn voice_member(
    ui: &mut Ui,
    name: &str,
    initials: &str,
    own: bool,
    picture: Option<&egui::TextureHandle>,
    ring: Option<Color32>,
    marks: &[(bool, Icon, &str)],
    live: bool,
) -> Response {
    const INDENT: f32 = 26.0;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::click());
    response.widget_info(|| {
        let mut label = name.to_string();
        if ring.is_some() {
            label.push_str(", speaking");
        }
        for (_, _, meaning) in marks.iter().filter(|m| m.0) {
            label.push_str(", ");
            label.push_str(meaning);
        }
        if live {
            label.push_str(", streaming");
        }
        WidgetInfo::labeled(Role::Button, true, label)
    });
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let row = rect.with_min_x(rect.left() + INDENT - 6.0);
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(row, 6.0, GLASS_COLORS.control);
    }
    let avatar_rect = Rect::from_center_size(
        egui::pos2(rect.left() + INDENT + 11.0, rect.center().y),
        Vec2::splat(22.0),
    );
    ui.scope_builder(UiBuilder::new().max_rect(avatar_rect), |ui| {
        avatar(ui, name, initials, 22.0, own, picture);
    });
    if let Some(color) = ring {
        ui.painter()
            .circle_stroke(avatar_rect.center(), 12.0, Stroke::new(2.0, color));
    }

    let mut right = rect.right() - 6.0;
    if live {
        let mut font = TextStyle::Button.resolve(ui.style());
        font.size = 10.0;
        let text = ui
            .painter()
            .layout_no_wrap("LIVE".into(), font, Color32::WHITE);
        let pill = Rect::from_min_max(
            egui::pos2(right - text.size().x - 10.0, rect.center().y - 8.0),
            egui::pos2(right, rect.center().y + 8.0),
        );
        ui.painter().rect_filled(pill, 8.0, GLASS_COLORS.error);
        let at = pill.center() - 0.5 * text.size();
        ui.painter().galley(at, text, Color32::WHITE);
        right = pill.left() - 4.0;
    }
    for (_, icon, _) in marks.iter().rev().filter(|m| m.0) {
        let center = egui::pos2(right - 8.0, rect.center().y);
        icon.paint(
            ui.painter(),
            center,
            16.0,
            GLASS_COLORS.on_surface_muted,
            true,
        );
        right -= 20.0;
    }

    let left = avatar_rect.right() + 8.0;
    let mut job = LayoutJob::simple_singleline(
        name.into(),
        TextStyle::Body.resolve(ui.style()),
        if ring.is_some() {
            GLASS_COLORS.on_surface
        } else {
            GLASS_COLORS.on_surface_muted
        },
    );
    job.wrap = TextWrapping::truncate_at_width((right - left).max(0.0));
    let text = ui.painter().layout_job(job);
    let at = egui::pos2(left, rect.center().y - 0.5 * text.size().y);
    ui.painter().galley(at, text, GLASS_COLORS.on_surface);
    response
}

/// A compact icon button of the call controls. Unlike `IconButton`, it shows
/// whether what it controls is on, or needs attention.
pub struct Tool {
    icon: Icon,
    label: String,
    width: Option<f32>,
    active: bool,
    danger: bool,
}

impl Tool {
    /// The label is the tooltip, and what screen readers read.
    pub fn new(icon: Icon, label: impl Into<String>) -> Self {
        Self {
            icon,
            label: label.into(),
            width: None,
            active: false,
            danger: false,
        }
    }

    /// Fill the button in the brand colour: what it controls is on.
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    /// Show the icon in red.
    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    /// A button `width` wide that is filled at rest, not just when hovered.
    pub fn wide(mut self, width: f32) -> Self {
        self.width = Some(width);
        self
    }
}

impl Widget for Tool {
    fn ui(self, ui: &mut Ui) -> Response {
        let size = Vec2::new(self.width.unwrap_or(28.0), 28.0);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        response.widget_info(|| {
            WidgetInfo::labeled(Role::Button, ui.is_enabled(), self.label.as_str())
        });
        if ui.is_rect_visible(rect) {
            let hovered = response.hovered() || response.has_focus();
            let fill = if self.active {
                BRAND
            } else if hovered {
                SELECTED
            } else if self.width.is_some() {
                GLASS_COLORS.control
            } else {
                Color32::TRANSPARENT
            };
            let color = if self.active {
                BRAND_ON
            } else if self.danger {
                GLASS_COLORS.error
            } else {
                GLASS_COLORS.on_surface
            };
            ui.painter().rect_filled(rect, 6.0, fill);
            if response.has_focus() {
                ui.painter()
                    .rect_stroke(rect, 6.0, Stroke::new(2.0, BRAND), StrokeKind::Inside);
            }
            self.icon
                .paint(ui.painter(), rect.center(), 19.0, color, true);
        }
        response
            .on_hover_text(self.label.as_str())
            .on_disabled_hover_text(self.label)
    }
}

fn avatar_color(name: &str) -> Color32 {
    let sum = name
        .bytes()
        .fold(0usize, |sum, b| sum.wrapping_mul(17).wrapping_add(b.into()));
    AVATARS[sum % AVATARS.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_always_has_the_same_avatar_colour() {
        assert_eq!(avatar_color("marina"), avatar_color("marina"));
        assert!(AVATARS.contains(&avatar_color("")));
    }

    #[test]
    fn small_buttons_are_as_high_as_their_target() {
        for part in [
            Part::Panel,
            Part::Rail,
            Part::Mini,
            Part::Emoji,
            Part::Composer,
        ] {
            let theme = Glass::theme(part);
            let target = theme.tokens().touch_target;
            let state = Interaction::default();
            let button = theme.button(ButtonVariant::Tonal, state);
            let destructive = theme.destructive_button(ButtonVariant::Text, state);
            assert_eq!((button.height, destructive.height), (target, target));
        }
    }
}
