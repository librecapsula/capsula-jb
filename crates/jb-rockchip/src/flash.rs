//! Flash a GPT partition or restore raw GPT and idblock sectors.

use crate::backup::CHUNK_SECTORS;
use crate::gpt::Gpt;
use jb_core::backup_store::read_verified;
use jb_core::progress::{Progress, ProgressFn};
use jb_core::scenario::RestoreItem;
use rockusb::loader::LoaderSession;
use rockusb::{Error as UsbError, Transport};
use std::io::Read;
use std::path::Path;

/// Write an image into a partition: the image is zero-padded up to the
/// partition size. An image larger than the partition is an error.
/// The write is chunked so progress reporting works during the transfer.
pub fn write_partition_padded<T: Transport>(
    s: &mut LoaderSession<T>,
    gpt: &Gpt,
    part: &str,
    image: &Path,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    write_partition(s, gpt, part, image, None, progress)
}

/// Recheck the confirmed size and digest before sending any bytes of this
/// partition. In particular, never zero-pad a truncated backup image.
pub fn write_restore_item<T: Transport>(
    s: &mut LoaderSession<T>,
    gpt: &Gpt,
    item: &RestoreItem,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    write_partition(
        s,
        gpt,
        &item.partition,
        &item.image,
        Some((item.size, &item.sha256)),
        progress,
    )
}

fn write_partition<T: Transport>(
    s: &mut LoaderSession<T>,
    gpt: &Gpt,
    part: &str,
    image: &Path,
    expected: Option<(u64, &str)>,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    let e = gpt
        .find(part)
        .ok_or_else(|| UsbError::Loader(format!("в GPT колонки нет раздела {part}")))?;
    let psize = e
        .sectors
        .checked_mul(512)
        .ok_or_else(|| UsbError::Loader(format!("{part}: слишком большой раздел")))?;
    let fsize = match expected {
        Some((size, _)) => size,
        None => std::fs::metadata(image)?.len(),
    };
    if fsize > psize {
        return Err(UsbError::Loader(format!(
            "{part}: образ {} больше раздела ({psize} байт)",
            image.display()
        )));
    }
    let psize = usize::try_from(psize)
        .map_err(|_| UsbError::Loader(format!("{part}: раздел не влезает в память")))?;
    progress(Progress::PartitionStart {
        name: part.to_string(),
        sectors: e.sectors,
    });
    let mut data = if let Some((size, digest)) = expected {
        read_verified(image, size, digest)
            .map_err(|e| UsbError::Loader(format!("{part}: {e:#}")))?
    } else {
        let mut bytes = vec![0; fsize as usize];
        std::fs::File::open(image)?.read_exact(&mut bytes)?;
        bytes
    };
    data.resize(psize, 0);
    write_chunks(s, e.first_lba, part, &data, progress)
}

/// Write raw sectors at a fixed LBA — the restore path for what is
/// not a GPT partition: the table itself (LBA 1, 34 sectors) and the
/// idblock (LBA 0x40). `name` labels the progress lines. Chunked like
/// a partition write.
pub fn write_lba_image<T: Transport>(
    s: &mut LoaderSession<T>,
    lba: u32,
    name: &str,
    data: &[u8],
    progress: ProgressFn,
) -> rockusb::Result<()> {
    if data.is_empty() || !data.len().is_multiple_of(512) {
        return Err(UsbError::Loader(format!(
            "{name}: размер не кратен сектору ({})",
            data.len()
        )));
    }
    progress(Progress::PartitionStart {
        name: name.to_string(),
        sectors: (data.len() / 512) as u64,
    });
    write_chunks(s, lba.into(), name, data, progress)
}

/// Both callers supply whole sectors. Check the entire address range
/// before sending the first chunk, even when only the tail would wrap.
fn write_chunks<T: Transport>(
    s: &mut LoaderSession<T>,
    start: u64,
    name: &str,
    data: &[u8],
    progress: ProgressFn,
) -> rockusb::Result<()> {
    let sectors = (data.len() / 512) as u64;
    if start.saturating_add(sectors) > u64::from(u32::MAX) + 1 {
        return Err(UsbError::Loader(format!(
            "{name}: LBA за пределами u32-протокола"
        )));
    }
    let mut done = 0;
    for chunk in data.chunks(CHUNK_SECTORS as usize * 512) {
        s.write_lba((start + done) as u32, chunk)?;
        done += (chunk.len() / 512) as u64;
        progress(Progress::PartitionProgress {
            name: name.to_string(),
            done,
            total: sectors,
        });
    }
    progress(Progress::PartitionDone {
        name: name.to_string(),
    });
    Ok(())
}

/// Firmware must read back byte-for-byte before moving to the next partition.
pub fn write_verified<T: Transport>(
    s: &mut LoaderSession<T>,
    lba: u32,
    name: &str,
    data: &[u8],
    progress: ProgressFn,
) -> rockusb::Result<()> {
    write_lba_image(s, lba, name, data, progress)?;
    let name = format!("проверка {name}");
    let sectors = (data.len() / 512) as u64;
    progress(Progress::PartitionStart {
        name: name.clone(),
        sectors,
    });
    let mut done = 0;
    let mut buf = vec![0; data.len().min(CHUNK_SECTORS as usize * 512)];
    for expected in data.chunks(buf.len()) {
        let actual = &mut buf[..expected.len()];
        s.read_lba(lba + done as u32, actual)?;
        if actual != expected {
            return Err(UsbError::Loader(format!("{name}: данные не совпадают")));
        }
        done += (expected.len() / 512) as u64;
        progress(Progress::PartitionProgress {
            name: name.clone(),
            done,
            total: sectors,
        });
    }
    progress(Progress::PartitionDone { name });
    Ok(())
}
