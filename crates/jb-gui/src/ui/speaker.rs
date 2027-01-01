//! Front-facing photos shared by the picker and the USB connection screen.
use super::{Message, Model, View};
use iced::advanced::{Layout, Widget, layout, mouse, renderer, widget::Tree};
use iced::widget::image::Handle;
use iced::{Fill, Length, Rectangle, Renderer, Size, Theme};
use image::{Rgba, RgbaImage};
use std::sync::LazyLock;

pub(super) fn speaker(model: Model, height: u32) -> View<'static> {
    View::new(Speaker { model, height })
}

struct Speaker {
    model: Model,
    height: u32,
}

// Resolve the variant at draw time, just like the surrounding card colors.
impl Widget<Message, Theme, Renderer> for Speaker {
    fn size(&self) -> Size<Length> {
        Size::new(Fill, self.height.into())
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, Fill, self.height)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let image = iced::widget::image(photo(self.model, theme));
        Widget::<Message, _, _>::draw(
            &image, tree, renderer, theme, style, layout, cursor, viewport,
        );
    }
}

fn photo(model: Model, theme: &Theme) -> &'static Handle {
    static CAPSULA: LazyLock<CapsulaPhotos> = LazyLock::new(capsula);
    static DARK_PRESTIGIO: LazyLock<Handle> = LazyLock::new(|| {
        prestigio(include_bytes!(
            "../../../../resources/speakers/prestigio-smartvoice/dark-gray.png"
        ))
    });
    static LIGHT_PRESTIGIO: LazyLock<Handle> = LazyLock::new(|| {
        prestigio(include_bytes!(
            "../../../../resources/speakers/prestigio-smartvoice/light-gray.png"
        ))
    });
    static DARK_MINI: LazyLock<Handle> = LazyLock::new(|| {
        mini(include_bytes!(
            "../../../../resources/speakers/capsula-mini/clock/dark-gray.png"
        ))
    });
    static LIGHT_MINI: LazyLock<Handle> = LazyLock::new(|| {
        mini(include_bytes!(
            "../../../../resources/speakers/capsula-mini/clock/light-gray.png"
        ))
    });

    match (model, theme.extended_palette().is_dark) {
        (Model::Capsula, false) => &CAPSULA.black,
        (Model::Capsula, true) => &CAPSULA.white,
        (Model::CapsulaMiniAmlogic, false) => &DARK_MINI,
        (Model::CapsulaMiniAmlogic, true) => &LIGHT_MINI,
        (Model::PrestigioSmartvoice, false) => &DARK_PRESTIGIO,
        (Model::PrestigioSmartvoice, true) => &LIGHT_PRESTIGIO,
    }
}

fn prestigio(bytes: &[u8]) -> Handle {
    handle(
        image::load_from_memory(bytes)
            .expect("embedded Prestigio SmartVoice photo")
            .thumbnail(400, 400)
            .into_rgba8(),
    )
}

fn handle(pixels: RgbaImage) -> Handle {
    Handle::from_rgba(pixels.width(), pixels.height(), pixels.into_raw())
}

struct CapsulaPhotos {
    black: Handle,
    white: Handle,
}

fn capsula() -> CapsulaPhotos {
    let decode = |bytes: &[u8]| {
        image::load_from_memory(bytes)
            .expect("embedded Capsula photo")
            .crop_imm(120, 60, 400, 500)
            .into_rgba8()
    };
    let mut black = decode(include_bytes!(
        "../../../../resources/speakers/capsula/black.jpg"
    ));
    let mut white = decode(include_bytes!(
        "../../../../resources/speakers/capsula/white.jpg"
    ));

    // Both JPEGs share a silhouette on white. The red channel of the black
    // speaker stays below 150, even on the blue LED ring. Use it as a mask
    // so the white fabric stays opaque on a dark card.
    for (dark, light) in black.pixels_mut().zip(white.pixels_mut()) {
        if dark[0] > 150 {
            let alpha = 255 - dark[0];
            // Matching grays belong to the shadow. Keep a soft edge where
            // the two photos differ at the outline of the speaker.
            if light[0].abs_diff(dark[0]) < 20 {
                *light = Rgba([0, 0, 0, alpha]);
            } else {
                light[3] = 2 * alpha;
            }
            *dark = Rgba([0, 0, 0, alpha]);
        }
    }
    CapsulaPhotos {
        black: handle(black),
        white: handle(white),
    }
}

fn mini(bytes: &[u8]) -> Handle {
    // Trim the transparent margins around the clock, glow and shadow.
    handle(
        image::load_from_memory(bytes)
            .expect("embedded Capsula Mini photo")
            .crop_imm(200, 460, 1026, 480)
            .into_rgba8(),
    )
}
