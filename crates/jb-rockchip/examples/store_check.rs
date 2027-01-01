//! store_check — validate a backup directory without hardware: what
//! the v2 catalog decides and, if it fails, the exact reason. Run from
//! the repository root:
//!
//!   cargo run -p jb-rockchip --example store_check --release -- backup/capsula/<serial>

use jb_core::backend::Backend;
use jb_core::backup_catalog;
use std::path::Path;

fn main() {
    let Some(dir) = std::env::args().nth(1) else {
        eprintln!("usage: store_check <backup-dir>");
        std::process::exit(2);
    };
    let dir = Path::new(&dir);
    let Some(entry) = backup_catalog::read(dir) else {
        println!("НЕВАЛИДЕН: нет читаемого backup.json (нет бэкапа или старый формат)");
        std::process::exit(1);
    };
    println!(
        "{} · {} · образов {} · служебных файлов {}",
        entry.manifest.model.label(),
        entry.manifest.serial,
        entry.manifest.images.len(),
        entry.manifest.extras.len(),
    );
    match jb_rockchip::platform::Rockchip::new(entry.manifest.model).verify_backup(&entry) {
        Ok(()) => println!("ВАЛИДЕН: суммы полны и сходятся"),
        Err(e) => {
            println!("НЕВАЛИДЕН (verify): {e}");
            std::process::exit(1);
        }
    }
}
