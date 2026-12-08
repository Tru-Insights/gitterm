//! Shared desktop/agent phone listener configuration and address selection.
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::net::Ipv4Addr;
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
};

pub const CONFIG_FILE: &str = "phone-host.json";
pub const DEFAULT_PORT: u16 = 17778;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub port: u16,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
        }
    }
}
impl Config {
    pub fn load(root: &Path) -> Result<Self, String> {
        match std::fs::read(root.join(CONFIG_FILE)) {
            Ok(bytes) => {
                let config: Self = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("Read {CONFIG_FILE}: {e}"))?;
                if config.port == 0 {
                    return Err("Phone port must be nonzero".into());
                }
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Read {CONFIG_FILE}: {e}")),
        }
    }
    pub fn save(&self, root: &Path) -> Result<(), String> {
        std::fs::create_dir_all(root).map_err(|e| format!("Create phone config directory: {e}"))?;
        write_phone_file_atomically(
            &root.join(CONFIG_FILE),
            &serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
    }
    pub fn address(
        &self,
        addresses: impl IntoIterator<Item = IpAddr>,
    ) -> Result<SocketAddr, String> {
        if !self.enabled {
            return Err("Phone access is off".into());
        }
        let mut addresses: Vec<_> = addresses
            .into_iter()
            .filter_map(|ip| match ip {
                IpAddr::V4(ip) if ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]) => {
                    Some(ip)
                }
                _ => None,
            })
            .collect();
        addresses.sort();
        addresses.first().copied().map(|ip| SocketAddr::from((ip, self.port)))
            .ok_or_else(|| "Phone access needs a Tailscale IPv4 address (100.64.0.0/10). Connect Tailscale, then retry.".into())
    }
}

#[cfg(unix)]
fn write_phone_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no file name", path.display()))?;
    let temporary = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        crate::atomic_file::replace_file_atomically(&temporary, path)
    })();
    result.map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("cannot write {}: {error}", path.display())
    })
}

#[cfg(not(unix))]
fn write_phone_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::atomic_file::write_atomically(path, bytes)
}

/// Read assigned interface addresses; never fall back to a wildcard or LAN listener.
#[cfg(unix)]
pub fn interface_addresses() -> Result<Vec<IpAddr>, String> {
    let mut head = std::ptr::null_mut();
    // getifaddrs owns this linked list until freeifaddrs; copy only AF_INET values.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(format!(
            "Read network interfaces: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut next = head;
    let mut result = Vec::new();
    while !next.is_null() {
        let entry = unsafe { &*next };
        if !entry.ifa_addr.is_null()
            && unsafe { (*entry.ifa_addr).sa_family } as i32 == libc::AF_INET
        {
            let addr = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
            result.push(IpAddr::V4(Ipv4Addr::from(
                addr.sin_addr.s_addr.to_ne_bytes(),
            )));
        }
        next = entry.ifa_next;
    }
    unsafe { libc::freeifaddrs(head) };
    Ok(result)
}

#[cfg(not(unix))]
pub fn interface_addresses() -> Result<Vec<IpAddr>, String> {
    Err("Automatic Tailscale phone hosting requires a Unix host".into())
}
