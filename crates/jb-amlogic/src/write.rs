//! The chunked partition write (flasher.sh `write_big_to_flash`
//! mechanics): erase the full resolved physical partition range, then
//! per BBT good-run chunk — an identify keepalive, `download mem` into
//! RAM (the TPL channel) + media packets + `download get_status`, and
//! one `nand write` at the run's PHYSICAL offset.
//!
//! THE ERASE/WRITE ARITHMETIC MISMATCH (measured live, 2026-11-01): in
//! this u-boot `nand write`/`nand read` take a PHYSICAL start offset
//! and count the length over the LOGICAL space (bad blocks are skipped,
//! the same space `store size` reports), while `nand erase` takes a
//! PHYSICAL address range — it skips bad blocks on the way but does not
//! extend the range. Inside a partition with bad blocks, an erase of
//! the image size covers fewer PEBs than the write lays down: the tail
//! keeps stale erase headers with an old image sequence number, and
//! UBI refuses to attach ("bad image sequence number ... in PEB ...") —
//! the stock system then reformats the partition ("default file-system
//! created") and falls into factory mode. Therefore the erase ALWAYS
//! covers the full physical partition range, every write chunk is
//! resolved through the BBT to a run with ZERO bad PEBs inside (so the
//! physical start offset and the logical seek match exactly), and after
//! the write every physical PEB is either ours or clean 0xFF (free for
//! UBI).
//!
//! A session death mid-chunk leaves that chunk's flash state
//! undefined, and reprogramming a partially programmed page corrupts
//! it — so any retry starts with the FULL erase and writes from zero.
//! The write fits one session (~13 s for the whole data partition),
//! which makes the all-or-nothing restart cheap.

use amlogic::bbt::{BadBlockTable, ResolvedPartition};
use amlogic::store::NAND_WRITE_CHUNK;
use amlogic::{AmlogicSession, Transport, nand};
use anyhow::ensure;
use std::io::{Read, Seek, SeekFrom};

/// The state of the chunked partition write (lives between windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteState {
    /// Image bytes acknowledged by `nand write` (the status was
    /// received). Reset to zero by every full erase.
    pub written: usize,
    /// The partition must be (re-)erased before writing: the initial
    /// state, and the state after any session death — a retry always
    /// starts with the full erase (see the module docs).
    pub need_erase: bool,
}

impl WriteState {
    pub fn fresh() -> Self {
        WriteState {
            written: 0,
            need_erase: true,
        }
    }
}

