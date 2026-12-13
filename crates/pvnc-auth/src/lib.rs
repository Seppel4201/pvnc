//! Check a user name and password against the accounts of this computer: the
//! Windows login (LogonUser), and PAM on macOS (Open Directory) and Linux.
//!
//! Linux note: a program that does not run as root can only check the password of
//! the user it runs as (PAM's `unix_chkpwd` rule), so there the host accepts the
//! account that is logged in.

use anyhow::Result;

#[cfg(unix)]
mod pam;
#[cfg(windows)]
mod win;

/// Whether `password` is the password of `user` on this computer. Blocking: PAM may
/// deliberately wait a few seconds after a wrong password.
pub fn verify(user: &str, password: &str) -> Result<bool> {
    let user = user.trim();
    if user.is_empty() || password.is_empty() || user.len() > 256 || password.len() > 1024 {
        return Ok(false);
    }
    if user.contains('\0') || password.contains('\0') {
        return Ok(false);
    }
    #[cfg(unix)]
    return pam::verify(user, password);
    #[cfg(windows)]
    return win::verify(user, password);
    #[cfg(not(any(unix, windows)))]
    anyhow::bail!("Anmeldung wird auf diesem System nicht unterstützt");
}

/// Name of the account this program runs as (shown as a hint on the host).
pub fn current_user() -> Option<String> {
    ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|u| !u.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_odd_input() {
        assert!(!verify("", "x").unwrap());
        assert!(!verify("root", "").unwrap());
        assert!(!verify("ro\0ot", "x").unwrap());
        assert!(!verify(&"a".repeat(300), "x").unwrap());
    }

    #[test]
    fn rejects_wrong_password() {
        let Some(user) = current_user() else { return };
        // A password nobody has. PAM may be unavailable in a test sandbox: then an
        // error is fine too, but never a success.
        assert!(!verify(&user, "pvnc-test-falsches-passwort-1234").unwrap_or(false));
    }
}
