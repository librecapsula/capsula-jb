//! Layout recovery has no source system and no usable boot DTB on Alpine.
//! Only the stock loader, device identity, BBT and store sizes survive.
//! The pinned boot image restores the DTB in each slot. No raw reserved
//! area, boot stage or misc is part of the write set.

use super::*;
use anyhow::ensure;
use jb_core::firmware::RecoveryAvailable;
use jb_core::ota::Package;

pub(super) const PLATFORM: &str = "Capsula-mini-6";

pub(super) enum Inputs<'a> {
    Ota(&'a Package, &'a [u8]),
    Backup(&'a BackupEntry),
}

fn saved_image(entry: &BackupEntry, part: &ResolvedPartition) -> Result<Vec<u8>> {
    let image = entry.read_image(&part.name, u64::from(part.logical_size))?;
    ensure!(
        image.len() == part.logical_size as usize,
        "размер {} отличается от ёмкости раздела",
        part.name
    );
    Ok(image)
}

impl LiveLayout {
    pub(super) fn offer(&self, reason: &'static str) -> RecoveryAvailable {
        let size = self
            .partitions
            .iter()
            .filter(|p| {
                matches!(
                    p.name.as_str(),
                    "boot_a" | "boot_b" | "system_a" | "system_b" | "data"
                )
            })
            .map(|p| u64::from(p.logical_size))
            .sum();
        RecoveryAvailable { reason, size }
    }

    fn target(&self, name: &str) -> Result<&ResolvedPartition> {
        self.partition(name)
            .with_context(|| format!("нет раздела {name}"))
    }

    /// The saved environment and DTB are evidence, never bytes to flash.
    pub(super) fn verify_backup(&self, entry: &BackupEntry, raw: &[u8]) -> Result<()> {
        env::require_mini(raw)?;
        let serial = capture::serial_number(raw)?;
        ensure!(
            entry.manifest.status == jb_core::backup_catalog::Status::Complete,
            "нужен полный бэкап этой колонки"
        );
        let bbt = capture::verify_restore(entry, &serial)?;
        ensure!(
            bbt == self.bbt,
            "таблица плохих блоков отличается от бэкапа"
        );
        let saved_env = entry.read_extra("env", amlogic::ENV_SIZE as u64)?;
        ensure!(
            env::value(capture::environment_text(&saved_env)?, "bootcmd") == Some(env::STOCK_BOOT),
            "в бэкапе нет штатной команды загрузки"
        );
        let dtb = entry.read_extra("dtb", 0x10000)?;
        let map = capture::checked_layout(&dtb, &bbt, |name, _| {
            let item = entry
                .manifest
                .images
                .iter()
                .find(|i| i.partition == name)
                .context("в бэкапе нет обязательного раздела")?;
            Ok(usize::try_from(item.size)?)
        })?;
        ensure!(
            map == self.partitions,
            "разметка бэкапа отличается от целевой"
        );
        // A full-size capture can contain an empty boot slot. Check only
        // the headers here. The data partition is an opaque restore image.
        for slot in [BootSlot::A, BootSlot::B] {
            let boot = saved_image(entry, self.target(slot.boot_partition())?)?;
            ensure!(
                boot.starts_with(b"ANDROID!"),
                "в слоте {slot} нет штатного boot"
            );
        }
        Ok(())
    }

    /// Pin exactly five images against the confirmed hashes before erasing.
    /// Both sources write the inactive slot first and the active boot last.
    pub(super) fn recovery_images(
        &self,
        source: Inputs<'_>,
        active: BootSlot,
        progress: ProgressFn,
    ) -> Result<Vec<(&ResolvedPartition, Vec<u8>)>> {
        let order = match active {
            BootSlot::A => [BootSlot::B, BootSlot::A],
            BootSlot::B => [BootSlot::A, BootSlot::B],
        };
        let mut images = Vec::new();
        for slot in order {
            if slot == active {
                let part = self.target("data")?;
                let data = match source {
                    Inputs::Backup(entry) => saved_image(entry, part)?,
                    Inputs::Ota(..) => {
                        let temp = tempfile::tempdir()?;
                        let path = temp.path().join("data.img");
                        let size = u64::from(part.logical_size);
                        let hash =
                            crate::data_image::build_verified(None, &path, size, &[], progress)?;
                        read_verified(&path, size, &hex::encode(hash))?
                    }
                };
                images.push((part, data));
            }
            progress(Progress::Step(format!("Готовлю слот {slot}")));
            let system = self.target(slot.system_partition())?;
            let boot = self.target(slot.boot_partition())?;
            let bytes = match source {
                Inputs::Backup(entry) => crate::swupdate::Images {
                    system: saved_image(entry, system)?,
                    boot: saved_image(entry, boot)?,
                },
                Inputs::Ota(package, ota) => crate::swupdate::stock_slot(
                    ota,
                    package,
                    slot,
                    system.logical_size as usize,
                    boot.logical_size as usize,
                )?,
            };
            images.push((system, bytes.system));
            images.push((boot, bytes.boot));
        }
        Ok(images)
    }
}

