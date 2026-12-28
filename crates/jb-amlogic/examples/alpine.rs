//! Developer-only companion to alpine/flash-macos.sh. The three pinned
//! files and boot commands correspond to flasher.sh's full Alpine install.
//! No USB by default. Keep this out of the release CLI and GUI.

use amlogic::bbt::{BadBlockTable, PEB_SIZE, ResolvedPartition};
use amlogic::nand::NAND_SIZE;
use anyhow::{Context, Result, bail, ensure};
use jb_amlogic::{capture, env, platform, write};
use jb_core::backup_store::read_verified;
use std::io::{Cursor, stdin};
use std::path::Path;
use std::time::Duration;

const KERNEL: u32 = 0x0120_0000;
const DTB: u32 = 0x02b0_0000;
const UBI: u32 = 0x02c0_0000;

struct Image {
    part: ResolvedPartition,
    bytes: Vec<u8>,
}

impl Image {
    fn load(dir: &Path, file: &str, len: u64, hash: &str, off: u32, end: u32) -> Result<Self> {
        let mut bytes = read_verified(&dir.join(file), len, hash)?;
        let size = (len as u32).next_multiple_of(PEB_SIZE);
        ensure!(size <= end - off, "{file} не помещается в раздел");
        bytes.resize(size as usize, 0xff);
        let part = ResolvedPartition {
            name: file.into(),
            off,
            physical_size: end - off,
            logical_size: size,
        };
        log::info!("{file} → {off:#010x}..{end:#010x}, запись {size:#x} байт");
        Ok(Self { part, bytes })
    }
}

fn images(dir: &Path) -> Result<[Image; 3]> {
    Ok([
        Image::load(
            dir,
            "Image",
            16_920_584,
            "af7884dab3b14f092300cc861159459a3f42a3c08f0a11ca20f33ebb11b89215",
            KERNEL,
            DTB,
        )?,
        Image::load(
            dir,
            "vk-mini-a113x.dtb",
            42_435,
            "a395518a9935adc905fdb910efdc46ee859ff92d63c90b0b7d766e6aaa991e57",
            DTB,
            UBI,
        )?,
        Image::load(
            dir,
            "alpine3.24.1_rootfs.ubi",
            96_731_136,
            "b9d4b7f758bff5f6f349ab504a1ce717dc833716f4b84525200235e491ec3663",
            UBI,
            NAND_SIZE,
        )?,
    ])
}

fn boot_env(kernel: u32, dtb: u32) -> Vec<(&'static str, String)> {
    vec![
        ("kf", "keyman init 0x1234 || echo".into()),
        ("kg", "keyman read factory ${loadaddr} str || echo".into()),
        ("kp", "vk_capsula_mini_prober.factory=".into()),
        ("ka", "setenv bootargs ${ba} ${kp}${factory}".into()),
        ("kb", format!("nand read 0x01000000 {DTB:#010x} {dtb:#010x}")),
        ("kc", format!("nand read 0x01080000 {KERNEL:#010x} {kernel:#010x}")),
        ("kd", "booti 0x01080000 - 0x01000000".into()),
        ("ba", "ubi.mtd=ubi root=ubi0:rootfs rootfstype=ubifs rootwait rw console=ttyAML0,115200n8 console=ttyGS0,115200 loglevel=8".into()),
        ("bootdelay", "0".into()),
        ("bootcmd", env::ALPINE_BOOT.into()),
    ]
}

fn commands(vars: &[(&str, String)]) -> Result<Vec<String>> {
    let mut cmds = Vec::new();
    for (name, value) in vars {
        if *name == "ba" {
            for (i, word) in value.split_ascii_whitespace().enumerate() {
                let prior = if i == 0 { "" } else { "${ba} " };
                cmds.push(format!("echo; setenv ba {prior}{word}"));
            }
        } else {
            cmds.push(format!("echo; setenv {name} '{value}'"));
        }
    }
    ensure!(
        cmds.iter().all(|c| c.len() <= amlogic::BULKCMD_MAX),
        "слишком длинная команда U-Boot"
    );
    Ok(cmds)
}

fn check_fit(images: &[Image], bbt: &BadBlockTable) -> Result<()> {
    for Image { part, .. } in images {
        bbt.good_runs(
            part.off,
            part.physical_size,
            0,
            part.logical_size,
            amlogic::store::NAND_WRITE_CHUNK as u32,
        )
        .with_context(|| format!("недостаточно исправных блоков для {}", part.name))?;
    }
    Ok(())
}

