use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use parking_lot::RwLock;
use pvnc_net::{Authorizer, Identity, PeerKey, fingerprint};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub name: String,
    /// WireGuard public key, base64.
    pub public_key: String,
    pub fingerprint: String,
    /// Unix seconds.
    pub paired_at: u64,
    /// Last known address, used to reconnect when mDNS is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_addr: Option<String>,
    /// Viewer side: a host whose login was not kept; the password is asked again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub login_each_time: bool,
    /// Viewer side: the user name of the last login, offered next time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Host side: admitted for one session only; never saved.
    #[serde(skip)]
    pub temporary: bool,
}

impl TrustedDevice {
    pub fn new(name: &str, key: &PeerKey) -> Self {
        Self {
            name: name.to_owned(),
            public_key: B64.encode(key),
            fingerprint: fingerprint(key),
            paired_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            last_addr: None,
            login_each_time: false,
            user: None,
            temporary: false,
        }
    }

    pub fn key(&self) -> Option<PeerKey> {
        B64.decode(&self.public_key).ok()?.try_into().ok()
    }
}

/// Paired devices, persisted as JSON. Cheap to clone; all clones share state.
#[derive(Clone)]
pub struct TrustStore {
    path: Arc<PathBuf>,
    devices: Arc<RwLock<Vec<TrustedDevice>>>,
}

/// File of the device list in the config folder.
pub const TRUST_FILE: &str = "logins.json";
/// Devices paired with a code or confirmation number before logins existed.
const LEGACY_TRUST_FILE: &str = "trusted.json";

impl TrustStore {
    /// Open the device list in `dir`. Pairings from before logins existed are
    /// deleted: every device has to log in once with the host's account.
    pub fn open_in_dir(dir: &Path) -> Result<Self> {
        let legacy = dir.join(LEGACY_TRUST_FILE);
        match std::fs::remove_file(&legacy) {
            Ok(()) => tracing::info!("alte Kopplungen entfernt, Geräte melden sich neu an"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("remove {}", legacy.display()));
            }
        }
        Self::open(dir.join(TRUST_FILE))
    }

    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let devices = match std::fs::read(&path) {
            Ok(raw) => {
                serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(Self {
            path: Arc::new(path),
            devices: Arc::new(RwLock::new(devices)),
        })
    }

    pub fn list(&self) -> Vec<TrustedDevice> {
        self.devices.read().clone()
    }

    pub fn get(&self, key: &PeerKey) -> Option<TrustedDevice> {
        let b64 = B64.encode(key);
        self.devices
            .read()
            .iter()
            .find(|d| d.public_key == b64)
            .cloned()
    }

    pub fn find_by_name(&self, name: &str) -> Option<TrustedDevice> {
        self.devices
            .read()
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// Add or replace (same key) a device and save.
    pub fn add(&self, device: TrustedDevice) -> Result<()> {
        {
            let mut d = self.devices.write();
            d.retain(|x| x.public_key != device.public_key);
            d.push(device);
        }
        self.save()
    }

    pub fn remove(&self, key: &PeerKey) -> Result<bool> {
        let b64 = B64.encode(key);
        let removed = {
            let mut d = self.devices.write();
            let before = d.len();
            d.retain(|x| x.public_key != b64);
            before != d.len()
        };
        self.save()?;
        Ok(removed)
    }

    pub fn set_last_addr(&self, key: &PeerKey, addr: &str) -> Result<()> {
        let b64 = B64.encode(key);
        let changed = {
            let mut d = self.devices.write();
            match d.iter_mut().find(|x| x.public_key == b64) {
                Some(x) if x.last_addr.as_deref() != Some(addr) => {
                    x.last_addr = Some(addr.to_owned());
                    true
                }
                _ => false,
            }
        };
        if changed { self.save() } else { Ok(()) }
    }

    fn save(&self) -> Result<()> {
        let saved: Vec<TrustedDevice> = self
            .devices
            .read()
            .iter()
            .filter(|d| !d.temporary)
            .cloned()
            .collect();
        let json = serde_json::to_vec_pretty(&saved)?;
        write_private(&self.path, &json)
    }
}

impl Authorizer for TrustStore {
    fn is_authorized(&self, key: &PeerKey) -> bool {
        let b64 = B64.encode(key);
        self.devices.read().iter().any(|d| d.public_key == b64)
    }
}

/// Load this device's identity from `path`, creating it on first start.
pub fn load_or_create_identity(path: &Path) -> Result<Identity> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            Identity::from_base64(&s).with_context(|| format!("load identity {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = Identity::generate();
            write_private(path, id.secret_base64().as_bytes())?;
            Ok(id)
        }
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Atomic write with owner-only permissions on Unix.
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("write {}", tmp.display()))?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_pairings_are_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let key = Identity::generate().public_key();
        TrustStore::open(dir.path().join(LEGACY_TRUST_FILE))
            .unwrap()
            .add(TrustedDevice::new("Alt-PC", &key))
            .unwrap();
        let s = TrustStore::open_in_dir(dir.path()).unwrap();
        assert!(s.get(&key).is_none());
        assert!(!dir.path().join(LEGACY_TRUST_FILE).exists());
        // Logins made from now on are kept.
        s.add(TrustedDevice::new("Neu-PC", &key)).unwrap();
        assert!(
            TrustStore::open_in_dir(dir.path())
                .unwrap()
                .get(&key)
                .is_some()
        );
    }

    #[test]
    fn persist_and_authorize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.json");
        let key = Identity::generate().public_key();
        let other = Identity::generate().public_key();
        {
            let s = TrustStore::open(&path).unwrap();
            s.add(TrustedDevice::new("Büro-PC", &key)).unwrap();
        }
        let s = TrustStore::open(&path).unwrap();
        assert!(s.is_authorized(&key));
        assert!(!s.is_authorized(&other));
        assert_eq!(s.find_by_name("büro-pc").map(|d| d.key()), Some(Some(key)));
        assert!(s.remove(&key).unwrap());
        assert!(!s.is_authorized(&key));
    }

    #[test]
    fn temporary_devices_are_never_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.json");
        let key = Identity::generate().public_key();
        {
            let s = TrustStore::open(&path).unwrap();
            let mut d = TrustedDevice::new("Gast", &key);
            d.temporary = true;
            s.add(d).unwrap();
            assert!(s.is_authorized(&key), "admitted for this session");
        }
        let s = TrustStore::open(&path).unwrap();
        assert!(!s.is_authorized(&key), "gone after a restart");
    }

    #[test]
    fn identity_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.key");
        let a = load_or_create_identity(&path).unwrap();
        let b = load_or_create_identity(&path).unwrap();
        assert_eq!(a.public_key(), b.public_key());
    }
}
