// SPDX-License-Identifier: MPL-2.0
//! The settings service, for std apps: the app's own settings and the
//! system's (`interfaces::Settings`), through heap page
//! [`crate::platform::SETTINGS_PAGE`].

use crate::platform::{SETTINGS_PAGE, uses_slot};
use interfaces::settings::{KEY, KEY_MAX, VALUE, VALUE_MAX};
use interfaces::{Settings, SettingsClient};
use rt::cell::{HEAP_FRAMES, heap};

pub use interfaces::settings::{OWN, SYSTEM, system};

fn frame() -> &'static mut [u8; 4096] {
    // SAFETY: the heap page is this cell's own, mapped read-write for its
    // life; the settings service reads it only during a call.
    unsafe { &mut *(heap(SETTINGS_PAGE) as *mut [u8; 4096]) }
}

pub struct Prefs {
    client: SettingsClient,
}

impl Prefs {
    /// Attaches to the settings service, if the app uses it (`settings?`
    /// in `uses=`) and it is there.
    pub fn connect() -> Option<Prefs> {
        let mut client = SettingsClient::new(uses_slot("settings")?);
        client.attach(HEAP_FRAMES + SETTINGS_PAGE).ok()?;
        Some(Prefs { client })
    }

    fn put_key(key: &str) -> u64 {
        let n = key.len().min(KEY_MAX);
        frame()[KEY..KEY + n].copy_from_slice(&key.as_bytes()[..n]);
        n as u64
    }

    /// The value of `key` in `scope` ([`OWN`] or [`SYSTEM`]).
    pub fn get(&mut self, scope: u64, key: &str) -> Option<String> {
        let k = Self::put_key(key);
        let n = (self.client.get(scope, k).ok()? as usize).min(VALUE_MAX);
        Some(String::from_utf8_lossy(&frame()[VALUE..VALUE + n]).into_owned())
    }

    /// Sets `key` in `scope` (the system's only for a `syssettings=yes`
    /// app). Errors are the interface's (`rt::idl::err`).
    pub fn set(&mut self, scope: u64, key: &str, value: &str) -> Result<(), u64> {
        let k = Self::put_key(key);
        let n = value.len().min(VALUE_MAX);
        frame()[VALUE..VALUE + n].copy_from_slice(&value.as_bytes()[..n]);
        self.client.set(scope, k, n as u64).map(|_| ())
    }
}