impl Amlogic {
    pub(super) fn recover_layout(
        &mut self,
        source: RecoverySource<'_>,
        progress: ProgressFn,
    ) -> Result<()> {
        let env_raw = self.env_raw.clone().context(DeviceDisconnected)?;
        let active = env::require_mini(&env_raw)?;
        let target = self
            .last_live
            .clone()
            .context("нет проверенной разметки Mini")?;
        let images = match source {
            RecoverySource::Ota => {
                let package = Package::new(Model::CapsulaMiniAmlogic, PLATFORM)?;
                let ota = package.download(progress)?;
                target.recovery_images(Inputs::Ota(&package, &ota), active, progress)?
            }
            RecoverySource::Backup { entry, .. } => {
                entry.ensure_identity(
                    Model::CapsulaMiniAmlogic,
                    &capture::serial_number(&env_raw)?,
                )?;
                target.recovery_images(Inputs::Backup(entry), active, progress)?
            }
        };

        // A confirmation and download can outlive the window. Recheck
        // identity on re-entry and the entire target map before erasing.
        let live = self.probe_layout(progress)?;
        ensure!(
            live.recovery == target.recovery,
            "состояние загрузочных образов изменилось"
        );
        let s = self.session.take().context(DeviceDisconnected)?;
        let s = install(s, &env_raw, &live, images, progress, |old| {
            Self::reconnect_verified(old, &env_raw, &live, progress)
        })?;
        self.session = Some(s);
        Ok(())
    }
}

pub(super) fn install<T: Transport>(
    mut s: AmlogicSession<T>,
    env_raw: &[u8],
    live: &LiveLayout,
    images: Vec<(&ResolvedPartition, Vec<u8>)>,
    progress: ProgressFn,
    mut reconnect: impl FnMut(AmlogicSession<T>) -> Result<AmlogicSession<T>>,
) -> Result<AmlogicSession<T>> {
    for (part, bytes) in images {
        s = Amlogic::program(s, live, part, &bytes, progress, &mut reconnect)?;
    }

    // Only the device can unpack the signed boot payload. Confirm both
    // actual DTBs independently, including store sizes, before saveenv.
    progress(Progress::Step("Сверяю разметку обоих слотов".into()));
    ensure!(
        s.read_bbt()? == live.bbt,
        "BBT изменилась во время восстановления"
    );
    for slot in ["boot_a", "boot_b"] {
        let dtb = s
            .read_dtb(slot)
            .with_context(|| format!("проверка DTB {slot}"))?;
        let map = capture::checked_layout(&dtb, &live.bbt, |name, bound| {
            Ok(s.partition_readable_size_bounded(name, bound)?)
        })?;
        ensure!(
            map == live.partitions,
            "разметка {slot} не совпала с ожидаемой"
        );
    }
    restore_boot(&mut s, env_raw)?;
    Ok(s)
}

fn restore_boot<T: Transport>(s: &mut AmlogicSession<T>, original: &[u8]) -> Result<()> {
    let before = capture::environment_text(original)?;
    let cmd = env::value(before, "bootcmd");
    if cmd == Some(env::STOCK_BOOT) {
        return Ok(());
    }

    // flasher.sh introduces these names on a stock Mini. Leave unrelated
    // variables and the loader's actual slot selection alone.
    let mut remove = vec![];
    if cmd == Some(env::ALPINE_BOOT) {
        for key in ["ba", "ka", "kb", "kc", "kd", "kf", "kg", "kp", "bootdelay"] {
            if env::value(before, key).is_some() {
                remove.push(key);
            }
        }
    }
    for key in &remove {
        s.bulk_cmd(&format!("echo; setenv {key}"))?;
    }
    s.bulk_cmd("echo; setenv bootcmd 'run storeboot'")?;
    env::save_checked(s, original, |now| {
        ensure!(
            env::value(now, "bootcmd") == Some(env::STOCK_BOOT)
                && remove.iter().all(|key| env::value(now, key).is_none()),
            "не удалось вернуть штатную загрузку U-Boot"
        );
        Ok(())
    })
}
