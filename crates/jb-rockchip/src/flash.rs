//! Write pinned bytes and verify every readable sector before advancing.

use crate::backup::{CHUNK_SECTORS, GUARD_LBA};
use crate::gpt::{GptEntry, LBA_SIZE};
use jb_core::progress::{Progress, ProgressFn};
use rockusb::loader::LoaderSession;
use rockusb::{Error as UsbError, Transport};

const CHUNK_BYTES: usize = CHUNK_SECTORS as usize * LBA_SIZE;

pub fn write_partition<T: Transport>(
    s: &mut LoaderSession<T>,
    part: &GptEntry,
    image: &[u8],
    restricted: bool,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    if part.sectors.checked_mul(LBA_SIZE as u64) != Some(image.len() as u64) {
        return Err(UsbError::Loader(format!(
            "{}: размер образа не совпал с размером раздела",
            part.name
        )));
    }
    let lba = u32::try_from(part.first_lba)
        .map_err(|_| UsbError::Loader(format!("{}: LBA за пределами u32-протокола", part.name)))?;
    write_verified(s, lba, &part.name, image, restricted, progress)
}

/// A restricted loader can read only the beginning of the flash. A partition
/// crossing that boundary still gets its readable prefix checked. Never turn
/// an actual read error or a mismatch into an unverified success.
pub fn write_verified<T: Transport>(
    s: &mut LoaderSession<T>,
    lba: u32,
    name: &str,
    data: &[u8],
    restricted: bool,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    if data.is_empty() || !data.len().is_multiple_of(LBA_SIZE) {
        return Err(UsbError::Loader(format!(
            "{name}: неверный размер образа ({} байт)",
            data.len()
        )));
    }
    let sectors = (data.len() / LBA_SIZE) as u64;
    if u64::from(lba) + sectors > u64::from(u32::MAX) + 1 {
        return Err(UsbError::Loader(format!(
            "{name}: LBA за пределами u32-протокола"
        )));
    }
    let readable = if restricted {
        data.len()
            .min(GUARD_LBA.saturating_sub(lba) as usize * LBA_SIZE)
    } else {
        data.len()
    };
    let mut buffer = vec![0; readable.min(CHUNK_BYTES)];
    progress(Progress::WriteStarted { name: name.into() });
    progress(Progress::TransferStart {
        name: name.into(),
        bytes: data.len() as u64,
    });
    let mut done = 0;
    for chunk in data.chunks(CHUNK_BYTES) {
        s.write_lba(lba + (done / LBA_SIZE) as u32, chunk)?;
        done += chunk.len();
        progress(Progress::TransferProgress {
            name: name.into(),
            done: done as u64,
            total: data.len() as u64,
        });
    }
    progress(Progress::TransferDone { name: name.into() });

    if readable > 0 {
        progress(Progress::VerifyStarted { name: name.into() });
        let check = format!("проверка {name}");
        progress(Progress::TransferStart {
            name: check.clone(),
            bytes: readable as u64,
        });
        let mut done = 0;
        for expected in data[..readable].chunks(CHUNK_BYTES) {
            let actual = &mut buffer[..expected.len()];
            s.read_lba(lba + (done / LBA_SIZE) as u32, actual)?;
            if actual != expected {
                return Err(UsbError::Loader(format!("{check}: данные не совпадают")));
            }
            done += expected.len();
            progress(Progress::TransferProgress {
                name: check.clone(),
                done: done as u64,
                total: readable as u64,
            });
        }
        progress(Progress::TransferDone { name: check });
    }
    progress(if readable == data.len() {
        Progress::Verified { name: name.into() }
    } else {
        Progress::Unverified { name: name.into() }
    });
    Ok(())
}
