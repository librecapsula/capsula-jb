//! Widget styles resolve both variants from Iced's current system theme.
//! No application state or session reset is needed when the OS changes modes.
use iced::widget::text;
use iced::{Color, Theme, color};

#[derive(Clone, Copy)]
pub(super) struct Tone(Color, Color);

impl Tone {
    pub fn get(self, theme: &Theme) -> Color {
        if theme.extended_palette().is_dark {
            self.1
        } else {
            self.0
        }
    }

    pub fn text(self) -> impl Fn(&Theme) -> text::Style {
        move |theme| text::Style {
            color: Some(self.get(theme)),
        }
    }
}

pub(super) const BACKGROUND: Tone = Tone(color!(0xf4f7fc), color!(0x111623));
pub(super) const SURFACE: Tone = Tone(Color::WHITE, color!(0x20293a));
pub(super) const INK: Tone = Tone(color!(0x18223d), color!(0xeff4ff));
pub(super) const MUTED: Tone = Tone(color!(0x596884), color!(0xb2c0da));
pub(super) const LINE: Tone = Tone(color!(0xdce3f0), color!(0x394760));
pub(super) const BLUE: Tone = Tone(color!(0x365bec), color!(0x91adff));
pub(super) const ON_ACCENT: Tone = Tone(Color::WHITE, color!(0x10192a));
pub(super) const TINT: Tone = Tone(color!(0xeaf0ff), color!(0x293858));
pub(super) const DANGER: Tone = Tone(color!(0xb82e44), color!(0xff91a1));
pub(super) const WARNING: Tone = Tone(color!(0x945409), color!(0xffc777));
pub(super) const SUCCESS: Tone = Tone(color!(0x07765f), color!(0x69dfc3));
pub(super) const LOG_BACKGROUND: Tone = Tone(color!(0xe8eef8), color!(0x0b101c));
pub(super) const LOG_TEXT: Tone = Tone(color!(0x354563), color!(0xc8d7f0));

#[test]
fn both_themes_keep_status_and_action_text_legible() {
    for theme in [Theme::Light, Theme::Dark] {
        let check = |text: Tone, background: Tone| {
            let contrast = text.get(&theme).relative_contrast(background.get(&theme));
            assert!(contrast >= 4.5, "{theme} contrast {contrast}");
        };
        for tone in [INK, MUTED, BLUE, DANGER, SUCCESS, WARNING] {
            check(tone, SURFACE);
            check(tone, BACKGROUND);
        }
        check(LOG_TEXT, LOG_BACKGROUND);
        check(ON_ACCENT, BLUE);
        check(ON_ACCENT, DANGER);
        check(ON_ACCENT, SUCCESS);
        check(ON_ACCENT, MUTED);
    }
}
