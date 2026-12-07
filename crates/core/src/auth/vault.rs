//! OS credential APIs only; no subprocess command line or plaintext fallback.
use super::AuthSecret;
use crate::{Error, Result};

pub trait CredentialVault: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<AuthSecret>>;
    fn set(&self, key: &str, secret: &AuthSecret) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
}
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemCredentialVault;
const SERVICE: &str = "xin.muffin.swoop.http-auth";

#[cfg(target_os = "macos")]
impl CredentialVault for SystemCredentialVault {
    fn get(&self, key: &str) -> Result<Option<AuthSecret>> {
        use security_framework::passwords::{PasswordOptions, generic_password};
        match generic_password(PasswordOptions::new_generic_password(SERVICE, key)) {
            Ok(bytes) => {
                let bytes = zeroize::Zeroizing::new(bytes);
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| Error::Authentication(swoop_i18n::tr!("系统凭据编码无效").into()))?;
                Ok(Some(AuthSecret::new(text.to_owned())?))
            }
            Err(error) if error.code() == -25300 => Ok(None),
            Err(error) => {
                let code = error.code();
                Err(Error::Authentication(swoop_i18n::trf!("钥匙串读取失败（系统错误 {code}）")))
            }
        }
    }
    fn set(&self, key: &str, secret: &AuthSecret) -> Result<()> {
        security_framework::passwords::set_generic_password(SERVICE, key, secret.expose().as_bytes()).map_err(|error| {
            let code = error.code();
            Error::Authentication(swoop_i18n::trf!("钥匙串保存失败（系统错误 {code}）"))
        })
    }
    fn delete(&self, key: &str) -> Result<()> {
        match security_framework::passwords::delete_generic_password(SERVICE, key) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == -25300 => Ok(()),
            Err(error) => {
                let code = error.code();
                Err(Error::Authentication(swoop_i18n::trf!("钥匙串删除失败（系统错误 {code}）")))
            }
        }
    }
}

#[cfg(windows)]
impl CredentialVault for SystemCredentialVault {
    fn get(&self, key: &str) -> Result<Option<AuthSecret>> {
        credential_manager::read(SERVICE, key)
    }
    fn set(&self, key: &str, secret: &AuthSecret) -> Result<()> {
        credential_manager::write(SERVICE, key, secret)
    }
    fn delete(&self, key: &str) -> Result<()> {
        credential_manager::erase(SERVICE, key)
    }
}

/// Generic credentials named `<service>/<key>`. The service is a parameter so tests can use
/// targets no installed Swoop will ever read.
#[cfg(windows)]
mod credential_manager {
    use super::{AuthSecret, Error, Result};

    pub(super) fn read(service: &str, key: &str) -> Result<Option<AuthSecret>> {
        use windows_sys::Win32::Security::Credentials::*;
        let target = target(service, key);
        let mut credential = std::ptr::null_mut();
        // CredRead allocates the record and blob together; CredFree owns both.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or_default();
            return if code == 1168 {
                Ok(None)
            } else {
                Err(Error::Authentication(swoop_i18n::trf!("Windows 凭据读取失败（系统错误 {code}）")))
            };
        }
        let bytes = unsafe {
            let record = &*credential;
            let bytes = if record.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(record.CredentialBlob, record.CredentialBlobSize as usize).to_vec()
            };
            if record.CredentialBlobSize != 0 {
                use zeroize::Zeroize;
                std::slice::from_raw_parts_mut(record.CredentialBlob, record.CredentialBlobSize as usize).zeroize();
            }
            CredFree(credential.cast());
            zeroize::Zeroizing::new(bytes)
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| Error::Authentication(swoop_i18n::tr!("系统凭据编码无效").into()))?;
        Ok(Some(AuthSecret::new(text.to_owned())?))
    }
    pub(super) fn write(service: &str, key: &str, secret: &AuthSecret) -> Result<()> {
        use windows_sys::Win32::Security::Credentials::*;
        let mut target = target(service, key);
        let mut username: Vec<u16> = "Swoop\0".encode_utf16().collect();
        let mut bytes = zeroize::Zeroizing::new(secret.expose().as_bytes().to_vec());
        let record = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: bytes.len() as u32,
            CredentialBlob: bytes.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: username.as_mut_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        if unsafe { CredWriteW(&record, 0) } == 0 {
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or_default();
            return Err(Error::Authentication(swoop_i18n::trf!("Windows 凭据保存失败（系统错误 {code}）")));
        }
        Ok(())
    }
    pub(super) fn erase(service: &str, key: &str) -> Result<()> {
        use windows_sys::Win32::Security::Credentials::*;
        if unsafe { CredDeleteW(target(service, key).as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or_default();
            if code != 1168 {
                return Err(Error::Authentication(swoop_i18n::trf!("Windows 凭据删除失败（系统错误 {code}）")));
            }
        }
        Ok(())
    }
    fn target(service: &str, key: &str) -> Vec<u16> {
        format!("{service}/{key}\0").encode_utf16().collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A service name unique to this test run. Whatever the test wrote is removed again,
        /// also when an assertion fails.
        struct Scratch(String);
        impl Scratch {
            const KEYS: [&str; 3] = ["first", "second", "empty"];
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                for key in Self::KEYS {
                    let _ = erase(&self.0, key);
                }
            }
        }
        fn secret(value: &str) -> AuthSecret {
            AuthSecret::new(value.into()).unwrap()
        }

        #[test]
        fn credential_manager_stores_replaces_and_removes_exactly_the_named_entry() {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let scratch = Scratch(format!("xin.muffin.swoop.vault-test.{}.{nanos}", std::process::id()));
            let service = scratch.0.as_str();
            assert!(read(service, "first").unwrap().is_none());
            erase(service, "first").unwrap();

            write(service, "first", &secret("pässwörd 密码 ✓")).unwrap();
            write(service, "second", &secret("other")).unwrap();
            write(service, "empty", &secret("")).unwrap();
            assert_eq!(read(service, "first").unwrap().unwrap().expose(), "pässwörd 密码 ✓");
            assert_eq!(read(service, "empty").unwrap().unwrap().expose(), "");
            write(service, "first", &secret("replaced")).unwrap();
            assert_eq!(read(service, "first").unwrap().unwrap().expose(), "replaced");

            erase(service, "first").unwrap();
            assert!(read(service, "first").unwrap().is_none());
            assert_eq!(read(service, "second").unwrap().unwrap().expose(), "other");
            // The longest password the engine accepts still fits one credential blob.
            write(service, "second", &secret(&"x".repeat(2048))).unwrap();
            assert_eq!(read(service, "second").unwrap().unwrap().expose().len(), 2048);
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
impl CredentialVault for SystemCredentialVault {
    fn get(&self, _: &str) -> Result<Option<AuthSecret>> {
        Err(unsupported())
    }
    fn set(&self, _: &str, _: &AuthSecret) -> Result<()> {
        Err(unsupported())
    }
    fn delete(&self, _: &str) -> Result<()> {
        Err(unsupported())
    }
}
#[cfg(not(any(target_os = "macos", windows)))]
fn unsupported() -> Error {
    let _ = SERVICE;
    Error::Authentication(swoop_i18n::tr!("此平台未配置系统凭据库，请使用会话凭据").into())
}
