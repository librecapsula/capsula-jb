//! Find the largest workable bulk-IN (READ_LBA) transfer size.
//!
//! nusb enables the WinUSB RAW_IO pipe policy on bulk-IN endpoints, and
//! RAW_IO requests are NOT split by WinUSB: anything above the host
//! stack's maximum transfer size (commonly ~2 MiB) fails instantly with
//! ERROR_INVALID_FUNCTION — which surfaces as `usb: unknown (error 1)`
//! and used to kill the backup at its first 4 MiB chunk on Windows.
//!
//! The example loads the usbplug exactly like the CLI does, patches the
//! read limit, then reads the same LBA with growing chunk sizes. The
//! first failure wedges the data phase (the CBW was already sent, so
//! the device streams into a pipe nobody drains), so the run stops
//! there on purpose — power-cycle the board afterwards to recover.
//!
//!   cargo run -p jb-rockchip --example readsize --release

use jb_core::config::Config;
use jb_core::model::Model;
use jb_rockchip::backup::patch_read_limit;
use jb_rockchip::session::{BringUpError, UsbBus, bring_up};

fn main() -> anyhow::Result<()> {
    let config = Config::embedded();
    let loader = jb_rockchip::loader::embedded()?;
    let mut bus = UsbBus;
    let up = match bring_up(
        &mut bus,
        config,
        loader,
        None,
        jb_rockchip::session::Goal::Detect(Model::Capsula),
        &|_| {},
    ) {
        Ok(v) => v,
        Err(BringUpError::LoaderNotStarted) => anyhow::bail!("Service loader did not start"),
        Err(BringUpError::LimitedCompatibility { serial, .. }) => {
            anyhow::bail!("limited compatibility ({serial}) — this probe needs our usbplug")
        }
        Err(e) => return Err(e.into()),
    };
    if up.firstgen {
        anyhow::bail!("unexpected first-generation persona — this probe needs our usbplug");
    }
    let mut s = up.session;
    let info = s.flash_detect()?;
    println!(
        "usbplug up, flash: {} sectors ({} MiB), block {}",
        info.sector_total,
        info.sector_total / 2 / 1024,
        info.block_size
    );
    patch_read_limit(&mut s, config, &|_| {})?;

    let lba = 0x2000u32; // inside the first partitions, below the stock limit
    for sectors in [1u32, 64, 512, 1024, 2048, 3072, 4096, 6144, 8192, 16384] {
        let mut buf = vec![0u8; sectors as usize * 512];
        let res = s.read_lba(lba, &mut buf);
        let label = format!("{:>5} sectors ({} KiB)", sectors, sectors * 512 / 1024);
        match res {
            Ok(()) => println!("{label}: OK"),
            Err(e) => {
                println!("{label}: FAIL — {e}");
                println!("first failing size reached; the stream is now wedged, stopping");
                return Ok(());
            }
        }
    }
    println!("all sizes up to 16384 sectors (8 MiB) read fine — RAW_IO limit not hit");
    Ok(())
}
