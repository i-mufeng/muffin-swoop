use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use super::Engine;
use crate::auth::{VaultLease, new_credential_ref};
use crate::network::{NetworkPolicy, NetworkRuntime};
use crate::{AuthSecret, CredentialStorage, CredentialVault, Error, Result, SiteAuthRule, Store};

const SETTING: &str = "site_auth_rules";
const NETWORK_SETTING: &str = "network_policy";
/// Every vault key this data directory has issued and not yet settled. A key is recorded
/// before its secret is written, so a crash before the rule is saved, or a delete the OS
/// refuses, leaves a trace the next start can clean up.
const ISSUED: &str = "credential_refs_issued";
/// Serializes credential changes and the orphan sweep. It is held across OS vault calls, which
/// can wait on an unlock prompt; the network state lock, which every download start takes,
/// never is.
static VAULT_OPS: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    // The mutex guards no data, so a panic in one holder leaves nothing inconsistent.
    VAULT_OPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn issued(store: &Store) -> Result<Vec<String>> {
    Ok(match store.get_setting(ISSUED)? {
        Some(json) => serde_json::from_str(&json)?,
        None => Vec::new(),
    })
}

/// Writes a secret under a fresh key, recording the key first. The caller holds `VAULT_OPS`.
fn issue(store: Option<&Store>, vault: &dyn CredentialVault, scope: &str, secret: &AuthSecret) -> Result<String> {
    let key = new_credential_ref(scope);
    if let Some(store) = store {
        let mut keys = issued(store)?;
        keys.push(key.clone());
        store.set_setting(ISSUED, &serde_json::to_string(&keys)?)?;
    }
    vault.set(&key, secret)?;
    Ok(key)
}

/// Issues a credential whose rule the caller saves in a setting of its own in `store`.
pub(crate) fn issue_recorded(
    store: &Store,
    vault: &dyn CredentialVault,
    scope: &str,
    secret: &AuthSecret,
) -> Result<String> {
    let _serial = serial();
    issue(Some(store), vault, scope, secret)
}

impl Engine {
    fn issue_credential(&self, vault: &dyn CredentialVault, scope: &str, secret: &AuthSecret) -> Result<String> {
        issue(self.inner.store.as_deref(), vault, scope, secret)
    }

    /// Deletes the vault entries this data directory issued that neither the saved settings
    /// nor the running configuration reference, and returns how many records were settled.
    /// A key any other saved setting still names is kept as well: rules saved outside the
    /// engine, such as the media proxy login, live in settings of their own.
    /// Entries of other data directories are unknown here and never touched. Only run before
    /// any download starts: an in-flight download may still hold a retired key.
    fn sweep_orphaned_credentials(&self) -> Result<usize> {
        let Some(store) = &self.inner.store else {
            return Ok(0);
        };
        let _serial = serial();
        let recorded = issued(store)?;
        if recorded.is_empty() {
            return Ok(0);
        }
        let mut referenced = BTreeSet::new();
        if let Some(json) = store.get_setting(SETTING)? {
            let rules: Vec<SiteAuthRule> = serde_json::from_str(&json)?;
            referenced.extend(rules.into_iter().filter_map(|rule| rule.credential_ref));
        }
        if let Some(json) = store.get_setting(NETWORK_SETTING)? {
            let policy: NetworkPolicy = serde_json::from_str(&json)?;
            referenced.extend(policy.proxy_auth.and_then(|rule| rule.credential_ref));
        }
        let vault = {
            let network = self.inner.network.lock().unwrap();
            referenced.extend(network.auth.rules.iter().filter_map(|rule| rule.credential_ref.clone()));
            referenced.extend(network.auth.leases.keys().cloned());
            referenced.extend(network.policy.proxy_auth.as_ref().and_then(|rule| rule.credential_ref.clone()));
            network.auth.vault.clone()
        };
        let mut kept = Vec::new();
        for key in &recorded {
            if referenced.contains(key) || store.other_setting_mentions(ISSUED, key)? {
                kept.push(key.clone());
            } else if let Err(error) = vault.delete(key) {
                tracing::warn!("未引用的系统凭据未能清理，下次启动重试: {error}");
                kept.push(key.clone());
            }
        }
        store.set_setting(ISSUED, &serde_json::to_string(&kept)?)?;
        Ok(recorded.len() - kept.len())
    }

