use super::{App, Focus, profiles};
use crate::logger::SESSION;
use anyhow::Context;
use jb_core::overlay::{WifiError, WifiNetwork};
use jb_core::scenario::Params;
use jb_core::session::Identity;

/// Keep edits local until the whole dialog can be applied.
pub struct AdvancedSettings {
    pub format_userdata: bool,
    pub no_backup: bool,
    pub adbd: bool,
    pub disable_voice_agent: bool,
    pub wifi: bool,
    pub ssid: String,
    pub password: String,
    pub error: Option<WifiError>,
}

impl AdvancedSettings {
    pub fn from_settings(settings: &Params) -> Self {
        Self {
            format_userdata: settings.format_userdata,
            no_backup: settings.no_backup,
            adbd: settings.adbd,
            disable_voice_agent: settings.disable_voice_agent,
            wifi: settings.wifi.is_some(),
            ssid: settings.wifi.as_ref().map_or("", WifiNetwork::ssid).into(),
            password: String::new(),
            error: None,
        }
    }

    pub fn has_saved_key(&self, settings: &Params) -> bool {
        settings
            .wifi
            .as_ref()
            .is_some_and(|wifi| wifi.ssid() == self.ssid)
    }

    fn apply(&self, settings: &mut Params) -> Result<(), WifiError> {
        if !self.wifi {
            settings.wifi = None;
        } else if !self.password.is_empty() || !self.has_saved_key(settings) {
            settings.wifi = Some(WifiNetwork::new(&self.ssid, &self.password)?);
        }
        settings.format_userdata = self.format_userdata;
        settings.no_backup = self.no_backup;
        settings.adbd = self.adbd;
        settings.disable_voice_agent = self.disable_voice_agent;
        Ok(())
    }
}

impl App {
    pub(super) fn load_settings(&mut self, identity: &Identity) {
        self.settings = Params::default();
        self.profile_warning = false;
        let Some(dir) = &self.settings_dir else {
            return;
        };
        match profiles::load(dir, identity) {
            Ok(Some(settings)) => {
                self.settings = settings;
                log::info!(target: SESSION, "Загружены настройки этой колонки.");
            }
            Ok(None) => {}
            Err(error) => {
                self.profile_warning = true;
                log::warn!(target: SESSION, "Не удалось загрузить настройки. Используются значения по умолчанию. {error}");
            }
        }
    }

    fn save_settings(&mut self) {
        let Some(identity) = &self.identity else {
            return;
        };
        let result = self
            .settings_dir
            .as_deref()
            .context("Не удалось определить домашнюю папку.")
            .and_then(|dir| profiles::save(dir, identity, &self.settings));
        if let Err(error) = result {
            self.report_error(format!(
                "Настройки не сохранились. Они действуют только в этом сеансе. {error}"
            ));
        } else {
            self.profile_warning = false;
        }
    }

    pub fn edit_wifi(&mut self, field: Focus, value: String) {
        let Some(draft) = self.advanced.as_mut().filter(|draft| draft.wifi) else {
            return;
        };
        match field {
            Focus::WifiSsid => draft.ssid = value,
            Focus::WifiPassword => draft.password = value,
            _ => return,
        }
        draft.error = None;
        self.focus = field;
    }

    pub(super) fn edit_settings(&mut self, focus: Focus) {
        let Some(draft) = &mut self.advanced else {
            return;
        };
        match focus {
            Focus::SetFormat => draft.format_userdata = !draft.format_userdata,
            Focus::SetNoBackup => draft.no_backup = !draft.no_backup,
            Focus::SetAdbd => draft.adbd = !draft.adbd,
            Focus::SetVoiceAgent => draft.disable_voice_agent = !draft.disable_voice_agent,
            Focus::SetWifi => {
                draft.wifi = !draft.wifi;
                draft.error = None;
                if draft.wifi {
                    self.focus = Focus::WifiSsid;
                }
            }
            Focus::SaveSettings | Focus::CancelSettings => {
                if focus == Focus::SaveSettings {
                    let profile_changed = draft.adbd != self.settings.adbd
                        || draft.disable_voice_agent != self.settings.disable_voice_agent
                        || draft.wifi != self.settings.wifi.is_some()
                        || (draft.wifi
                            && (!draft.password.is_empty()
                                || !draft.has_saved_key(&self.settings)));
                    if let Err(error) = draft.apply(&mut self.settings) {
                        self.focus = match error {
                            WifiError::Ssid => Focus::WifiSsid,
                            WifiError::Password => Focus::WifiPassword,
                        };
                        draft.error = Some(error);
                        return;
                    }
                    if profile_changed {
                        self.save_settings();
                    }
                }
                self.advanced = None;
                self.focus = Focus::Advanced;
            }
            _ => {}
        }
    }
}
