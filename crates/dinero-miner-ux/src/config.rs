use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// DNS name (A record → the SJ pool box). Kept as a hostname so a pool
/// migration is a DNS repoint that every installed miner follows on its
/// next reconnect — never a client re-release.
pub const DEFAULT_POOL: &str = "pool.dinerolabs.org:4444";
pub const DEFAULT_POOL_PUBKEY: &str =
    "bd234fae178f4622a3d252b7badfd20916a632d5fffe9c8a2540d842f68cdf7c";
/// Keys the default pool used before. One that somebody typed in was saved,
/// and must not lock the miner out of the pool after an update.
const RETIRED_POOL_PUBKEYS: [&str; 2] = [
    "3c879d90c9bb430493dfbf02cecbb93c3ae0d9d6c31d0757595e353fbe927417",
    "bcaa90dba639e2d57baa4c6de8c88647a82f02669cb0395f0d9a44c0e4ec2931",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FileConfig {
    pub address: Option<String>,
    pub pool: Option<String>,
    pub server_pubkey: Option<String>,
    pub reward_mode: Option<String>,
    pub threads: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    pub address: Option<String>,
    pub pool: String,
    /// `None` means unpinned (trust-on-first-use): no explicit flag, no
    /// saved config value, and the resolved pool isn't the well-known
    /// default pool (whose pubkey we ship and can safely default to).
    pub server_pubkey: Option<String>,
    pub reward_mode: String,
    pub threads: usize,
}

pub fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::env::temp_dir())
        .join("dinero-miner/config.json")
}

pub fn load(path: &std::path::Path) -> FileConfig {
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => FileConfig::default(),
    }
}