    pub fn proxy_credentials_snapshot(&self) -> Option<crate::auth::ProxyCredentials> {
        let network = self.inner.network.lock().unwrap();
        network.policy.proxy_auth.clone().map(|rule| crate::auth::ProxyCredentials::snapshot(rule, &network.auth))
    }
    /// Saves policy and non-secret proxy identity together; call off the UI thread.
    /// A missing password retains credentials only for the exact same endpoint and identity.
    pub fn save_network_policy(&self, mut policy: NetworkPolicy, password: Option<AuthSecret>) -> Result<()> {
        let password_changed = password.is_some();
        // The editor may change storage on a cloned persisted rule. Never accept a caller's
        // credential reference; retain only our matching current identity below.
        if let Some(rule) = &mut policy.proxy_auth {
            rule.credential_ref = None;
        }
        let mut replacement = NetworkRuntime::new(policy, &self.inner.config.user_agent)?;
        let _serial = serial();
        let (vault, previous, kept_session) = {
            let current = self.inner.network.lock().unwrap();
            (current.auth.vault.clone(), current.policy.proxy_auth.clone(), current.auth.proxy_secret.clone())
        };
        let mut prepared = None;
        let mut session = None;
        if let Some(rule) = &mut replacement.policy.proxy_auth {
            rule.check_capability()?;
            let matching = previous.as_ref().filter(|old| rule.same_identity(old));
            if rule.scheme == crate::ProxyAuthScheme::Socks5
                && password.as_ref().is_some_and(|secret| !(1..=255).contains(&secret.expose().len()))
            {
                return Err(Error::Authentication(swoop_i18n::tr!("SOCKS5 密码需为 1–255 字节").into()));
            }
            match rule.storage {
                CredentialStorage::Session => {
                    rule.credential_ref = None;
                    session = Some(
                        password
                            .map(Arc::new)
                            .or_else(|| matching.and(kept_session))
                            .ok_or_else(|| Error::Authentication(swoop_i18n::tr!("请输入代理会话密码").into()))?,
                    );
                }
                CredentialStorage::System => {
                    if let Some(password) = password {
                        let key =
                            self.issue_credential(vault.as_ref(), &format!("proxy:{}", rule.endpoint), &password)?;
                        prepared = Some(key.clone());
                        rule.credential_ref = Some(key);
                    } else {
                        rule.credential_ref = matching.and_then(|old| old.credential_ref.clone());
                        if rule.credential_ref.is_none() {
                            return Err(Error::Authentication(swoop_i18n::tr!("请输入要保存至系统凭据库的代理密码").into()));
                        }
                    }
                }
                CredentialStorage::CurrentUser => {
                    if password.is_some() {
                        return Err(Error::Authentication(swoop_i18n::tr!("当前系统身份不接受代理密码").into()));
                    }
                    rule.credential_ref = None;
                }
            }
        } else if password.is_some() {
            return Err(Error::Authentication(swoop_i18n::tr!("请先启用代理认证").into()));
        }
        // The vault work above ran without the network lock. Commit only if the proxy identity
        // it was decided against is still the current one.
        let committed = {
            let mut current = self.inner.network.lock().unwrap();
            let save = if current.policy.proxy_auth != previous {
                Err(Error::Authentication(swoop_i18n::tr!("代理设置在保存期间被其他操作修改，请重试").into()))
            } else if let Some(store) = &self.inner.store {
                serde_json::to_string(&replacement.policy)
                    .map_err(Error::from)
                    .and_then(|json| store.set_setting(NETWORK_SETTING, &json))
            } else {
                Ok(())
            };
            save.map(|()| {
                replacement.inherit_auth(&current);
                replacement.auth.proxy_secret = session;
                if password_changed {
                    replacement.auth.proxy_scope = Arc::new(new_credential_ref("proxy-snapshot"));
                }
                let old_key = previous.as_ref().and_then(|rule| rule.credential_ref.as_ref());
                let new_key = replacement.policy.proxy_auth.as_ref().and_then(|rule| rule.credential_ref.as_ref());
                if old_key != new_key
                    && let Some(lease) = &current.auth.proxy_lease
                {
                    lease.retire();
                }
                std::mem::replace(&mut *current, replacement)
            })
        };
        // Dropping the replaced runtime may delete its retired vault entry; the lock is released.
        match committed {
            Ok(replaced) => {
                drop(replaced);
                Ok(())
            }
            Err(error) => {
                if let Some(key) = prepared {
                    let _ = vault.delete(&key);
                }
                Err(error)
            }
        }
    }

