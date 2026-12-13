//! Watches the registry for file association changes.
//!
//! Installing, removing or updating a program rewrites the file association keys under
//! `Software\Classes` (and the user's choices under `Explorer\FileExts`). Windows tells shell
//! clients with `SHCNE_ASSOCCHANGED`, which is why File Explorer shows the new icons at once. Arke
//! watches those keys directly with `RegNotifyChangeKeyValue`, so it does not depend on a
//! broadcast that only Explorer reliably gets: when a key changes, [`watch`]'s callback repaints
//! the windows and the media cache asks Windows for the icons again (see `media::ASSOC_EPOCH`).

use std::sync::OnceLock;

use windows::Win32::Foundation::{HANDLE, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET,
    REG_NOTIFY_CHANGE_NAME, REG_NOTIFY_FILTER, RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, WaitForMultipleObjects,
};
use windows::core::PCWSTR;

/// Called when the associations changed. Set once, before the watcher starts.
static CHANGED: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Keys whose changes can change an icon: per-user and machine file associations, and the user's
/// choices of default apps.
const WATCHED: [(HKEY, &str); 3] = [
    (HKEY_CURRENT_USER, r"Software\Classes"),
    (HKEY_LOCAL_MACHINE, r"Software\Classes"),
    (
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts",
    ),
];

/// A change in a value or in the key tree below it.
const CHANGE: REG_NOTIFY_FILTER =
    REG_NOTIFY_FILTER(REG_NOTIFY_CHANGE_LAST_SET.0 | REG_NOTIFY_CHANGE_NAME.0);

/// Starts watching for association changes. `changed` runs on a background thread (and must not
/// touch a window); returns false if the watcher couldn't be started.
pub(crate) fn watch(changed: impl Fn() + Send + Sync + 'static) -> bool {
    if CHANGED.set(Box::new(changed)).is_err() {
        // Already watching: the first watcher serves every caller.
        return true;
    }
    std::thread::Builder::new()
        .name("assoc-notify".into())
        .spawn(run)
        .map_or_else(
            |err| {
                log::warn!("association watcher: {err}");
                false
            },
            |_| true,
        )
}

fn run() {
    // One event per key: a change in any of them wakes the wait below.
    let mut keys: Vec<HKEY> = Vec::new();
    let mut events: Vec<HANDLE> = Vec::new();
    for (root, path) in WATCHED {
        let Some(key) = open(root, path) else {
            continue;
        };
        // SAFETY: a manual-reset event for this thread.
        match unsafe { CreateEventW(None, true, false, None) } {
            Ok(event) => {
                keys.push(key);
                events.push(event);
            }
            Err(err) => {
                log::warn!("association watcher: no event for {path}: {err}");
                // SAFETY: opened above.
                let _ = unsafe { RegCloseKey(key) };
            }
        }
    }
    if events.is_empty() {
        log::warn!("association watcher: none of the association keys could be watched");
        close(keys);
        return;
    }
    loop {
        // One-shot notifications: arm every key again for the next change.
        for (key, event) in keys.iter().zip(&events) {
            // SAFETY: an open key with KEY_NOTIFY and our own event.
            let armed = unsafe { RegNotifyChangeKeyValue(*key, true, CHANGE, Some(*event), true) };
            if armed != WIN32_ERROR(0) {
                log::debug!("association watcher: could not arm a key ({armed:?})");
            }
        }
        // SAFETY: our own events; waits until any watched key changes.
        let _ = unsafe { WaitForMultipleObjects(&events, false, INFINITE) };
        // An installer writes many values in a row: one notification for the batch, after it
        // settles, is enough for a repaint and a fresh icon lookup.
        std::thread::sleep(std::time::Duration::from_millis(400));
        if let Some(changed) = CHANGED.get() {
            changed();
        }
        for event in &events {
            // SAFETY: manual-reset; the next wait starts from clear events.
            let _ = unsafe { ResetEvent(*event) };
        }
    }
}

/// Opens `path` under `root` for change notifications.
fn open(root: HKEY, path: &str) -> Option<HKEY> {
    let wide: Vec<u16> = arke_core::wide(path);
    let mut key = HKEY::default();
    // SAFETY: a NUL-terminated subkey name; `key` is a valid out pointer.
    let result =
        unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), None, KEY_NOTIFY, &raw mut key) };
    if result == WIN32_ERROR(0) {
        Some(key)
    } else {
        log::debug!("association watcher: cannot watch {path} ({result:?})");
        None
    }
}

