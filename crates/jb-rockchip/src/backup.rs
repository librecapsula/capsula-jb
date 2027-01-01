//! Full GPT partition dump (the LibreRD method).
//! Bring-up (MaskROM -> loader into RAM -> signatures) is done by the
//! session BEFORE this is called.

use crate::session::read_gpt;
use jb_core::backup_catalog::ImageEntry;
use jb_core::config::Config;
use jb_core::progress::{Progress, ProgressFn};
use rockusb::loader::LoaderSession;
use rockusb::{Error as UsbError, Transport};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;

/// Sectors per flash read (4 MiB).
pub const CHUNK_SECTORS: u32 = 8192;
/// Guard sector for the 0xCC check: first one beyond the stock read limit.
pub const GUARD_LBA: u32 = 0x10000;

/// Patch the usbplug read limit in RAM: without it,
/// everything above 0x10000 sectors reads back as 0xCC. Returns the
/// previous value.
pub fn patch_read_limit<T: Transport>(
    s: &mut LoaderSession<T>,
    config: &Config,
    progress: ProgressFn,
) -> rockusb::Result<u32> {
    let total = s.flash_detect()?.sector_total;
    set_read_limit(s, config, total, progress)
}

fn set_read_limit<T: Transport>(
    s: &mut LoaderSession<T>,
    config: &Config,
    total: u32,
    progress: ProgressFn,
) -> rockusb::Result<u32> {
    if total <= 34 {
        return Err(UsbError::WrongMode(format!(
            "usbplug отдал бредовый размер флеша: {total} секторов"
        )));
    }
    let addr = config.usbplug.read_limit_addr;
    let mut cur = [0u8; 4];
    s.read_mem(addr, &mut cur)?;
    let old = u32::from_le_bytes(cur);
    if old != total {
        progress(Progress::Step(format!(
            "расширяю предел чтения: {old} → {total} секторов"
        )));
        s.write_mem(addr, &total.to_le_bytes())?;
        let mut chk = [0u8; 4];
        s.read_mem(addr, &mut chk)?;
        if chk != total.to_le_bytes() {
            return Err(UsbError::WrongMode(
                "RAM-патч не применился (проверочное чтение не совпало)".into(),
            ));
        }
    } else {
        progress(Progress::Step(format!(
            "предел чтения уже расширен: {total} секторов"
        )));
    }
    Ok(old)
}

/// 0xCC guard: read one sector beyond the old limit; if the mask is
/// still active the backup would be garbage — refuse.
pub fn cc_guard<T: Transport>(
    s: &mut LoaderSession<T>,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    let mut buf = vec![0u8; 512];
    s.read_lba(GUARD_LBA, &mut buf)?;
    if buf.iter().all(|&b| b == 0xcc) {
        return Err(UsbError::WrongMode(format!(
            "LBA {GUARD_LBA:#x} читается как 0xCC — RAM-патч не действует"
        )));
    }
    progress(Progress::Step("маска 0xCC снята".into()));
    Ok(())
}

/// Return the full GPT inventory with streamed checksums. The caller adds
/// the serial and publishes the manifest only after checking every file.
pub fn backup<T: Transport>(
    s: &mut LoaderSession<T>,
    config: &Config,
    out_dir: &Path,
    progress: ProgressFn,
    restricted: bool,
) -> rockusb::Result<Vec<ImageEntry>> {
    if restricted {
        return Err(UsbError::WrongMode(
            "Загрузчик не позволяет снять бэкап.".into(),
        ));
    }
    let sectors_total = s.flash_detect()?.sector_total;
    set_read_limit(s, config, sectors_total, progress)?;
    cc_guard(s, progress)?;
    let (gpt, gpt_raw) = read_gpt(s, progress)?;

    std::fs::create_dir_all(out_dir)?;
    if out_dir
        .join(jb_core::backup_catalog::MANIFEST)
        .try_exists()?
    {
        return Err(UsbError::Loader("в каталоге уже есть бэкап".into()));
    }
    std::fs::write(out_dir.join(".gpt.bin"), &gpt_raw)?;
    std::fs::write(out_dir.join("partition_table.tsv"), gpt.to_tsv())?;
    // The idblock is outside the GPT partitions.
    progress(Progress::Step(
        "служебная таблица загрузки (idblock)".into(),
    ));
    let mut idblock = vec![0u8; 4 * 512];
    s.read_lba(0x40, &mut idblock)?;
    std::fs::write(out_dir.join("idblock.bin"), &idblock)?;
    progress(Progress::Step(format!(
        "разделов: {}, флеш: {} секторов",
        gpt.entries.len(),
        sectors_total
    )));

    let mut images = Vec::with_capacity(gpt.entries.len());
    // Reuse one buffer for all partitions; the final chunk can be short.
    let mut chunk = vec![0u8; CHUNK_SECTORS as usize * 512];
    for e in &gpt.entries {
        let file_name = jb_core::backup_store::image_name(e.idx, &e.name);
        let path = out_dir.join(&file_name);
        let total = e
            .sectors
            .checked_mul(512)
            .ok_or_else(|| UsbError::Loader(format!("{}: слишком большой раздел", e.name)))?;
        progress(Progress::TransferStart {
            name: e.name.clone(),
            bytes: total,
        });
        let mut out = std::fs::File::create(&path)?;
        let mut hasher = Sha256::new();
        let mut done: u64 = 0;
        while done < e.sectors {
            let n = (e.sectors - done).min(CHUNK_SECTORS as u64) as usize;
            let lba = u32::try_from(e.first_lba + done).map_err(|_| {
                UsbError::Loader(format!("{}: LBA за пределами u32-протокола", e.name))
            })?;
            s.read_lba(lba, &mut chunk[..n * 512])?;
            if done == 0 && chunk[..512].iter().all(|&b| b == 0xcc) {
                let _ = std::fs::remove_file(&path);
                return Err(UsbError::WrongMode(format!(
                    "{}: весь 0xCC — маска активна, дамп негоден",
                    e.name
                )));
            }
            hasher.update(&chunk[..n * 512]);
            out.write_all(&chunk[..n * 512])?;
            done += n as u64;
            progress(Progress::TransferProgress {
                name: e.name.clone(),
                done: done * 512,
                total,
            });
        }
        out.flush()?;
        drop(out);
        let size = std::fs::metadata(&path)?.len();
        if size != total {
            return Err(UsbError::Loader(format!(
                "размер не сошёлся: {file_name} ({size} != {total})"
            )));
        }
        images.push(ImageEntry {
            partition: e.name.clone(),
            file: file_name,
            sha256: hex::encode(hasher.finalize()),
            size,
            complete: true,
        });
        progress(Progress::TransferDone {
            name: e.name.clone(),
        });
    }

    Ok(images)
}
