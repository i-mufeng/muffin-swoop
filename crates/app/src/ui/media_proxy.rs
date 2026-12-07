use crate::media_tasks::{MediaNetworkMode, MediaPreferences};
use swoop_core::{AuthSecret, CredentialStorage, ProxyAuthRule, ProxyAuthScheme, ProxyCredentials};
use zeroize::{Zeroize, Zeroizing};

#[derive(Default)]
pub(super) struct ProxyLoginForm {
    enabled: bool,
    scheme: ProxyAuthScheme,
    username: String,
    endpoint: String,
    password: Zeroizing<String>,
    changed: bool,
    original: Option<ProxyAuthRule>,
    /// Session keeps the password in memory; System saves it in the OS credential vault.
    storage: CredentialStorage,
}
impl ProxyLoginForm {
    pub fn from_preferences(preferences: &MediaPreferences) -> Self {
        let rule = preferences.network.proxy_auth.clone();
        Self {
            enabled: rule.is_some(),
            storage: rule
                .as_ref()
                .map(|r| r.storage)
                .filter(|storage| *storage == CredentialStorage::System)
                .unwrap_or(CredentialStorage::Session),
            scheme: rule.as_ref().map(|r| r.scheme).unwrap_or_default(),
            username: rule.as_ref().map(|r| r.username.clone()).unwrap_or_default(),
            endpoint: preferences.network.proxy.as_ref().map(|p| p.url.clone()).unwrap_or_default(),
            original: rule,
            ..Default::default()
        }
    }
    fn clear_password(&mut self) {
        self.password.zeroize();
        self.changed = false;
    }
    pub fn ui(&mut self, ui: &mut egui::Ui, p: &crate::theme::Palette, endpoint: &str) {
        if self.endpoint != endpoint {
            self.endpoint = endpoint.to_owned();
            self.clear_password();
        }
        ui.label(swoop_i18n::tr!("代理认证"));
        if crate::ui::checkbox(ui, &mut self.enabled, swoop_i18n::tr!("需要账号密码")).changed() {
            self.clear_password();
        }
        ui.end_row();
        if !self.enabled {
            return;
        }
        let old_identity = (self.scheme, self.username.clone(), self.storage);
        ui.label(swoop_i18n::tr!("认证方式"));
        let socks = endpoint.starts_with("socks5:") || endpoint.starts_with("socks5h:");
        if socks {
            self.scheme = ProxyAuthScheme::Socks5;
            ui.label("SOCKS5");
        } else {
            if self.scheme == ProxyAuthScheme::Socks5 {
                self.scheme = ProxyAuthScheme::Basic;
            }
            egui::ComboBox::from_id_salt("media_proxy_auth_scheme")
                .selected_text(format!("{:?}", self.scheme))
                .show_ui(ui, |ui| {
                    for scheme in [
                        ProxyAuthScheme::Basic,
                        ProxyAuthScheme::Digest,
                        ProxyAuthScheme::Ntlm,
                        ProxyAuthScheme::Negotiate,
                    ] {
                        ui.selectable_value(&mut self.scheme, scheme, format!("{scheme:?}"));
                    }
                });
        }
        ui.end_row();
        ui.label(swoop_i18n::tr!("账号"));
        ui.text_edit_singleline(&mut self.username);
        ui.end_row();
        if swoop_core::auth_capabilities().system_vault {
            ui.label(swoop_i18n::tr!("密码保存"));
            crate::ui::segmented(
                ui,
                p,
                &mut self.storage,
                &[
                    (CredentialStorage::Session, swoop_i18n::tr!("仅本次会话")),
                    (CredentialStorage::System, swoop_i18n::tr!("系统凭据库")),
                ],
            );
            ui.end_row();
        }
        if old_identity != (self.scheme, self.username.clone(), self.storage) {
            self.clear_password();
        }
        ui.label(swoop_i18n::tr!("密码"));
        if ui
            .add(
                egui::TextEdit::singleline(&mut *self.password)
                    .password(true)
                    .hint_text(swoop_i18n::tr!("留空保留原凭据")),
            )
            .changed()
        {
            self.changed = true;
        }
        ui.end_row();
    }
    /// Writes the login into `preferences`. A new or changed password comes
    /// back as credentials; with system storage it has then been saved in
    /// `vault` and the rule carries its reference. `store` is where the
    /// preferences are saved; it records that reference.
    pub fn apply(
        &self,
        preferences: &mut MediaPreferences,
        vault: std::sync::Arc<dyn swoop_core::CredentialVault>,
        store: &swoop_core::Store,
    ) -> Result<Option<ProxyCredentials>, String> {
        if preferences.network_mode != MediaNetworkMode::Manual {
            return Ok(None);
        }
        if !self.enabled {
            preferences.network.proxy_auth = None;
            return Ok(None);
        }
        let endpoint = &preferences.network.proxy.as_ref().ok_or(swoop_i18n::tr!("请填写媒体代理地址"))?.url;
        if &self.endpoint != endpoint {
            return Err(swoop_i18n::tr!("代理地址已变更，请重新输入本次代理凭据").into());
        }
        let rule = ProxyAuthRule::new(endpoint, self.scheme, self.username.clone(), self.storage)
            .map_err(|error| error.to_string())?;
        rule.validate().map_err(|error| error.to_string())?;
        // The saved rule also carries its vault reference, which a rebuilt one lacks.
        let unchanged = self.original.as_ref().filter(|original| {
            (&original.endpoint, original.scheme, &original.username, original.storage)
                == (&rule.endpoint, rule.scheme, &rule.username, rule.storage)
        });
        if let Some(original) = unchanged
            && !self.changed
        {
            preferences.network.proxy_auth = Some(original.clone());
            return Ok(None);
        }
        let password = AuthSecret::new(self.password.to_string()).map_err(|error| error.to_string())?;
        let credentials = match self.storage {
            CredentialStorage::System => ProxyCredentials::store_system(rule, &password, vault, store),
            _ => ProxyCredentials::session(rule, password),
        }
        .map_err(|error| error.to_string())?;
        preferences.network.proxy_auth = Some(credentials.rule().clone());
        Ok(Some(credentials))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edited_proxy_never_reuses_password_and_serialized_preferences_contain_no_secret() {
        let mut preferences = MediaPreferences { network_mode: MediaNetworkMode::Manual, ..Default::default() };
        preferences.network.proxy =
            Some(swoop_media::MediaProxyConfig { url: "http://127.0.0.1:7890".into(), bypass: vec![] });
        let mut form = ProxyLoginForm::from_preferences(&preferences);
        form.enabled = true;
        form.username = "proxy-user".into();
        *form.password = "do-not-persist-proxy-secret".into();
        form.changed = true;
        let vault = std::sync::Arc::new(crate::media_tasks::MemoryVault::default());
        let store = swoop_core::Store::in_memory().unwrap();
        let credentials = form.apply(&mut preferences, vault.clone(), &store).unwrap().unwrap();
        assert_eq!(credentials.rule(), preferences.network.proxy_auth.as_ref().unwrap());
        assert!(!serde_json::to_string(&preferences).unwrap().contains("do-not-persist"));
        assert!(vault.keys().is_empty(), "a session password never reaches the vault");
        let unchanged = ProxyLoginForm::from_preferences(&preferences);
        assert!(unchanged.apply(&mut preferences, vault.clone(), &store).unwrap().is_none());
        preferences.network.proxy.as_mut().unwrap().url = "http://another.test:8080".into();
        assert!(form.apply(&mut preferences, vault.clone(), &store).is_err());
        let context = egui::Context::default();
        let palette = crate::theme::Palette::dark();
        let mut output = context.run_ui(Default::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                egui::Grid::new("proxy-test").show(ui, |ui| form.ui(ui, &palette, "http://another.test:8080"));
            });
        });
        output.textures_delta.clear();
        assert!(form.password.is_empty());
        assert!(!form.changed);
    }

    #[test]
    fn system_storage_saves_the_password_in_the_vault_and_only_a_reference_in_preferences() {
        let mut preferences = MediaPreferences { network_mode: MediaNetworkMode::Manual, ..Default::default() };
        preferences.network.proxy =
            Some(swoop_media::MediaProxyConfig { url: "http://127.0.0.1:7890".into(), bypass: vec![] });
        let vault = std::sync::Arc::new(crate::media_tasks::MemoryVault::default());
        let store = swoop_core::Store::in_memory().unwrap();
        let mut form = ProxyLoginForm::from_preferences(&preferences);
        form.enabled = true;
        form.storage = CredentialStorage::System;
        form.username = "proxy-user".into();
        *form.password = "kept-in-the-vault-only".into();
        form.changed = true;
        let credentials = form.apply(&mut preferences, vault.clone(), &store).unwrap().unwrap();
        let saved = preferences.network.proxy_auth.clone().unwrap();
        assert_eq!((saved.storage, credentials.rule()), (CredentialStorage::System, &saved));
        let json = serde_json::to_string(&preferences).unwrap();
        let keys = vault.keys();
        assert_eq!(keys.len(), 1);
        assert!(json.contains(&keys[0]) && !json.contains("kept-in-the-vault-only"), "{json}");
        // The reference is on record, so a start that finds no setting naming it removes the entry.
        assert!(store.get_setting("credential_refs_issued").unwrap().unwrap().contains(&keys[0]));
        // Reopening the settings without touching the login keeps the same entry.
        let restored: MediaPreferences = serde_json::from_str(&json).unwrap();
        let mut reopened_preferences = restored.clone();
        let reopened = ProxyLoginForm::from_preferences(&restored);
        assert_eq!(reopened.storage, CredentialStorage::System);
        assert!(reopened.apply(&mut reopened_preferences, vault.clone(), &store).unwrap().is_none());
        assert_eq!(reopened_preferences.network.proxy_auth, Some(saved));
        assert_eq!(vault.keys(), keys);
    }
}
