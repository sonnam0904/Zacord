// SPDX-License-Identifier: GPL-3.0-or-later
//
// Kho khoá của hệ điều hành. `open()` trả kho dùng được, hoặc `Unavailable` khi máy không có kho nào.

use super::{ACCOUNT, SERVICE};

/// Máy không có kho khoá (không phải "có nhưng đang khoá").
pub struct Unavailable(pub String);

pub trait SecretStore {
    fn name(&self) -> &'static str;
    /// `Ok(None)` = kho mở được nhưng chưa có khoá của Zacord. `Err` = kho không cho đọc (đang khoá, bị từ chối…).
    fn get(&self) -> Result<Option<String>, String>;
    fn set(&self, value: &str) -> Result<(), String>;
}

struct Native(keyring::Entry);

impl SecretStore for Native {
    fn name(&self) -> &'static str {
        if cfg!(windows) {
            "Credential Manager của Windows"
        } else if cfg!(target_os = "macos") {
            "Keychain của macOS"
        } else {
            "kho khoá của hệ thống (Secret Service: GNOME Keyring / KWallet)"
        }
    }

    fn get(&self) -> Result<Option<String>, String> {
        match self.0.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, value: &str) -> Result<(), String> {
        self.0.set_password(value).map_err(|e| e.to_string())
    }
}

pub fn open() -> Result<Box<dyn SecretStore>, Unavailable> {
    let native = match keyring::Entry::store_status() {
        Ok(()) => keyring::Entry::new(SERVICE, ACCOUNT).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match native {
        Ok(entry) => Ok(Box::new(Native(entry))),
        #[cfg(all(unix, not(target_os = "macos")))]
        Err(why) => kwallet::open().ok_or(Unavailable(why)),
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        Err(why) => Err(Unavailable(why)),
    }
}

/// KWallet qua D-Bus (`org.kde.KWallet`) — cho KDE đời cũ, nơi KWallet chưa phục vụ chuẩn Secret Service.
#[cfg(all(unix, not(target_os = "macos")))]
mod kwallet {
    use super::{SecretStore, ACCOUNT, SERVICE};
    use zbus::blocking::{Connection, Proxy};

    pub struct KWallet {
        proxy: Proxy<'static>,
    }

    pub fn open() -> Option<Box<dyn SecretStore>> {
        let conn = Connection::session().ok()?;
        let bus = Proxy::new(&conn, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus").ok()?;
        let running: Vec<String> = bus.call("ListNames", &()).unwrap_or_default();
        let startable: Vec<String> = bus.call("ListActivatableNames", &()).unwrap_or_default();
        for (service, path) in [("org.kde.kwalletd6", "/modules/kwalletd6"), ("org.kde.kwalletd5", "/modules/kwalletd5")] {
            if !running.iter().chain(&startable).any(|n| n == service) {
                continue;
            }
            let Ok(proxy) = Proxy::new(&conn, service, path, "org.kde.KWallet") else { continue };
            if proxy.call::<_, _, bool>("isEnabled", &()).unwrap_or(false) {
                return Some(Box::new(KWallet { proxy }));
            }
        }
        None
    }

    impl KWallet {
        /// Mở ví mặc định (KWallet tự hỏi mật khẩu ví nếu đang khoá) → mã phiên.
        fn handle(&self) -> Result<i32, String> {
            let wallet: String = self.proxy.call("networkWallet", &()).map_err(|e| e.to_string())?;
            let handle: i32 = self.proxy.call("open", &(wallet, 0i64, SERVICE)).map_err(|e| e.to_string())?;
            if handle < 0 { Err("ví đang khoá hoặc bị từ chối".into()) } else { Ok(handle) }
        }
    }

    impl SecretStore for KWallet {
        fn name(&self) -> &'static str {
            "KWallet"
        }

        fn get(&self) -> Result<Option<String>, String> {
            let handle = self.handle()?;
            let has: bool = self.proxy.call("hasEntry", &(handle, SERVICE, ACCOUNT, SERVICE)).map_err(|e| e.to_string())?;
            if !has {
                return Ok(None);
            }
            let value: String = self.proxy.call("readPassword", &(handle, SERVICE, ACCOUNT, SERVICE)).map_err(|e| e.to_string())?;
            Ok(Some(value).filter(|v| !v.is_empty()))
        }

        fn set(&self, value: &str) -> Result<(), String> {
            let handle = self.handle()?;
            let has: bool = self.proxy.call("hasFolder", &(handle, SERVICE, SERVICE)).map_err(|e| e.to_string())?;
            if !has {
                let _: bool = self.proxy.call("createFolder", &(handle, SERVICE, SERVICE)).map_err(|e| e.to_string())?;
            }
            let code: i32 = self.proxy.call("writePassword", &(handle, SERVICE, ACCOUNT, value, SERVICE)).map_err(|e| e.to_string())?;
            if code == 0 { Ok(()) } else { Err(format!("KWallet từ chối ghi (mã {code})")) }
        }
    }
}
