//! Repack a data partition offline. The default uses the same strict
//! path as the application. Explicit --salvage scans without the index
//! and may lose data. Neither mode accesses a device.
//!
//!   cargo run -p jb-amlogic --example fsck_capture -- [--salvage] <capture.bin> [out.img]

use anyhow::Context;
use jb_amlogic::data_image::{build_image, salvage_image};
use jb_core::overlay::Overlay;
use jb_core::progress::Progress;
use std::path::Path;
use ubifs::reader::Ubifs;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let salvage = args.next_if(|s| s == "--salvage").is_some();
    let Some(capture) = args.next() else {
        anyhow::bail!("usage: fsck_capture [--salvage] <capture.bin> [out.img]");
    };
    let out = args.next().unwrap_or_else(|| "/tmp/fsck-data.bin".into());
    let capacity = std::fs::metadata(&capture)?.len();

    let progress = |ev: Progress| {
        if let Progress::Step(msg) = ev {
            println!("{msg}");
        }
    };
    let files = Overlay::new(
        jb_core::model::Model::CapsulaMiniAmlogic,
        format!("capsula-jb fsck {}\n", std::process::id()),
        &Default::default(),
    )
    .files;
    let base = Path::new(&capture);
    let path = Path::new(&out);
    if salvage {
        salvage_image(base, path, capacity, &files, &progress)
    } else {
        build_image(Some(base), path, capacity, &files, &progress)
    }
    .context("сборка патченного образа")?;
    println!(
        "образ собран: {out} ({} байт)",
        std::fs::metadata(&out)?.len()
    );

    // strict re-read of the result: the repaired volume must open
    let raw = std::fs::read(&out)?;
    let dump = jb_amlogic::data_image::parse_data_dump(&raw)?;
    let fs = Ubifs::new_with_volume_size(dump.volume_lebs(0), dump.vtbl[0].reserved_pebs)?;
    fs.verify()?;
    println!("строгая проверка собранного образа: ok");
    Ok(())
}
