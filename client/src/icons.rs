//! The call icons `carbonis-ui` does not have: a subset of Google's Material
//! Symbols (Rounded, filled; Apache License 2.0, see `fonts/`).

use carbonis_ui::Icon;
use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use egui::{FontData, FontFamily};

const FAMILY: &str = "carbonis call icons";

const fn icon(glyph: char) -> Icon {
    Icon::from_fonts(glyph, FAMILY, FAMILY)
}

pub const MIC: Icon = icon('\u{e31d}');
pub const MIC_OFF: Icon = icon('\u{e02b}');
pub const HEADSET: Icon = icon('\u{e311}');
pub const HEADSET_OFF: Icon = icon('\u{e33a}');
pub const CALL_END: Icon = icon('\u{f0bc}');
pub const VIDEOCAM: Icon = icon('\u{e04b}');
pub const VIDEOCAM_OFF: Icon = icon('\u{e04c}');
pub const SCREEN_SHARE: Icon = icon('\u{e0e2}');
pub const STOP_SCREEN_SHARE: Icon = icon('\u{e0e3}');
pub const GAME: Icon = icon('\u{ea28}');
pub const VOLUME: Icon = icon('\u{e050}');
pub const SIGNAL: Icon = icon('\u{e202}');
pub const EVENT: Icon = icon('\u{e878}');
pub const ACTIVITY: Icon = icon('\u{e87b}');

/// Make the icons available. Call it once, before the first frame.
pub fn install(ctx: &egui::Context) {
    ctx.add_font(FontInsert::new(
        FAMILY,
        FontData::from_static(include_bytes!("../fonts/VoiceIcons.ttf")),
        vec![InsertFontFamily {
            family: FontFamily::Name(FAMILY.into()),
            priority: FontPriority::Highest,
        }],
    ));
}
