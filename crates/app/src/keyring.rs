//! Saved database passwords in the OS keyring: the Windows Credential Manager, the Secret Service on Linux, the
//! Keychain on macOS. gpui's own credentials API would file them under Zed's name, so these entries say Dirigent.
//! Run off the UI thread.

/// `key`: what the password opens (`user@host:port`); the entry is "Dirigent: <key>".
#[cfg(windows)]
pub async fn write(key: &str, secret: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredWriteW,
    };
    let mut target = wide(key);
    // SAFETY: an all-zero CREDENTIALW is valid (null pointers, no attributes); the fields set point to live buffers.
    let mut c: CREDENTIALW = unsafe { std::mem::zeroed() };
    c.Type = CRED_TYPE_GENERIC;
    c.TargetName = target.as_mut_ptr();
    c.CredentialBlobSize = secret.len() as u32;
    c.CredentialBlob = secret.as_ptr() as *mut u8;
    c.Persist = CRED_PERSIST_LOCAL_MACHINE;
    // SAFETY: `c` and the buffers it points to outlive the call.
    if unsafe { CredWriteW(&c, 0) } == 0 { Err(last_error()) } else { Ok(()) }
}

/// Ok(None): nothing saved under `key`.
#[cfg(windows)]
pub async fn read(key: &str) -> Result<Option<String>, String> {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW};
    let target = wide(key);
    let mut c: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: a NUL-terminated name; on success `c` points to a CREDENTIALW until CredFree.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut c) } == 0 {
        // SAFETY: plain FFI call.
        return if unsafe { GetLastError() } == ERROR_NOT_FOUND { Ok(None) } else { Err(last_error()) };
    }
    // SAFETY: CredReadW succeeded: the blob is CredentialBlobSize bytes, valid until CredFree.
    let secret = unsafe {
        let blob = std::slice::from_raw_parts((*c).CredentialBlob, (*c).CredentialBlobSize as usize);
        let s = String::from_utf8_lossy(blob).into_owned();
        CredFree(c as *const _);
        s
    };
    Ok(Some(secret))
}

/// Nothing saved: Ok too.
#[cfg(windows)]
pub async fn delete(key: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
    let target = wide(key);
    // SAFETY: a NUL-terminated name.
    if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0
        && unsafe { GetLastError() } != ERROR_NOT_FOUND
    {
        return Err(last_error());
    }
    Ok(())
}

#[cfg(windows)]
fn wide(key: &str) -> Vec<u16> {
    format!("Dirigent: {key}").encode_utf16().chain(Some(0)).collect()
}

#[cfg(windows)]
fn last_error() -> String {
    format!("Credential Manager: {}", std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
pub async fn write(key: &str, secret: &str) -> Result<(), String> {
    let k = keyring().await?;
    k.create_item(&format!("Dirigent: {key}"), &attrs(key), secret.as_bytes(), true).await.map_err(fail)
}

#[cfg(target_os = "linux")]
pub async fn read(key: &str) -> Result<Option<String>, String> {
    let k = keyring().await?;
    let Some(item) = k.search_items(&attrs(key)).await.map_err(fail)?.into_iter().next() else { return Ok(None) };
    item.unlock().await.map_err(fail)?;
    let secret = item.secret().await.map_err(fail)?;
    Ok(Some(String::from_utf8_lossy(secret.as_bytes()).into_owned()))
}

#[cfg(target_os = "linux")]
pub async fn delete(key: &str) -> Result<(), String> {
    keyring().await?.delete(&attrs(key)).await.map_err(fail)
}

#[cfg(target_os = "linux")]
async fn keyring() -> Result<oo7::Keyring, String> {
    let k = oo7::Keyring::new().await.map_err(fail)?;
    k.unlock().await.map_err(fail)?;
    Ok(k)
}

#[cfg(target_os = "linux")]
fn attrs(key: &str) -> [(&'static str, &str); 2] {
    [("application", "dirigent"), ("dirigent-database", key)]
}

#[cfg(target_os = "linux")]
fn fail(e: oo7::Error) -> String {
    format!("Keyring: {e}")
}

// macOS: an internet password whose server is "Dirigent: <key>" (the name Keychain Access lists).
#[cfg(target_os = "macos")]
pub async fn write(key: &str, secret: &str) -> Result<(), String> {
    gpui_apple::keychain::write_credentials(&format!("Dirigent: {key}"), key, secret.as_bytes()).map_err(mac_fail)
}

#[cfg(target_os = "macos")]
pub async fn read(key: &str) -> Result<Option<String>, String> {
    let item = gpui_apple::keychain::read_credentials(&format!("Dirigent: {key}")).map_err(mac_fail)?;
    Ok(item.map(|(_, secret)| String::from_utf8_lossy(&secret).into_owned()))
}

#[cfg(target_os = "macos")]
pub async fn delete(key: &str) -> Result<(), String> {
    match gpui_apple::keychain::delete_credentials(&format!("Dirigent: {key}")) {
        // errSecItemNotFound: nothing saved.
        Err(gpui_apple::keychain::KeychainError::Security { status: -25300, .. }) => Ok(()),
        r => r.map_err(mac_fail),
    }
}

#[cfg(target_os = "macos")]
fn mac_fail(e: gpui_apple::keychain::KeychainError) -> String {
    format!("Keychain: {e}")
}