fn close(keys: Vec<HKEY>) {
    for key in keys {
        // SAFETY: opened above and closed once.
        let _ = unsafe { RegCloseKey(key) };
    }
}

/// Opens the same keys the watcher does, to prove the API and access work here.
#[cfg(test)]
mod tests {
    use super::{WATCHED, close, open};

    #[test]
    fn the_association_keys_can_be_watched() {
        let opened: Vec<_> = WATCHED
            .iter()
            .filter_map(|(root, path)| open(*root, path))
            .collect();
        assert!(!opened.is_empty(), "no association key could be watched");
        close(opened);
    }
}

#[cfg(test)]
mod live_tests {
    use super::watch;
    use std::time::Duration;
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, RegCloseKey, RegCreateKeyW, RegDeleteKeyW,
    };
    use windows::core::PCWSTR;

    /// A new key under `Software\Classes` (what an installer writes) wakes the watcher. Ignored in
    /// CI: it writes to the current user's registry for a moment.
    #[test]
    #[ignore = "writes and removes a test key under HKCU\\Software\\Classes"]
    fn a_change_under_classes_notifies() {
        let (tx, rx) = flume::bounded(1);
        assert!(watch(move || {
            let _ = tx.try_send(());
        }));
        // The watcher opens the keys and arms the notifications on its own thread; keep writing
        // new keys until one of them reaches it (the arm may land after the first write).
        let mut made = Vec::new();
        let mut notified = false;
        for serial in 0..20 {
            let name = format!(
                "Software\\Classes\\ArkeIconWatchTest{}_{serial}",
                std::process::id()
            );
            let wide: Vec<u16> = arke_core::wide(name.as_str());
            let mut key = HKEY::default();
            // SAFETY: a NUL-terminated subkey name under the current user's classes.
            let created =
                unsafe { RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), &raw mut key) };
            assert_eq!(created, WIN32_ERROR(0), "cannot make the test key");
            // SAFETY: the key made above.
            let _ = unsafe { RegCloseKey(key) };
            made.push(name);
            if rx.recv_timeout(Duration::from_millis(700)).is_ok() {
                notified = true;
                break;
            }
        }
        if !notified {
            notified = rx.recv_timeout(Duration::from_secs(2)).is_ok();
        }
        for name in &made {
            let wide: Vec<u16> = arke_core::wide(name.as_str());
            // SAFETY: the subkey made above.
            let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr())) };
        }
        assert!(notified, "no notification for a new Classes key");
    }
}

#[cfg(test)]
mod value_tests {
    use super::watch;
    use std::time::Duration;
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, REG_SZ, RegCloseKey, RegCreateKeyW, RegDeleteKeyW,
        RegDeleteValueW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    /// A value changed in an existing key below `Software\Classes` (like `DefaultIcon`) wakes
    /// the watcher. Ignored in CI: it writes to the current user's registry for a moment.
    #[test]
    #[ignore = "writes and removes a test key under HKCU\\Software\\Classes"]
    fn a_value_change_in_a_subkey_notifies() {
        let (tx, rx) = flume::bounded(1);
        assert!(watch(move || {
            let _ = tx.try_send(());
        }));
        let key_name = format!("Software\\Classes\\ArkeIconValueTest{}", std::process::id());
        let key_wide: Vec<u16> = arke_core::wide(key_name.as_str());
        let mut key = HKEY::default();
        // SAFETY: a NUL-terminated subkey name under the current user's classes.
        let created =
            unsafe { RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(key_wide.as_ptr()), &raw mut key) };
        assert_eq!(created, WIN32_ERROR(0), "cannot make the test key");
        let value_name = windows::core::w!("Icon");
        let value: Vec<u8> = "1"
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut notified = false;
        for _ in 0..20 {
            // SAFETY: the key made above, a NUL-terminated value name and a REG_SZ buffer.
            let set =
                unsafe { RegSetValueExW(key, value_name, None, REG_SZ, Some(value.as_slice())) };
            assert_eq!(set, WIN32_ERROR(0), "cannot write the test value");
            if rx.recv_timeout(Duration::from_millis(700)).is_ok() {
                notified = true;
                break;
            }
        }
        // SAFETY: the key and the value name made above.
        let _ = unsafe { RegDeleteValueW(key, value_name) };
        // SAFETY: the key made above.
        let _ = unsafe { RegCloseKey(key) };
        // SAFETY: the subkey made above.
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(key_wide.as_ptr())) };
        assert!(notified, "no notification for a changed value");
    }
}
