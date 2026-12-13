//! Signed self-update from the official GitHub releases.
//!
//! A host follows the version of the viewer that controls it: when a logged-in viewer
//! runs a newer version, the host downloads exactly that release, checks its signature
//! and replaces its own program file.
//!
//! The release workflow signs, for every program file, the text
//! `pvnc-release-v1\n<tag>\n<asset>\n<sha256 hex>\n` with an Ed25519 key that only the
//! repository's CI knows. The public half is built into PVNC ([`PUBLIC_KEY`]). So a
//! download is only installed if it is exactly the file that CI built for that version
//! and this system: a changed file, a file of another version (no downgrades) or of
//! another system is refused.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

/// Release signing key (Ed25519, raw 32 bytes): 7f4d7fa97202b9d8fbe0a135b76a97ff90482c0f87e28d789cc973402faa6ccf.
/// The private half is the repository secret `PVNC_SIGNING_KEY`.
pub const PUBLIC_KEY: Option<[u8; 32]> = Some([
    0x7f, 0x4d, 0x7f, 0xa9, 0x72, 0x02, 0xb9, 0xd8, 0xfb, 0xe0, 0xa1, 0x35, 0xb7, 0x6a, 0x97, 0xff,
    0x90, 0x48, 0x2c, 0x0f, 0x87, 0xe2, 0x8d, 0x78, 0x9c, 0xc9, 0x73, 0x40, 0x2f, 0xaa, 0x6c, 0xcf,
]);

/// Where releases come from. Fixed: a viewer can only name a version, never a source.
const RELEASES: &str = "https://github.com/Seppel4201/pvnc/releases/download";
/// Largest program file we accept.
const MAX_SIZE: u64 = 200 * 1024 * 1024;

/// Exit code of a host that updated itself and wants to be started again by its parent
/// (the start window).
pub const EXIT_UPDATED: i32 = 42;

/// Version of this program.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Name of the program file in a release for this system, if there is one.
pub fn asset_name() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some("pvnc-windows-x64.exe")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("pvnc-macos-arm64")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("pvnc-linux-x64")
    } else {
        None
    }
}

/// Whether `candidate` is a newer release version than `current`. Anything that is not
/// a plain version number (or a pre-release) is never newer.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let (Ok(c), Ok(cur)) = (
        semver::Version::parse(candidate),
        semver::Version::parse(current),
    ) else {
        return false;
    };
    c.pre.is_empty() && c.build.is_empty() && c > cur
}

/// The text the release workflow signs for one program file.
pub fn signed_text(tag: &str, asset: &str, file: &[u8]) -> String {
    let hash: String = Sha256::digest(file)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("pvnc-release-v1\n{tag}\n{asset}\n{hash}\n")
}

/// Check that `file` is the program file `asset` of release `tag`, signed by `key`.
pub fn verify(key: &[u8; 32], tag: &str, asset: &str, file: &[u8], signature: &[u8]) -> Result<()> {
    let text = signed_text(tag, asset, file);
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(text.as_bytes(), signature)
        .map_err(|_| anyhow::anyhow!("Signatur des Updates ungültig"))
}

/// Download release `version` for this system and check its signature.
/// Blocking; returns the verified program file.
pub fn download(version: &str) -> Result<Vec<u8>> {
    let key = PUBLIC_KEY.context("Diese Version kann sich nicht selbst aktualisieren")?;
    let asset = asset_name().context("Für dieses System gibt es keine Updates")?;
    ensure!(
        semver::Version::parse(version).is_ok(),
        "ungültige Versionsnummer"
    );
    let tag = format!("v{version}");
    let file = fetch(&format!("{RELEASES}/{tag}/{asset}"))?;
    let signature = fetch(&format!("{RELEASES}/{tag}/{asset}.sig"))?;
    verify(&key, &tag, asset, &file, &signature)?;
    Ok(file)
}

fn agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        // ring is already in the program for WireGuard; aws-lc would add a C build.
        // Post-quantum key exchange does not matter here: the signature protects the file.
        .unversioned_rustls_crypto_provider(std::sync::Arc::new({
            #[allow(deprecated)]
            rustls::crypto::ring::default_provider()
        }))
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .build()
        .new_agent()
}

fn fetch(url: &str) -> Result<Vec<u8>> {
    let mut resp = agent()
        .get(url)
        .call()
        .with_context(|| format!("Download {url}"))?;
    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(MAX_SIZE + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("Download {url}"))?;
    ensure!(buf.len() as u64 <= MAX_SIZE, "Download zu groß");
    Ok(buf)
}

/// Replace the running program file with `file`. Returns its path.
pub fn install(file: &[u8]) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Programmpfad unbekannt")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    replace(&exe, file)?;
    Ok(exe)
}