/// One write pass: erase the FULL physical partition range (if due)
/// and write the image through BBT-resolved good runs of at most
/// [`NAND_WRITE_CHUNK`] — each run: identify-keepalive, `download mem`
/// into RAM (the TPL channel) + media packets + `download get_status` +
/// `nand write` at the run's PHYSICAL offset. All runs are resolved and
/// validated before the first erase, so an image larger than the live
/// good capacity fails without touching the device.
///
/// The pass lasts until the end of the image or until the session dies
/// (no artificial budgets). `off`/`erase_len` are the PHYSICAL resolved
/// partition range. Returns `true` when the image is written in full;
/// `Ok(false)` — the session died: reconnect the board and call again
/// (state in `st`; the retry re-erases and restarts from zero);
/// disk/source errors are `Err`.
#[allow(clippy::too_many_arguments)]
pub fn write_data_pass<T: Transport>(
    s: &mut AmlogicSession<T>,
    image: &mut (impl Read + Seek),
    off: u32,
    erase_len: u32,
    total: usize,
    st: &mut WriteState,
    bbt: &BadBlockTable,
    progress: &dyn Fn(usize),
) -> anyhow::Result<bool> {
    let page = nand::PAGE_SIZE as usize;
    ensure!(
        total > 0 && total.is_multiple_of(page),
        "размер образа некратен странице"
    );
    ensure!(
        off.is_multiple_of(nand::PAGE_SIZE),
        "смещение записи некратно странице"
    );
    ensure!(
        erase_len.is_multiple_of(nand::PAGE_SIZE),
        "erase-диапазон некратен странице"
    );
    let total_u32 = u32::try_from(total)
        .map_err(|_| anyhow::anyhow!("размер образа не помещается в 32 бита"))?;
    ensure!(
        erase_len >= total_u32
            && off
                .checked_add(erase_len)
                .is_some_and(|end| end <= nand::NAND_SIZE),
        "erase-диапазон не накрывает образ или выходит за NAND"
    );
    let good = bbt.good_bytes_in(off, erase_len)?;
    ensure!(
        total_u32 <= good,
        "образ ({total:#x}) больше живой логической ёмкости раздела ({good:#x})"
    );
    // Resolve every physical run up front: a layout/BBT error must not
    // leave a partially erased partition.
    let runs = bbt.good_runs(off, erase_len, 0, total_u32, NAND_WRITE_CHUNK as u32)?;
    ensure!(
        image.seek(SeekFrom::End(0))? == total as u64,
        "длина файла не совпала с размером образа"
    );
    if st.need_erase {
        // The full physical range, not the image remainder: stale PEBs
        // with an old image sequence number make UBI refuse the whole
        // partition (see the module docs). Whatever has been written
        // before is erased along with it — the write restarts from
        // zero.
        if let Err(e) = s.nand_erase(off, erase_len) {
            if !e.is_transport_loss() {
                return Err(e.into());
            }
            log::warn!("amlogic: nand erase {off:#x}+{erase_len:#x} не дожился (окно?): {e}");
            st.need_erase = true;
            st.written = 0;
            return Ok(false);
        }
        st.need_erase = false;
        st.written = 0;
    }
    // Erasing can expose a newly bad PEB. A skip-bad write with a stale
    // run would then spill past its end, possibly into the next partition.
    if st.written == 0 {
        match s.read_bbt() {
            Ok(current) => ensure!(
                &current == bbt,
                "BBT изменилась после стирания, запись остановлена"
            ),
            Err(e) if e.is_transport_loss() => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    let mut buf = vec![0u8; NAND_WRITE_CHUNK];
    for run in runs {
        let start = run.logical_off as usize;
        let len = run.len as usize;
        if start + len <= st.written {
            continue;
        }
        ensure!(
            start >= st.written,
            "позиция прохода записи не совпала с границей хорошего прогона"
        );
        // keepalive: identify resets the gadget idle timer before a
        // chunk (the nand write that follows is silent on the device)
        if let Err(e) = s.identify() {
            if !e.is_transport_loss() {
                return Err(e.into());
            }
            log::warn!("amlogic: identify не дожился (окно?): {e}");
            st.need_erase = true;
            st.written = 0;
            return Ok(false);
        }
        image.seek(SeekFrom::Start(start as u64))?;
        image.read_exact(&mut buf[..len])?;
        let mut cursor = std::io::Cursor::new(&buf[..len]);
        if let Err(e) = s.write_nand_chunk(amlogic::RAM_SCRATCH, run.phys_off, len, &mut cursor) {
            if !e.is_transport_loss() {
                return Err(e.into());
            }
            log::warn!(
                "amlogic: кусок {:#x}+{len:#x} (образ {start:#x}) не дожился (окно?): {e}",
                run.phys_off
            );
            // the chunk's flash state is undefined — the retry erases
            // the whole partition and starts over
            st.need_erase = true;
            st.written = 0;
            return Ok(false);
        }
        st.written = start + len;
        progress(st.written);
    }
    ensure!(
        st.written == total,
        "не все прогоны записи покрыли образ ({:#x} из {total:#x})",
        st.written
    );
    Ok(true)
}

/// Independent read-back phase. A lost window may repeat a read, never
/// an erase. Resume only after complete, byte-for-byte verified stages.
pub(crate) fn verify_pass<T: Transport>(
    s: &mut AmlogicSession<T>,
    part: &ResolvedPartition,
    bbt: &BadBlockTable,
    image: &[u8],
    verified: &mut usize,
    progress: &dyn Fn(usize),
) -> anyhow::Result<bool> {
    ensure!(
        image.len() == part.logical_size as usize && *verified <= image.len(),
        "неверный размер образа для проверки {}",
        part.name
    );
    while *verified < image.len() {
        let start = *verified;
        let len = (image.len() - start).min(nand::READ_STAGE_MAIN);
        let mut buf = Vec::with_capacity(len);
        match s.read_nand_good_runs(
            bbt,
            part.off,
            part.physical_size,
            start as u32,
            len as u32,
            &mut buf,
            &|_| {},
        ) {
            Err(e) if e.is_transport_loss() => return Ok(false),
            Err(e) => return Err(e.into()),
            Ok(n) => ensure!(
                n == len && buf.len() == len,
                "короткое контрольное чтение {}",
                part.name
            ),
        }
        let expected = &image[start..start + len];
        if let Some(i) = buf.iter().zip(expected).position(|(a, b)| a != b) {
            anyhow::bail!(
                "{}: NAND отличается от образа по логическому смещению {:#x}",
                part.name,
                start + i
            );
        }
        *verified += len;
        progress(*verified);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use amlogic::req;
    use amlogic::{MockTransport, Step};

    fn empty_bbt() -> BadBlockTable {
        BadBlockTable::empty()
    }

    fn command(text: &str) -> Vec<u8> {
        let mut payload = vec![0; 64];
        payload[..text.len()].copy_from_slice(text.as_bytes());
        payload
    }

    fn ok_64() -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[..7].copy_from_slice(b"success");
        r
    }

    fn ok_512() -> Vec<u8> {
        let mut r = vec![0u8; amlogic::BULK_REPLY_LEN];
        r[..7].copy_from_slice(b"success");
        r
    }

    fn media_head(len: usize, seq: u32, sum: u32) -> Vec<u8> {
        let mut head = vec![0u8; 0x20];
        head[0..4].copy_from_slice(&0u32.to_le_bytes());
        head[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        head[8..12].copy_from_slice(&seq.to_le_bytes());
        head[12..16].copy_from_slice(&sum.to_le_bytes());
        head[16..18].copy_from_slice(&0x00efu16.to_le_bytes());
        head[18..20].copy_from_slice(&0x0100u16.to_le_bytes());
        head
    }

    const OFF: u32 = 0x0b20_0000;
    /// 256 КиБ: один кусок NAND_WRITE_CHUNK.
    const TOTAL: usize = 0x4_0000;
    /// Полный физический диапазон «раздела» больше образа — параметр
    /// должен дойти до команды erase без пересчёта.
    const ERASE_LEN: u32 = 0x8_0000;

    fn identify_step() -> Step {
        Step::ControlIn(req::IDENTIFY_HOST, 0, 0, vec![0, 7, 0, 16])
    }

    fn chunk_steps(image: &[u8], off: u32, total: usize) -> Vec<Step> {
        let mut steps = vec![
            Step::ControlOut(
                req::TPL_CMD,
                0,
                1,
                command(&format!("download mem 0x1080000 normal {total:#x}")),
            ),
            Step::ControlIn(req::TPL_STAT, 0, 0, ok_64()),
        ];
        for seq in 0..(total / amlogic::MEDIA_CHUNK) {
            let part = &image[seq * amlogic::MEDIA_CHUNK..(seq + 1) * amlogic::MEDIA_CHUNK];
            steps.push(Step::ControlOut(
                req::WRITE_MEDIA,
                1,
                0xffff,
                media_head(amlogic::MEDIA_CHUNK, seq as u32, amlogic::add_sum(part)),
            ));
            steps.push(Step::BulkOut(part.to_vec()));
            steps.push(Step::BulkIn(b"OK!!\0".to_vec()));
        }
        steps.push(Step::ControlOut(
            req::BULKCMD,
            0,
            2,
            command("download get_status"),
        ));
        steps.push(Step::BulkIn(ok_512()));
        steps.push(Step::ControlOut(
            req::BULKCMD,
            0,
            2,
            command(&format!("echo; nand write 0x1080000 {off:#x} {total:#x}")),
        ));
        steps.push(Step::BulkIn(ok_512()));
        steps
    }

    fn bbt_steps(bad: &[u32]) -> Vec<Step> {
        use amlogic::bbt::{BBT_RSV_OFF, BLOCK_COUNT, PEB_SIZE};
        let mut steps = Vec::new();
        for i in 0..4 {
            let off = BBT_RSV_OFF + i * PEB_SIZE;
            steps.push(identify_step());
            for cmd in [
                format!("echo; mw.b 0x1080000 0xa5 {PEB_SIZE:#x}"),
                format!("echo; nand read 0x1080000 {off:#x} {PEB_SIZE:#x}"),
                format!("upload mem 0x1080000 normal {PEB_SIZE:#x}"),
            ] {
                steps.push(Step::ControlOut(req::BULKCMD, 0, 2, command(&cmd)));
                steps.push(Step::BulkIn(ok_512()));
            }
            let mut raw = vec![0xff; PEB_SIZE as usize];
            if i == 0 {
                raw[..BLOCK_COUNT].fill(0);
                for &peb in bad {
                    raw[peb as usize] = 2;
                }
            }
            for chunk in raw.chunks(amlogic::UPLOAD_SLOT) {
                let mut head = vec![0; 16];
                head[4..8].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
                steps.push(Step::ControlIn(
                    req::READ_MEDIA,
                    4096,
                    chunk.len().div_ceil(4096) as u16,
                    head,
                ));
                steps.push(Step::BulkIn(chunk.to_vec()));
            }
        }
        steps
    }

    fn erase_with_bbt(off: u32, len: u32, bad: &[u32]) -> Vec<Step> {
        let mut steps = vec![
            Step::ControlOut(
                req::BULKCMD,
                0,
                2,
                command(&format!("echo; nand erase {off:#x} {len:#x}")),
            ),
            Step::BulkIn(ok_512()),
        ];
        steps.extend(bbt_steps(bad));
        steps
    }

    fn erase_step() -> Vec<Step> {
        erase_with_bbt(OFF, ERASE_LEN, &[])
    }

    #[test]
    fn newly_bad_peb_after_erase_stops_before_programming() {
        let steps = erase_with_bbt(OFF, ERASE_LEN, &[OFF / amlogic::bbt::PEB_SIZE]);
        let mut s = AmlogicSession::new(MockTransport::new(steps), 0x81, 2);
        let mut src = std::io::Cursor::new(vec![0; TOTAL]);
        let err = write_data_pass(
            &mut s,
            &mut src,
            OFF,
            ERASE_LEN,
            TOTAL,
            &mut WriteState::fresh(),
            &empty_bbt(),
            &|_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("BBT"));
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }

    /// Полный проход: erase всего физического диапазона + keepalive +
    /// кусок (TPL arm + media-пакеты + get_status + nand write).
    #[test]
    fn write_data_pass_completes_a_range() {
        let image = vec![0x5au8; TOTAL];
        let mut steps = erase_step();
        steps.push(identify_step());
        steps.extend(chunk_steps(&image, OFF, TOTAL));
        let mut s = AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02);
        let mut src = std::io::Cursor::new(image);
        let mut st = WriteState::fresh();
        let done = write_data_pass(
            &mut s,
            &mut src,
            OFF,
            ERASE_LEN,
            TOTAL,
            &mut st,
            &empty_bbt(),
            &|_| {},
        )
        .unwrap();
        assert!(done);
        assert_eq!((st.written, st.need_erase), (TOTAL, false));
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }

    /// Смерть посреди куска: следующий проход ПОВТОРЯЕТ полный erase
    /// (состояние флеша неопределено, перезапись нестёртого портит
    /// страницы) и пишет с нуля.
    #[test]
    fn restart_after_a_mid_chunk_death_repeats_the_full_erase() {
        let image = vec![0x22u8; TOTAL];
        // проход 1: erase прошёл, кусок умер на media-фазе (сразу после
        // TPL arm) — состояние куска во флеше неопределено
        let mut steps = erase_step();
        steps.push(identify_step());
        steps.push(Step::ControlOut(
            req::TPL_CMD,
            0,
            1,
            command(&format!("download mem 0x1080000 normal {TOTAL:#x}")),
        ));
        steps.push(Step::ControlIn(req::TPL_STAT, 0, 0, ok_64()));
        let mut s = AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02);
        let mut src = std::io::Cursor::new(image.clone());
        let mut st = WriteState::fresh();
        let done = write_data_pass(
            &mut s,
            &mut src,
            OFF,
            ERASE_LEN,
            TOTAL,
            &mut st,
            &empty_bbt(),
            &|_| {},
        )
        .unwrap();
        assert!(!done);
        assert_eq!((st.written, st.need_erase), (0, true));

        // проход 2: полный erase ещё раз, писать с нуля
        steps = erase_step();
        steps.push(identify_step());
        steps.extend(chunk_steps(&image, OFF, TOTAL));
        let mut s = AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02);
        let mut src = std::io::Cursor::new(image);
        let done = write_data_pass(
            &mut s,
            &mut src,
            OFF,
            ERASE_LEN,
            TOTAL,
            &mut st,
            &empty_bbt(),
            &|_| {},
        )
        .unwrap();
        assert!(done);
        assert_eq!(st.written, TOTAL);
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }

    /// Erase-диапазон, который не накрывает образ, отвергается до
    /// первого касания USB.
    #[test]
    fn rejects_erase_range_that_does_not_cover_the_image() {
        let mut s = AmlogicSession::new(MockTransport::new(vec![]), 0x81, 0x02);
        let mut src = std::io::Cursor::new(vec![0u8; TOTAL]);
        let mut st = WriteState::fresh();
        let err = write_data_pass(
            &mut s,
            &mut src,
            OFF,
            (TOTAL - 2048) as u32,
            TOTAL,
            &mut st,
            &empty_bbt(),
            &|_| {},
        )
        .expect_err("short erase range must be rejected");
        assert!(err.to_string().contains("erase-диапазон"), "{err}");
        assert_eq!(s.transport().pos, 0);
    }
    fn run_steps(payload: &[u8], phys_off: u32, final_status: &[u8]) -> Vec<Step> {
        let total = payload.len();
        let mut steps = vec![
            Step::ControlOut(
                req::TPL_CMD,
                0,
                1,
                command(&format!("download mem 0x1080000 normal {total:#x}")),
            ),
            Step::ControlIn(req::TPL_STAT, 0, 0, ok_64()),
        ];
        for (seq, part) in payload.chunks(amlogic::MEDIA_CHUNK).enumerate() {
            steps.push(Step::ControlOut(
                req::WRITE_MEDIA,
                1,
                0xffff,
                media_head(part.len(), seq as u32, amlogic::add_sum(part)),
            ));
            steps.push(Step::BulkOut(part.to_vec()));
            steps.push(Step::BulkIn(b"OK!!\0".to_vec()));
        }
        steps.push(Step::ControlOut(
            req::BULKCMD,
            0,
            2,
            command("download get_status"),
        ));
        steps.push(Step::BulkIn(ok_512()));
        steps.push(Step::ControlOut(
            req::BULKCMD,
            0,
            2,
            command(&format!(
                "echo; nand write 0x1080000 {phys_off:#x} {total:#x}"
            )),
        ));
        steps.push(Step::BulkIn(final_status.to_vec()));
        steps
    }

    fn bbt_with(bad: &[u32]) -> BadBlockTable {
        let mut entries = vec![0u8; amlogic::bbt::BLOCK_COUNT];
        for &peb in bad {
            entries[peb as usize] = amlogic::bbt::BLOCK_FACTORY_BAD;
        }
        BadBlockTable::from_entries(entries).unwrap()
    }

    /// Bad blocks inside the partition: every chunk goes to the physical
    /// good-run offset (never to `off + logical_offset`), the full range
    /// is erased once, and no neighbor PE B is touched.
    #[test]
    fn write_data_pass_writes_good_runs_at_physical_offsets() {
        const BASE_PEB: u32 = 1500;
        const PEB: u32 = amlogic::bbt::PEB_SIZE;
        const TOTAL: usize = 3 * PEB as usize;
        let base = BASE_PEB * PEB;
        let erase_len = 6 * PEB;
        let bbt = bbt_with(&[BASE_PEB + 2, BASE_PEB + 3]);
        let image: Vec<u8> = (0..TOTAL).map(|i| ((i / 2048) % 251) as u8).collect();
        let mut steps = erase_with_bbt(base, erase_len, &[BASE_PEB + 2, BASE_PEB + 3]);
        // Good runs: PEBs BASE and BASE+1 are one contiguous 256 KiB
        // run; PEBs BASE+2..+3 are bad; PEB BASE+4 is the next run.
        for (payload, phys_off) in [
            (&image[..2 * PEB as usize], base),
            (&image[2 * PEB as usize..], (BASE_PEB + 4) * PEB),
        ] {
            steps.push(identify_step());
            steps.extend(run_steps(payload, phys_off, b"success\0"));
        }
        let mut s = AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02);
        let mut src = std::io::Cursor::new(image.clone());
        let mut st = WriteState::fresh();
        let progress = std::cell::RefCell::new(Vec::new());
        let done = write_data_pass(
            &mut s,
            &mut src,
            base,
            erase_len,
            TOTAL,
            &mut st,
            &bbt,
            &|n| progress.borrow_mut().push(n),
        )
        .unwrap();
        assert!(done);
        assert_eq!((st.written, st.need_erase), (TOTAL, false));
        assert_eq!(*progress.borrow(), vec![2 * PEB as usize, TOTAL]);
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }

    /// A device rejection is fatal. Retrying erase would be destructive.
    #[test]
    fn write_data_pass_aborts_on_error_inside_a_good_run() {
        const BASE_PEB: u32 = 1600;
        const PEB: u32 = amlogic::bbt::PEB_SIZE;
        const TOTAL: usize = 2 * PEB as usize;
        let base = BASE_PEB * PEB;
        let erase_len = 4 * PEB;
        // PEB BASE+1 is bad, so logical PEB 1 is physical BASE+2.
        let bbt = bbt_with(&[BASE_PEB + 1]);
        let image = vec![0x44u8; TOTAL];
        let mut steps = erase_with_bbt(base, erase_len, &[BASE_PEB + 1]);
        steps.push(identify_step());
        steps.extend(run_steps(&image[..PEB as usize], base, b"success\0"));
        steps.push(identify_step());
        steps.extend(run_steps(
            &image[PEB as usize..],
            (BASE_PEB + 2) * PEB,
            b"failed:\0",
        ));
        let mut s = AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02);
        let mut src = std::io::Cursor::new(image);
        let mut st = WriteState::fresh();
        let err = write_data_pass(
            &mut s,
            &mut src,
            base,
            erase_len,
            TOTAL,
            &mut st,
            &bbt,
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<amlogic::Error>(),
            Some(amlogic::Error::CommandFailed(_))
        ));
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }

    /// An image larger than the live good capacity is rejected before
    /// the erase command touches USB.
    #[test]
    fn write_data_pass_validates_capacity_before_erase() {
        const BASE_PEB: u32 = 1700;
        const PEB: u32 = amlogic::bbt::PEB_SIZE;
        let base = BASE_PEB * PEB;
        let erase_len = 4 * PEB;
        // 2 good PEBs -> capacity 2*PEB; asking for 3*PEB must fail.
        let bbt = bbt_with(&[BASE_PEB + 1, BASE_PEB + 2]);
        let mut s = AmlogicSession::new(MockTransport::new(vec![]), 0x81, 0x02);
        let mut src = std::io::Cursor::new(vec![0u8; 3 * PEB as usize]);
        let mut st = WriteState::fresh();
        let err = write_data_pass(
            &mut s,
            &mut src,
            base,
            erase_len,
            3 * PEB as usize,
            &mut st,
            &bbt,
            &|_| {},
        )
        .expect_err("image must not fit the good capacity");
        assert!(err.to_string().contains("ёмкости"), "{err}");
        assert_eq!(s.transport().pos, 0);
    }
}