pub fn save(path: &std::path::Path, c: &FileConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(c)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

pub fn resolve(flags: &FileConfig, file: &FileConfig, cores: usize) -> Effective {
    let pool = flags
        .pool
        .as_ref()
        .or(file.pool.as_ref())
        .map(|s| s.to_string())
        .unwrap_or_else(|| DEFAULT_POOL.to_string());
    // The shipped default pubkey is only trustworthy for the well-known
    // default pool it was pinned against. A custom pool with no explicit
    // pubkey (flag or saved config) gets no pin at all — trust-on-first-
    // use — rather than silently being checked against a key that has
    // nothing to do with it.
    let server_pubkey = flags
        .server_pubkey
        .as_ref()
        .or(file.server_pubkey.as_ref().filter(|key| {
            pool != DEFAULT_POOL || !RETIRED_POOL_PUBKEYS.contains(&key.to_lowercase().as_str())
        }))
        .map(|s| s.to_string())
        .or_else(|| {
            if pool == DEFAULT_POOL {
                Some(DEFAULT_POOL_PUBKEY.to_string())
            } else {
                None
            }
        });
    Effective {
        address: flags.address.as_ref().or(file.address.as_ref()).cloned(),
        pool,
        server_pubkey,
        reward_mode: flags
            .reward_mode
            .as_ref()
            .or(file.reward_mode.as_ref())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "shared".to_string()),
        threads: flags
            .threads
            .or(file.threads)
            .unwrap_or_else(|| cores.saturating_sub(1).max(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(
        address: Option<&str>,
        pool: Option<&str>,
        mode: Option<&str>,
        threads: Option<usize>,
    ) -> FileConfig {
        FileConfig {
            address: address.map(String::from),
            pool: pool.map(String::from),
            server_pubkey: None,
            reward_mode: mode.map(String::from),
            threads,
        }
    }

    #[test]
    fn defaults_when_nothing_set() {
        let e = resolve(&FileConfig::default(), &FileConfig::default(), 8);
        // DNS name, not the raw SJ IP: a pool migration must be a DNS
        // repoint, never a client re-release.
        assert_eq!(e.pool, "pool.dinerolabs.org:4444");
        assert_eq!(e.pool, DEFAULT_POOL);
        assert_eq!(e.server_pubkey.as_deref(), Some(DEFAULT_POOL_PUBKEY));
        assert_eq!(e.reward_mode, "shared");
        assert_eq!(e.threads, 7, "cores - 1");
        assert_eq!(e.address, None);
    }

    #[test]
    fn threads_floor_is_one() {
        assert_eq!(
            resolve(&FileConfig::default(), &FileConfig::default(), 1).threads,
            1
        );
    }

    #[test]
    fn file_overrides_default() {
        let e = resolve(
            &FileConfig::default(),
            &f(Some("din1x"), Some("h:1"), Some("solo"), Some(3)),
            8,
        );
        assert_eq!(
            (
                e.address.as_deref(),
                e.pool.as_str(),
                e.reward_mode.as_str(),
                e.threads
            ),
            (Some("din1x"), "h:1", "solo", 3)
        );
    }

    #[test]
    fn default_pubkey_only_applies_to_default_pool() {
        // Non-default pool with no pubkey from flag or config: unpinned
        // (trust-on-first-use), not silently pinned to the well-known
        // default pool's key.
        let e = resolve(
            &f(None, Some("other.example:4444"), None, None),
            &FileConfig::default(),
            8,
        );
        assert_eq!(e.pool, "other.example:4444");
        assert_eq!(e.server_pubkey, None);

        // The well-known default pool still gets its known pin.
        let e2 = resolve(&FileConfig::default(), &FileConfig::default(), 8);
        assert_eq!(e2.pool, DEFAULT_POOL);
        assert_eq!(e2.server_pubkey.as_deref(), Some(DEFAULT_POOL_PUBKEY));
    }

    #[test]
    fn a_saved_key_the_pool_no_longer_uses_gives_way() {
        let saved = |pool: Option<&str>, key: &str| FileConfig {
            pool: pool.map(String::from),
            server_pubkey: Some(key.to_string()),
            ..FileConfig::default()
        };
        let none = FileConfig::default();
        for old in RETIRED_POOL_PUBKEYS {
            assert_ne!(old, DEFAULT_POOL_PUBKEY);
            for pool in [None, Some(DEFAULT_POOL)] {
                let e = resolve(&none, &saved(pool, &old.to_uppercase()), 8);
                assert_eq!(e.server_pubkey.as_deref(), Some(DEFAULT_POOL_PUBKEY));
            }
            // What is asked for now, or saved for another pool, stays.
            let e = resolve(&saved(None, old), &none, 8);
            assert_eq!(e.server_pubkey.as_deref(), Some(old));
            let e = resolve(&none, &saved(Some("other.example:4444"), old), 8);
            assert_eq!(e.server_pubkey.as_deref(), Some(old));
        }
        let own = "ab".repeat(32);
        let e = resolve(&none, &saved(None, &own), 8);
        assert_eq!(e.server_pubkey, Some(own));
    }

    #[test]
    fn flag_overrides_file() {
        let e = resolve(
            &f(Some("din1flag"), None, Some("shared"), None),
            &f(Some("din1file"), Some("h:1"), Some("solo"), Some(3)),
            8,
        );
        assert_eq!(e.address.as_deref(), Some("din1flag"));
        assert_eq!(e.pool, "h:1"); // untouched by flags → file wins
        assert_eq!(e.reward_mode, "shared"); // flag wins
        assert_eq!(e.threads, 3); // file wins
    }

    #[test]
    fn load_missing_and_corrupt_yield_default() {
        let dir = std::env::temp_dir().join(format!("dm-ux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        assert_eq!(load(&p), FileConfig::default());
        std::fs::write(&p, b"{nope").unwrap();
        assert_eq!(load(&p), FileConfig::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_then_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("dm-ux-rt-{}", std::process::id()));
        let p = dir.join("config.json");
        let c = f(Some("din1saved"), None, Some("shared"), Some(5));
        save(&p, &c).unwrap(); // save must create parent dirs
        assert_eq!(load(&p), c);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A backup is an explicit pair, never a DNS fallback or an untrusted peer hint.
pub fn backup_enabled(
    primary: &str,
    primary_key: Option<&[u8; 32]>,
    secondary: Option<&str>,
    secondary_key: Option<&[u8; 32]>,
) -> Result<bool, &'static str> {
    match (secondary, secondary_key) {
        (None, None) => Ok(false),
        (Some(endpoint), Some(key)) => {
            let first = primary_key.ok_or("a backup requires a pinned primary pool")?;
            if primary.eq_ignore_ascii_case(endpoint) || first == key {
                return Err("independent pools require distinct endpoints and Noise keys");
            }
            Ok(true)
        }
        _ => Err("provide both --backup-pool and --backup-server-pubkey"),
    }
}

#[cfg(test)]
mod failover_tests {
    use super::*;

    #[test]
    fn no_redirect_unless_two_independent_pools_are_explicitly_pinned() {
        let check = |a, b, c| backup_enabled("primary:4444", a, b, c);
        let a = [1; 32];
        let b = [2; 32];
        assert_eq!(check(None, None, None), Ok(false));
        assert!(check(None, Some("secondary:4444"), Some(&b)).is_err());
        assert!(check(Some(&a), Some("secondary:4444"), None).is_err());
        assert!(check(Some(&a), None, Some(&b)).is_err());
        assert!(check(Some(&a), Some("PRIMARY:4444"), Some(&b)).is_err());
        assert!(check(Some(&a), Some("secondary:4444"), Some(&a)).is_err());
        assert_eq!(check(Some(&a), Some("secondary:4444"), Some(&b)), Ok(true));
    }
}