fn main() -> Result<()> {
    env_logger::Builder::from_default_env()
        .filter_module("alpine", log::LevelFilter::Info)
        .init();
    let mut args = std::env::args_os().skip(1);
    let dir = args.next().context("укажите каталог fw_alpine")?;
    let args: Vec<_> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let target = match args.as_slice() {
        [] => None,
        [arg] if arg == "--dry-run" => None,
        [arg] if arg == "--probe" => Some(None),
        [arg, serial]
            if arg == "--flash"
                && serial.len() == 16
                && serial.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Some(Some(serial))
        }
        _ => bail!("flash-macos.sh [--dry-run | --probe | --flash SERIAL]"),
    };
    let images = images(Path::new(&dir))?;
    let vars = boot_env(images[0].part.logical_size, images[1].part.logical_size);
    let cmds = commands(&vars)?;
    check_fit(&images, &BadBlockTable::empty())?;
    let Some(target) = target else {
        log::info!("Образы Alpine 3.24.1, SHA256, размеры и команды проверены. USB не открывался.");
        return Ok(());
    };
    if let Some(serial) = target {
        log::warn!(
            "На колонке с серийным номером {serial} будут удалены ОБА слота A/B и data. Автоматического бэкапа нет."
        );
        log::warn!("Сохраните бэкап заранее. Для продолжения введите ALPINE и нажмите Enter.");
        let mut answer = String::new();
        stdin().read_line(&mut answer)?;
        ensure!(answer.trim() == "ALPINE", "отменено до подключения");
    }

    log::info!("Сейчас подключите обесточенную Мини по USB. Ожидание до 120 секунд.");
    let mut s = platform::bring_up(Some(Duration::from_secs(120)), &|_| {})?;
    let raw = env::capture_env_raw(&mut s)?;
    let serial = capture::serial_number(&raw)?;
    let active = env::require_mini(&raw)?;
    if let Some(wanted) = target {
        ensure!(
            serial.eq_ignore_ascii_case(wanted),
            "подключена другая колонка"
        );
    }
    ensure!(
        env::value(capture::environment_text(&raw)?, "bootcmd") == Some(env::STOCK_BOOT),
        "для перехода на Alpine нужна штатная загрузка"
    );
    let bbt = s.read_bbt()?;
    let dtb = s.read_dtb(active.boot_partition())?;
    let map = capture::checked_layout(&dtb, &bbt, |name, max| {
        Ok(s.partition_readable_size_bounded(name, max)?)
    })?;
    ensure!(
        map.iter().any(|p| p.name == "boot_a" && p.off == KERNEL),
        "из-за сдвига разделов Alpine затронул бы misc"
    );
    check_fit(&images, &bbt)?;
    log::info!("Капсула Мини, серийный номер {serial}, слот {active}, разметка проверена.");
    if target.is_none() {
        log::info!(
            "Записи не было. Для установки отключите колонку и запустите flash-macos.sh --flash {serial}"
        );
        return Ok(());
    }

    for Image { part, bytes } in images {
        log::info!("Стираю и записываю {}", part.name);
        ensure!(
            write::write_data_pass(
                &mut s,
                &mut Cursor::new(&bytes),
                part.off,
                part.physical_size,
                bytes.len(),
                &mut write::WriteState::fresh(),
                &bbt,
                &|_| {}
            )?,
            "потеря USB при записи {}",
            part.name
        );
        ensure!(
            write::verify_pass(&mut s, &part, &bbt, &bytes, &mut 0, &|_| {})?,
            "потеря USB при проверке {}",
            part.name
        );
        log::info!("{} проверен чтением", part.name);
    }
    ensure!(s.read_bbt()? == bbt, "изменилась BBT");
    for cmd in cmds {
        s.bulk_cmd(&cmd)?;
    }
    env::save_checked(&mut s, &raw, |text| {
        for (name, expected) in &vars {
            ensure!(
                env::value(text, name) == Some(expected.as_str()),
                "не совпало значение {name}"
            );
        }
        Ok(())
    })?;
    log::info!("Alpine записан. Перезагружаю колонку.");
    let _ = s.bulk_cmd("reset");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loader_commands_fit_and_use_the_padded_lengths() {
        let vars = boot_env(0x1040000, 0x20000);
        let commands = commands(&vars).unwrap();
        for cmd in [
            "echo; setenv kc 'nand read 0x01080000 0x01200000 0x01040000'",
            "echo; setenv kb 'nand read 0x01000000 0x02b00000 0x00020000'",
            "echo; setenv bootcmd 'run kb kf kg ka kc kd'",
        ] {
            assert!(commands.iter().any(|c| c == cmd));
        }
    }
}