    pub fn site_auth_rules(&self) -> Vec<SiteAuthRule> {
        self.inner.network.lock().unwrap().auth.rules.clone()
    }

    /// Synchronous OS vault operations may request OS unlock; call from a background UI worker.
    /// A new vault item is prepared first; SQLite commit precedes replacing the runtime snapshot.
    /// Omitting a password only retains credentials if origin, scheme and username are unchanged.
    pub fn set_site_auth(&self, mut rule: SiteAuthRule, password: Option<AuthSecret>) -> Result<()> {
        rule.validate()?;
        rule.check_capability()?;
        let _serial = serial();
        let (vault, previous, kept_session) = {
            let network = self.inner.network.lock().unwrap();
            let auth = &network.auth;
            let previous = auth.rules.iter().find(|old| old.origin == rule.origin).cloned();
            if previous.is_none() && auth.rules.len() >= 128 {
                return Err(Error::Authentication(swoop_i18n::tr!("站点认证最多保存 128 项").into()));
            }
            (auth.vault.clone(), previous, auth.secrets.get(&rule.origin).cloned())
        };
        let matching = previous
            .as_ref()
            .filter(|old| old.scheme == rule.scheme && old.username == rule.username && old.storage == rule.storage);
        let mut prepared = None;
        let session = match rule.storage {
            CredentialStorage::Session => {
                rule.credential_ref = None;
                Some(
                    password
                        .map(Arc::new)
                        .or_else(|| matching.and(kept_session))
                        .ok_or_else(|| Error::Authentication(swoop_i18n::tr!("请输入会话密码").into()))?,
                )
            }
            CredentialStorage::System => {
                if let Some(password) = &password {
                    let key = self.issue_credential(vault.as_ref(), &rule.origin, password)?;
                    prepared = Some(key.clone());
                    rule.credential_ref = Some(key);
                } else {
                    rule.credential_ref = matching.and_then(|old| old.credential_ref.clone());
                    if rule.credential_ref.is_none() {
                        return Err(Error::Authentication(swoop_i18n::tr!("请输入要保存至系统凭据库的密码").into()));
                    }
                }
                None
            }
            CredentialStorage::CurrentUser => {
                if password.is_some() {
                    return Err(Error::Authentication(swoop_i18n::tr!("当前系统身份不接受密码").into()));
                }
                rule.credential_ref = None;
                None
            }
        };
        // Rules only change under VAULT_OPS, so `previous` still describes this origin.
        let committed = {
            let mut network = self.inner.network.lock().unwrap();
            let auth = &mut network.auth;
            let mut rules = auth.rules.clone();
            rules.retain(|old| old.origin != rule.origin);
            rules.push(rule.clone());
            rules.sort_by(|a, b| a.origin.cmp(&b.origin));
            let save = match &self.inner.store {
                Some(store) => serde_json::to_string(&rules)
                    .map_err(Error::from)
                    .and_then(|json| store.set_setting(SETTING, &json)),
                None => Ok(()),
            };
            save.map(|()| {
                auth.rules = rules;
                if let Some(key) = &rule.credential_ref {
                    auth.leases
                        .entry(key.clone())
                        .or_insert_with(|| Arc::new(VaultLease::new(key.clone(), vault.clone())));
                }
                auth.secrets.remove(&rule.origin);
                if let Some(secret) = session {
                    auth.secrets.insert(rule.origin.clone(), secret);
                }
                let replaced =
                    previous.and_then(|old| old.credential_ref).filter(|key| Some(key) != rule.credential_ref.as_ref());
                replaced.and_then(|key| auth.leases.remove(&key)).inspect(|lease| lease.retire())
            })
        };
        // The retired lease deletes its vault entry when dropped; the lock is released by now.
        match committed {
            Ok(retired) => {
                drop(retired);
                Ok(())
            }
            Err(error) => {
                if let Some(key) = prepared {
                    let _ = vault.delete(&key);
                }
                Err(error)
            }
        }
    }

