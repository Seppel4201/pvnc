//! Windows: LogonUserW with a network logon (checks the password, starts nothing).

use anyhow::Result;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW};
use windows::core::PCWSTR;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Accepts "name", "COMPUTER\name", "DOMAIN\name", "name@domain" and Microsoft
/// accounts ("MicrosoftAccount\you@example.com" or just the e-mail address).
fn split(user: &str) -> (Option<&str>, String) {
    if let Some((domain, name)) = user.split_once('\\') {
        return (Some(domain), name.to_owned());
    }
    if user.contains('@') {
        // UPN form: LogonUser wants no separate domain then.
        return (None, user.to_owned());
    }
    (Some("."), user.to_owned()) // local account
}

pub fn verify(user: &str, password: &str) -> Result<bool> {
    let (domain, name) = split(user);
    let mut tries = vec![(domain.map(str::to_owned), name.clone())];
    // A bare e-mail address can be a Microsoft account signed in on this PC.
    if domain.is_none() {
        tries.push((Some("MicrosoftAccount".into()), name.clone()));
    }
    let mut pw = wide(password);
    let mut ok = false;
    for (domain, name) in tries {
        let name = wide(&name);
        let domain = domain.map(|d| wide(&d));
        let mut token = HANDLE::default();
        let res = unsafe {
            LogonUserW(
                PCWSTR(name.as_ptr()),
                domain
                    .as_ref()
                    .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
                PCWSTR(pw.as_ptr()),
                LOGON32_LOGON_NETWORK,
                LOGON32_PROVIDER_DEFAULT,
                &mut token,
            )
        };
        if res.is_ok() {
            unsafe {
                let _ = CloseHandle(token);
            }
            ok = true;
            break;
        }
    }
    pw.fill(0);
    if !ok {
        tracing::debug!(user, "Anmeldung abgelehnt");
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_forms() {
        assert_eq!(split("seppel"), (Some("."), "seppel".into()));
        assert_eq!(split("BUERO\\seppel"), (Some("BUERO"), "seppel".into()));
        assert_eq!(split("a@b.de"), (None, "a@b.de".into()));
    }
}
