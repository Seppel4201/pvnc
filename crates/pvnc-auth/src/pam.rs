//! Minimal PAM client (authenticate + account check), loaded with dlopen.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use anyhow::{Context, Result, bail};
use libloading::{Library, Symbol};

const PAM_SUCCESS: c_int = 0;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;
/// Same values in Linux-PAM and OpenPAM.
const PAM_RHOST: c_int = 4;
const PAM_AUTHTOK: c_int = 6;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

type ConvFn = unsafe extern "C" fn(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int;

#[repr(C)]
struct PamConv {
    conv: ConvFn,
    appdata: *mut c_void,
}

struct Credentials {
    user: CString,
    password: CString,
}

/// Answers PAM's prompts: the password for hidden prompts, the user for visible ones.
unsafe extern "C" fn conversation(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    if num_msg <= 0 || msg.is_null() || resp.is_null() || appdata.is_null() {
        return PAM_CONV_ERR;
    }
    let creds = unsafe { &*(appdata as *const Credentials) };
    let n = num_msg as usize;
    let replies = unsafe { libc::calloc(n, size_of::<PamResponse>()) as *mut PamResponse };
    if replies.is_null() {
        return PAM_BUF_ERR;
    }
    for i in 0..n {
        // Both Linux-PAM and OpenPAM pass an array of pointers.
        let m = unsafe { *msg.add(i) };
        if m.is_null() {
            continue;
        }
        let answer = match unsafe { (*m).msg_style } {
            PAM_PROMPT_ECHO_OFF => Some(&creds.password),
            PAM_PROMPT_ECHO_ON => Some(&creds.user),
            _ => None, // info and error texts need no answer
        };
        if let Some(a) = answer {
            // PAM frees the answers with free().
            unsafe { (*replies.add(i)).resp = libc::strdup(a.as_ptr()) };
        }
    }
    unsafe { *resp = replies };
    PAM_SUCCESS
}

#[cfg(target_os = "macos")]
const LIBRARIES: &[&str] = &["/usr/lib/libpam.2.dylib", "libpam.dylib"];
#[cfg(not(target_os = "macos"))]
const LIBRARIES: &[&str] = &["libpam.so.0", "libpam.so"];

/// macOS: "authorization" checks against Open Directory and is always present.
/// Linux: an own "pvnc" service if the admin created one, else "login".
fn service() -> &'static str {
    if cfg!(target_os = "macos") {
        "authorization"
    } else if std::path::Path::new("/etc/pam.d/pvnc").exists() {
        "pvnc"
    } else {
        "login"
    }
}

pub fn verify(user: &str, password: &str) -> Result<bool> {
    let lib = LIBRARIES
        .iter()
        .find_map(|l| unsafe { Library::new(l) }.ok())
        .context("PAM ist auf diesem System nicht verfügbar")?;
    type Start = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const PamConv,
        *mut *mut c_void,
    ) -> c_int;
    type Call = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type SetItem = unsafe extern "C" fn(*mut c_void, c_int, *const c_void) -> c_int;
    unsafe {
        let start: Symbol<Start> = lib.get(b"pam_start\0")?;
        let authenticate: Symbol<Call> = lib.get(b"pam_authenticate\0")?;
        let acct_mgmt: Symbol<Call> = lib.get(b"pam_acct_mgmt\0")?;
        let end: Symbol<Call> = lib.get(b"pam_end\0")?;
        let set_item: Symbol<SetItem> = lib.get(b"pam_set_item\0")?;

        let creds = Box::new(Credentials {
            user: CString::new(user)?,
            password: CString::new(password)?,
        });
        let conv = PamConv {
            conv: conversation,
            appdata: &*creds as *const Credentials as *mut c_void,
        };
        let service = CString::new(service())?;
        let mut handle: *mut c_void = ptr::null_mut();
        let rc = start(service.as_ptr(), creds.user.as_ptr(), &conv, &mut handle);
        if rc != PAM_SUCCESS || handle.is_null() {
            bail!("PAM-Start fehlgeschlagen ({rc})");
        }
        let rhost = CString::new("pvnc")?;
        let _ = set_item(handle, PAM_RHOST, rhost.as_ptr().cast());
        // Hand over the password up front: macOS' Open Directory module (use_first_pass)
        // never asks for it and fails without it. Linux-PAM refuses this item from
        // applications; its modules ask through the conversation instead.
        let _ = set_item(handle, PAM_AUTHTOK, creds.password.as_ptr().cast());
        let mut rc = authenticate(handle, 0);
        if rc == PAM_SUCCESS {
            // Locked or expired accounts must not get in either.
            rc = acct_mgmt(handle, 0);
        }
        end(handle, rc);
        if rc != PAM_SUCCESS {
            tracing::debug!(user, code = rc, "Anmeldung abgelehnt");
        }
        drop(creds);
        Ok(rc == PAM_SUCCESS)
    }
}

#[allow(dead_code)]
fn describe(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}