    pub fn remove_site_auth(&self, origin: &str) -> Result<()> {
        let _serial = serial();
        let retired = {
            let mut network = self.inner.network.lock().unwrap();
            let auth = &mut network.auth;
            let previous = auth.rules.iter().find(|rule| rule.origin == origin).cloned();
            let mut rules = auth.rules.clone();
            rules.retain(|rule| rule.origin != origin);
            if let Some(store) = &self.inner.store {
                store.set_setting(SETTING, &serde_json::to_string(&rules)?)?;
            }
            auth.rules = rules;
            auth.secrets.remove(origin);
            let key = previous.and_then(|rule| rule.credential_ref);
            key.and_then(|key| auth.leases.remove(&key)).inspect(|lease| lease.retire())
        };
        drop(retired);
        Ok(())
    }

    /// Dependency injection for tests / platform adapters. It never migrates existing secrets.
    pub fn set_credential_vault(&self, vault: Arc<dyn CredentialVault>) {
        let mut network = self.inner.network.lock().unwrap();
        network.auth.vault = vault.clone();
        network.auth.leases = network
            .auth
            .rules
            .iter()
            .filter_map(|rule| rule.credential_ref.as_ref())
            .map(|key| (key.clone(), Arc::new(VaultLease::new(key.clone(), vault.clone()))))
            .collect();
        network.auth.proxy_lease = network
            .policy
            .proxy_auth
            .as_ref()
            .and_then(|rule| rule.credential_ref.as_ref())
            .map(|key| Arc::new(VaultLease::new(key.clone(), vault.clone())));
    }