/// Write `file` next to `exe` and move it into place. The old file stays usable for
/// the running process (unix: the inode lives on; Windows: it is renamed aside).
fn replace(exe: &Path, file: &[u8]) -> Result<()> {
    let dir = exe.parent().context("Programmordner unbekannt")?;
    let name = exe
        .file_name()
        .context("Programmname unbekannt")?
        .to_string_lossy();
    let new = dir.join(format!(".{name}.new"));
    std::fs::write(&new, file).with_context(|| format!("{} schreiben", new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        // A running exe cannot be overwritten, but it can be renamed.
        let old = dir.join(format!("{name}.old"));
        let _ = std::fs::remove_file(&old);
        if let Err(e) = std::fs::rename(exe, &old) {
            let _ = std::fs::remove_file(&new);
            return Err(e).with_context(|| format!("{} umbenennen", exe.display()));
        }
    }
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::remove_file(&new);
        bail!("{} ersetzen: {e}", exe.display());
    }
    Ok(())
}

/// Remove what an earlier update left behind (Windows keeps the old exe until then).
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe()
        && let (Some(dir), Some(name)) = (exe.parent(), exe.file_name())
    {
        let _ = std::fs::remove_file(dir.join(format!("{}.old", name.to_string_lossy())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn keypair() -> Ed25519KeyPair {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    fn sign(k: &Ed25519KeyPair, tag: &str, asset: &str, file: &[u8]) -> Vec<u8> {
        k.sign(signed_text(tag, asset, file).as_bytes())
            .as_ref()
            .to_vec()
    }

    fn public(k: &Ed25519KeyPair) -> [u8; 32] {
        k.public_key().as_ref().try_into().unwrap()
    }

    #[test]
    fn accepts_the_signed_file() {
        let k = keypair();
        let sig = sign(&k, "v0.2.0", "pvnc-linux-x64", b"program");
        verify(&public(&k), "v0.2.0", "pvnc-linux-x64", b"program", &sig).unwrap();
    }

    #[test]
    fn refuses_changed_or_mislabeled_files() {
        let k = keypair();
        let sig = sign(&k, "v0.2.0", "pvnc-linux-x64", b"program");
        let key = public(&k);
        // Changed file.
        assert!(verify(&key, "v0.2.0", "pvnc-linux-x64", b"progran", &sig).is_err());
        // Signed file of an older release offered as a newer one.
        assert!(verify(&key, "v0.3.0", "pvnc-linux-x64", b"program", &sig).is_err());
        // File for another system.
        assert!(verify(&key, "v0.2.0", "pvnc-windows-x64.exe", b"program", &sig).is_err());
        // Signed by someone else.
        let other = keypair();
        let forged = sign(&other, "v0.2.0", "pvnc-linux-x64", b"program");
        assert!(verify(&key, "v0.2.0", "pvnc-linux-x64", b"program", &forged).is_err());
        // Garbage signature.
        assert!(verify(&key, "v0.2.0", "pvnc-linux-x64", b"program", b"x").is_err());
    }

    #[test]
    fn only_newer_release_versions() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("0.2.0-beta", "0.1.0"));
        assert!(!is_newer("../../evil", "0.1.0"));
        assert!(!is_newer("", "0.1.0"));
    }

    #[test]
    fn replaces_the_program_file() {
        let dir = std::env::temp_dir().join(format!("pvnc-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("pvnc");
        std::fs::write(&exe, b"old").unwrap();
        replace(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!dir.join(".pvnc.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Made with the same `openssl pkeyutl -sign -rawin` call as the release workflow.
    #[test]
    fn accepts_signatures_from_openssl() {
        let key: [u8; 32] = hex("b40139ff32a172dd2ce0ec755003fd75b6735af5a8d3a5936ac79bb451eb08eb")
            .try_into()
            .unwrap();
        let sig = hex(
            "09ee339a933df38b2b1adc083558866ab937c9b227c94f4f2e1d946914f60b45\
             be6b7a002985670b133ddcee11b406f27fabb13c2cffccca5a82ab9a41eebe02",
        );
        verify(&key, "v0.2.0", "pvnc-linux-x64", b"program", &sig).unwrap();
        assert!(verify(&key, "v0.2.0", "pvnc-linux-x64", b"programm", &sig).is_err());
    }

    /// Needs the network: `cargo test -p pvnc-update -- --ignored`.
    #[test]
    #[ignore]
    fn downloads_over_https() {
        let f = fetch("https://github.com/Seppel4201/pvnc/raw/main/LICENSE").unwrap();
        assert!(String::from_utf8_lossy(&f).contains("GNU GENERAL PUBLIC LICENSE"));
    }

    #[test]
    fn signed_text_matches_the_release_workflow() {
        // Same text as `printf 'pvnc-release-v1\n%s\n%s\n%s\n' "$tag" "$asset" "$sha"`.
        assert_eq!(
            signed_text("v1.0.0", "a", b"abc"),
            "pvnc-release-v1\nv1.0.0\na\nba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n"
        );
    }
}
