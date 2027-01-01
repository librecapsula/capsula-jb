//! Small monochrome symbols rasterised once at 3× for HiDPI screens.
use super::{View, image};
use std::sync::LazyLock;
use tiny_skia::{LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub(super) fn shield() -> View<'static> {
    static ICON: LazyLock<image::Handle> = LazyLock::new(|| {
        let mut path = PathBuilder::new();
        path.move_to(4., 6.);
        path.line_to(12., 3.);
        path.line_to(20., 6.);
        path.line_to(20., 13.);
        path.cubic_to(20., 16., 16., 20., 12., 21.);
        path.cubic_to(8., 20., 4., 16., 4., 13.);
        path.close();
        path.move_to(8.5, 12.);
        path.line_to(11., 14.5);
        path.line_to(16., 9.5);
        symbol(path)
    });
    image(&*ICON).width(22).height(22).into()
}

pub(super) fn controls() -> View<'static> {
    static ICON: LazyLock<image::Handle> = LazyLock::new(|| {
        let mut path = PathBuilder::new();
        for (x, y) in [(9., 7.), (15., 17.)] {
            path.move_to(3., y);
            path.line_to(x - 2.5, y);
            path.push_circle(x, y, 2.5);
            path.move_to(x + 2.5, y);
            path.line_to(21., y);
        }
        symbol(path)
    });
    image(&*ICON).width(22).height(22).into()
}

fn symbol(path: PathBuilder) -> image::Handle {
    let mut pixels = Pixmap::new(72, 72).unwrap();
    let stroke = Stroke {
        width: 1.8,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pixels.stroke_path(
        &path.finish().unwrap(),
        &Paint::default(),
        &stroke,
        Transform::from_scale(3., 3.),
        None,
    );
    // Keep the coverage from the mask, use straight RGBA for Iced.
    let mut rgba = pixels.take();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[..3].copy_from_slice(&[111, 130, 165]);
    }
    image::Handle::from_rgba(72, 72, rgba)
}