    pub(super) fn load_site_auth(&self) -> Result<()> {
        let capabilities = crate::auth_capabilities();
        tracing::info!(
            libcurl = %capabilities.transport_version,
            ntlm = capabilities.ntlm,
            negotiate = capabilities.negotiate,
            sspi = capabilities.sspi,
            system_vault = capabilities.system_vault,
            "HTTP 认证能力"
        );
        let missing = capabilities.missing();
        if !missing.is_empty() {
            tracing::warn!(missing = %missing.join(", "), "认证传输缺少本平台应有的能力，相关认证方式不可用");
        }
        if let Some(store) = &self.inner.store
            && let Some(json) = store.get_setting(SETTING)?
        {
            self.inner.network.lock().unwrap().auth.load(&json)?;
        }
        // Vault calls can block on the OS; the caller holds the task locks.
        let engine = self.clone();
        self.inner.handle.spawn_blocking(move || {
            if let Err(error) = engine.sweep_orphaned_credentials() {
                tracing::warn!("未引用的系统凭据清理未完成: {error}");
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpAuthScheme;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Vault(Mutex<BTreeMap<String, AuthSecret>>);
    impl CredentialVault for Vault {
        fn get(&self, key: &str) -> Result<Option<AuthSecret>> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, value: &AuthSecret) -> Result<()> {
            self.0.lock().unwrap().insert(key.into(), value.clone());
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
    }
    #[tokio::test]
    async fn active_network_keeps_retired_secret_until_last_snapshot_is_released() {
        let engine = Engine::new(tokio::runtime::Handle::current(), Default::default());
        let vault = Arc::new(Vault::default());
        engine.set_credential_vault(vault.clone());
        let rule =
            SiteAuthRule::new("https://example.com", HttpAuthScheme::Digest, "u".into(), CredentialStorage::System)
                .unwrap();
        engine.set_site_auth(rule.clone(), Some(AuthSecret::new("first".into()).unwrap())).unwrap();
        let active = engine.inner.network.lock().unwrap().clone();
        engine.set_site_auth(rule, Some(AuthSecret::new("second".into()).unwrap())).unwrap();
        assert_eq!(vault.0.lock().unwrap().len(), 2);
        let old = &active.auth.rules[0];
        assert_eq!(active.auth.credentials(old).await.unwrap().unwrap().expose(), "first");
        drop(active);
        assert_eq!(vault.0.lock().unwrap().len(), 1);
        engine.remove_site_auth("https://example.com").unwrap();
        assert!(vault.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn active_proxy_snapshot_keeps_previous_vault_password_until_released() {
        let engine = Engine::new(tokio::runtime::Handle::current(), Default::default());
        let vault = Arc::new(Vault::default());
        engine.set_credential_vault(vault.clone());
        let policy = NetworkPolicy {
            proxy: Some(crate::ProxyConfig { url: "http://127.0.0.1:12345".into(), bypass: vec![] }),
            proxy_auth: Some(
                crate::ProxyAuthRule::new(
                    "http://127.0.0.1:12345",
                    crate::ProxyAuthScheme::Basic,
                    "user".into(),
                    CredentialStorage::System,
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        engine.save_network_policy(policy.clone(), Some(AuthSecret::new("old-password".into()).unwrap())).unwrap();
        let active = engine.inner.network.lock().unwrap().clone();
        engine.save_network_policy(policy, Some(AuthSecret::new("new-password".into()).unwrap())).unwrap();
        assert_eq!(vault.0.lock().unwrap().len(), 2);
        assert_eq!(
            active.auth.proxy_credentials(active.policy.proxy_auth.as_ref().unwrap()).await.unwrap().unwrap().expose(),
            "old-password"
        );
        let current = engine.inner.network.lock().unwrap().clone();
        assert_eq!(
            current
                .auth
                .proxy_credentials(current.policy.proxy_auth.as_ref().unwrap())
                .await
                .unwrap()
                .unwrap()
                .expose(),
            "new-password"
        );
        drop(active);
        assert_eq!(vault.0.lock().unwrap().len(), 1);
        drop(current);
        engine.save_network_policy(NetworkPolicy::default(), None).unwrap();
        assert!(vault.0.lock().unwrap().is_empty());
    }

    /// A vault that counts reads, can refuse deletes, and can hold a write open.
    #[derive(Default)]
    struct Probe {
        entries: Mutex<BTreeMap<String, AuthSecret>>,
        reads: std::sync::atomic::AtomicUsize,
        refuse_delete: std::sync::atomic::AtomicBool,
        writing: Option<(std::sync::mpsc::SyncSender<()>, Mutex<std::sync::mpsc::Receiver<()>>)>,
    }
    impl CredentialVault for Probe {
        fn get(&self, key: &str) -> Result<Option<AuthSecret>> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.entries.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, value: &AuthSecret) -> Result<()> {
            if let Some((entered, release)) = &self.writing {
                entered.send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
            }
            self.entries.lock().unwrap().insert(key.into(), value.clone());
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<()> {
            if self.refuse_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Authentication("delete refused".into()));
            }
            self.entries.lock().unwrap().remove(key);
            Ok(())
        }
    }
    fn secret(value: &str) -> Option<AuthSecret> {
        Some(AuthSecret::new(value.into()).unwrap())
    }
    fn system_rule(origin: &str) -> SiteAuthRule {
        SiteAuthRule::new(origin, HttpAuthScheme::Digest, "u".into(), CredentialStorage::System).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn one_vault_read_serves_the_connections_of_a_download_for_a_short_while() {
        let engine = Engine::new(tokio::runtime::Handle::current(), Default::default());
        let vault = Arc::new(Probe::default());
        engine.set_credential_vault(vault.clone());
        engine.set_site_auth(system_rule("https://example.com"), secret("first")).unwrap();
        let network = engine.inner.network.lock().unwrap().clone();
        let rule = &network.auth.rules[0];
        let reads = || vault.reads.load(std::sync::atomic::Ordering::SeqCst);
        let (a, b, c) =
            tokio::join!(network.auth.credentials(rule), network.auth.credentials(rule), network.auth.credentials(rule));
        assert_eq!([a, b, c].map(|secret| secret.unwrap().unwrap().expose().to_owned()), ["first"; 3]);
        assert_eq!(reads(), 1);
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        assert_eq!(network.auth.credentials(rule).await.unwrap().unwrap().expose(), "first");
        assert_eq!(reads(), 2);
        // An entry removed behind Swoop's back is reported once the short reuse has passed.
        vault.entries.lock().unwrap().clear();
        assert!(network.auth.credentials(rule).await.is_ok());
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        assert!(matches!(network.auth.credentials(rule).await, Err(Error::Authentication(_))));
        assert!(matches!(network.auth.credentials(rule).await, Err(Error::Authentication(_))));
        assert_eq!(reads(), 4);
    }

    #[tokio::test]
    async fn network_state_stays_available_while_the_vault_is_writing() {
        let engine = Engine::new(tokio::runtime::Handle::current(), Default::default());
        let (entered_tx, entered) = std::sync::mpsc::sync_channel(1);
        let (release, release_rx) = std::sync::mpsc::sync_channel(1);
        let vault = Arc::new(Probe { writing: Some((entered_tx, Mutex::new(release_rx))), ..Default::default() });
        engine.set_credential_vault(vault.clone());
        let saving = {
            let engine = engine.clone();
            std::thread::spawn(move || engine.set_site_auth(system_rule("https://example.com"), secret("slow")))
        };
        entered.recv().unwrap();
        // A download starting now reads the network state; it must not wait for the OS vault.
        assert!(engine.inner.network.try_lock().is_ok());
        assert!(engine.site_auth_rules().is_empty());
        release.send(()).unwrap();
        saving.join().unwrap().unwrap();
        assert_eq!(engine.site_auth_rules().len(), 1);

        let policy = NetworkPolicy {
            proxy: Some(crate::ProxyConfig { url: "http://127.0.0.1:12345".into(), bypass: vec![] }),
            proxy_auth: Some(
                crate::ProxyAuthRule::new(
                    "http://127.0.0.1:12345",
                    crate::ProxyAuthScheme::Basic,
                    "user".into(),
                    CredentialStorage::System,
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        let saving = {
            let engine = engine.clone();
            std::thread::spawn(move || engine.save_network_policy(policy, secret("slow")))
        };
        entered.recv().unwrap();
        assert!(engine.inner.network.try_lock().is_ok());
        release.send(()).unwrap();
        saving.join().unwrap().unwrap();
        assert!(engine.network_policy().proxy_auth.is_some());
    }

    #[tokio::test]
    async fn passwords_saved_outside_the_engine_are_recorded_and_swept_once_no_setting_names_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::Store::open(&dir.path().join("tasks.db")).unwrap());
        let vault = Arc::new(Probe::default());
        let rule = || {
            crate::ProxyAuthRule::new(
                "http://127.0.0.1:12345",
                crate::ProxyAuthScheme::Basic,
                "user".into(),
                CredentialStorage::System,
            )
            .unwrap()
        };
        let save = |password: &str| {
            crate::ProxyCredentials::store_system(rule(), &secret(password).unwrap(), vault.clone(), &store).unwrap()
        };
        let saved = save("saved");
        // The owner keeps the rule, reference included, in a setting of its own.
        let preferences = serde_json::json!({ "network": { "proxy_auth": saved.rule() } });
        store.set_setting("media_preferences", &preferences.to_string()).unwrap();
        // The program stopped before this one's rule was saved.
        let lost = save("lost");
        let key = |credentials: &crate::ProxyCredentials| credentials.rule().credential_ref.clone().unwrap();
        assert_eq!(issued(&store).unwrap(), [key(&saved), key(&lost)]);

        let restarted = Engine::with_store(tokio::runtime::Handle::current(), Default::default(), store.clone());
        restarted.set_credential_vault(vault.clone());
        assert_eq!(restarted.sweep_orphaned_credentials().unwrap(), 1);
        assert_eq!(vault.entries.lock().unwrap().keys().cloned().collect::<Vec<_>>(), [key(&saved)]);
        assert_eq!(issued(&store).unwrap(), [key(&saved)]);
        // Once the owner drops the rule, the entry no longer has a claim.
        store.set_setting("media_preferences", "{}").unwrap();
        assert_eq!(restarted.sweep_orphaned_credentials().unwrap(), 1);
        assert!(vault.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sweep_removes_only_this_stores_unreferenced_entries_and_retries_refused_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::Store::open(&dir.path().join("tasks.db")).unwrap());
        let engine = Engine::with_store(tokio::runtime::Handle::current(), Default::default(), store.clone());
        let vault = Arc::new(Probe::default());
        engine.set_credential_vault(vault.clone());
        engine.set_site_auth(system_rule("https://example.com"), secret("kept")).unwrap();
        let policy = NetworkPolicy {
            proxy: Some(crate::ProxyConfig { url: "http://127.0.0.1:12345".into(), bypass: vec![] }),
            proxy_auth: Some(
                crate::ProxyAuthRule::new(
                    "http://127.0.0.1:12345",
                    crate::ProxyAuthScheme::Basic,
                    "user".into(),
                    CredentialStorage::System,
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        engine.save_network_policy(policy, secret("kept-proxy")).unwrap();
        // A crash between writing a secret and saving its rule leaves this behind.
        let orphan = engine.issue_credential(vault.as_ref(), "https://crashed.example", &secret("lost").unwrap()).unwrap();
        // Another data directory's entry in the same OS vault.
        let foreign = "f".repeat(64);
        vault.set(&foreign, &secret("theirs").unwrap()).unwrap();
        assert_eq!(vault.entries.lock().unwrap().len(), 4);

        // A restarted engine has loaded neither the rules nor the proxy policy yet.
        let restarted = Engine::with_store(tokio::runtime::Handle::current(), Default::default(), store.clone());
        restarted.set_credential_vault(vault.clone());
        vault.refuse_delete.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(restarted.sweep_orphaned_credentials().unwrap(), 0);
        assert!(vault.entries.lock().unwrap().contains_key(&orphan));
        vault.refuse_delete.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(restarted.sweep_orphaned_credentials().unwrap(), 1);
        let left: Vec<String> = vault.entries.lock().unwrap().keys().cloned().collect();
        assert_eq!(left.len(), 3);
        assert!(left.contains(&foreign) && !left.contains(&orphan));
        assert_eq!(issued(&store).unwrap().len(), 2);
        assert_eq!(restarted.sweep_orphaned_credentials().unwrap(), 0);
        assert_eq!(vault.entries.lock().unwrap().len(), 3);

        // A real start: loading sweeps in the background, before the saved proxy policy is applied.
        let lost =
            restarted.issue_credential(vault.as_ref(), "https://crashed-again.example", &secret("lost").unwrap()).unwrap();
        restarted.load(false).unwrap();
        // The sweep rewrites the record as its last step.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while issued(&store).unwrap().len() != 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the background sweep settles the orphan");
        let left: Vec<String> = vault.entries.lock().unwrap().keys().cloned().collect();
        assert_eq!(left.len(), 3);
        assert!(left.contains(&foreign) && !left.contains(&lost));
        restarted.set_network_policy(serde_json::from_str(&store.get_setting(NETWORK_SETTING).unwrap().unwrap()).unwrap()).unwrap();
        let network = restarted.inner.network.lock().unwrap().clone();
        assert_eq!(network.auth.credentials(&network.auth.rules[0]).await.unwrap().unwrap().expose(), "kept");
        let proxy = network.policy.proxy_auth.as_ref().unwrap();
        assert_eq!(network.auth.proxy_credentials(proxy).await.unwrap().unwrap().expose(), "kept-proxy");
        drop(network);
        restarted.remove_site_auth("https://example.com").unwrap();
        restarted.save_network_policy(NetworkPolicy::default(), None).unwrap();
        assert_eq!(vault.entries.lock().unwrap().keys().cloned().collect::<Vec<_>>(), [foreign]);
    }
}
