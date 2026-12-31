//! Resolve approved pools through a local dinerod snapshot. Remote records
//! supply a numeric socket only. Approval and the Noise key stay local.
use serde::Deserialize;
use std::fs;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const CLOCK_ALLOWANCE: u64 = 600;
const DESKTOP_POOL_NODE: &str = "9686ce1d16fca5509207ada82f67aff381d05b0a";
const DESKTOP_POOL_SOCKET: &str = "173.249.200.59:4444";
const DESKTOP_POOL_FEE_BPS: u16 = 1_000;

#[derive(Clone, Debug, Default, clap::Args)]
pub struct DiscoveryArgs {
    /// Private p2p-services-v1.json from your own mainnet daemon. Only approved operators are eligible.
    #[arg(long,requires_all=["pool_node","server_pubkey","max_pool_fee_bps"],conflicts_with_all=["pool","backup_pool"])]
    pub service_directory: Option<PathBuf>,
    /// Approved 40-character pool operator node ID. Also supply its --server-pubkey.
    #[arg(long, requires = "service_directory")]
    pub pool_node: Option<String>,
    /// Highest declared primary pool fee in basis points (100 = 1%).
    #[arg(long,requires="service_directory",value_parser=clap::value_parser!(u16).range(0..=10000))]
    pub max_pool_fee_bps: Option<u16>,
    /// Independent approved operator. Also supply --backup-server-pubkey.
    #[arg(long,requires_all=["service_directory","backup_server_pubkey"])]
    pub backup_pool_node: Option<String>,
    /// Optional backup fee limit. Defaults to the primary limit.
    #[arg(long,requires="backup_pool_node",value_parser=clap::value_parser!(u16).range(0..=10000))]
    pub backup_max_pool_fee_bps: Option<u16>,
}

#[derive(Debug)]
struct Approval {
    node: String,
    key: String,
    max_fee: u16,
}

impl Approval {
    fn new(node: Option<&str>, key: Option<&str>, max_fee: u16) -> Result<Self, &'static str> {
        let node = node.ok_or("missing approved pool node")?;
        let key = key.ok_or("missing explicit Noise key")?;
        for (s, length) in [(node, 40), (key, 64)] {
            if s.len() != length
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || s.bytes().all(|b| b == b'0')
            {
                return Err(
                    "use nonzero lowercase hex for the 20-byte node ID and 32-byte Noise key",
                );
            }
        }
        if max_fee > 10_000 {
            return Err("invalid pool fee cap");
        }
        Ok(Self {
            node: node.into(),
            key: key.into(),
            max_fee,
        })
    }
}
#[derive(Debug)]
pub struct Discovery {
    file: PathBuf,
    primary: Approval,
    backup: Option<Approval>,
}

#[derive(Deserialize)]
struct Directory {
    version: u8,
    network: String,
    services: Vec<Listing>,
}
#[derive(Deserialize)]
struct Listing {
    kind: String,
    node: String,
    endpoint: String,
    key: String,
    fee_bps: u16,
    issued: u64,
    expires: u64,
}

#[derive(Debug, PartialEq)]
pub struct Route {
    pub endpoint: SocketAddr,
    pub backup: bool,
    pub fee_bps: u16,
}

impl DiscoveryArgs {
    pub fn policy(
        &self,
        key: Option<&str>,
        backup_key: Option<&str>,
        has_static: bool,
    ) -> Result<Option<Discovery>, &'static str> {
        let Some(file) = &self.service_directory else {
            if self.pool_node.is_some()
                || self.max_pool_fee_bps.is_some()
                || self.backup_pool_node.is_some()
                || self.backup_max_pool_fee_bps.is_some()
            {
                return Err("discovery requires --service-directory");
            }
            return Ok(None);
        };
        if has_static {
            return Err("cannot mix discovered and static pool endpoints");
        }
        let cap = self.max_pool_fee_bps.ok_or("missing --max-pool-fee-bps")?;
        let primary = Approval::new(self.pool_node.as_deref(), key, cap)?;
        let backup = if self.backup_pool_node.is_some()
            || backup_key.is_some()
            || self.backup_max_pool_fee_bps.is_some()
        {
            let b = Approval::new(
                self.backup_pool_node.as_deref(),
                backup_key,
                self.backup_max_pool_fee_bps.unwrap_or(cap),
            )?;
            if b.node == primary.node || b.key == primary.key {
                return Err("approve distinct pool operators and Noise keys");
            }
            Some(b)
        } else {
            None
        };
        Ok(Some(Discovery {
            file: file.clone(),
            primary,
            backup,
        }))
    }
}

// Match dinerod's public service address policy. Parsing a SocketAddr
// excludes hostnames, paths, credentials and ambiguous unbracketed IPv6.
fn public_socket(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !matches!(
                    ip.octets(),
                    [0 | 224..=255, ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, _]
                        | [192, 88, 99, _]
                        | [198, 18..=19, ..]
                )
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..0x3ff0).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
        }
    }
}
const LIMIT: u64 = 128 * 1024;
impl Discovery {
    pub fn has_backup(&self) -> bool {
        self.backup.is_some()
    }
    pub fn resolve(&self, prefer_backup: bool) -> Result<Route, &'static str> {
        let meta = fs::symlink_metadata(&self.file).map_err(|_| "no local service directory")?;
        if !meta.is_file() || meta.len() > LIMIT {
            return Err("expected a bounded regular service file");
        }
        let file = fs::File::open(&self.file).map_err(|_| "cannot open local service directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = file
                .metadata()
                .map_err(|_| "cannot inspect local directory")?;
            if opened.mode() & 0o077 != 0
                || opened.dev() != meta.dev()
                || opened.ino() != meta.ino()
            {
                return Err("expected a private service file from your local daemon");
            }
        }
        let mut buf = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut buf)
            .map_err(|_| "cannot read local service directory")?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "invalid local clock")?
            .as_secs();
        self.select(&buf, now, prefer_backup)
    }

    fn select(&self, bytes: &[u8], now: u64, prefer_backup: bool) -> Result<Route, &'static str> {
        if bytes.len() > LIMIT as usize {
            return Err("service directory too large");
        }
        let data: Directory =
            serde_json::from_slice(bytes).map_err(|_| "malformed service directory")?;
        if data.version != 1 || data.network != "mainnet" || data.services.len() > 256 {
            return Err("wrong network, version or directory size");
        }
        let find = |id: &Approval, backup| -> Option<Route> {
            let mut rows = data
                .services
                .iter()
                .filter(|s| s.kind == "pool" && s.node == id.node);
            let Some(s) = rows.next() else {
                // The desktop preset is another route to the same approved operator.
                // A current entry always controls the key, fee and endpoint checks.
                if id.node != DESKTOP_POOL_NODE
                    || id.key != crate::config::DEFAULT_POOL_PUBKEY
                    || id.max_fee < DESKTOP_POOL_FEE_BPS
                {
                    return None;
                }
                return Some(Route {
                    endpoint: DESKTOP_POOL_SOCKET.parse().ok()?,
                    backup,
                    fee_bps: DESKTOP_POOL_FEE_BPS,
                });
            };
            if rows.next().is_some()
                || s.key != id.key
                || s.fee_bps > id.max_fee
                || s.issued > now.saturating_add(CLOCK_ALLOWANCE)
                || s.expires <= now
                || s.issued.checked_add(900) != Some(s.expires)
                || s.endpoint.contains('%')
            {
                return None;
            }
            let endpoint = s.endpoint.parse().ok()?;
            public_socket(endpoint).then_some(Route {
                endpoint,
                backup,
                fee_bps: s.fee_bps,
            })
        };
        let a = find(&self.primary, false);
        let b = self.backup.as_ref().and_then(|id| find(id, true));
        if matches!((&a,&b),(Some(a),Some(b)) if a.endpoint==b.endpoint) {
            return Err("approved pools advertise the same socket");
        }
        (if prefer_backup { b.or(a) } else { a.or(b) })
            .ok_or("no current approved pool within the fee limit")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn args() -> DiscoveryArgs {
        DiscoveryArgs {
            service_directory: Some("local.json".into()),
            pool_node: Some("1".repeat(40)),
            backup_pool_node: Some("2".repeat(40)),
            max_pool_fee_bps: Some(100),
            backup_max_pool_fee_bps: Some(200),
        }
    }
    fn approved() -> Discovery {
        args()
            .policy(Some(&"a".repeat(64)), Some(&"b".repeat(64)), false)
            .unwrap()
            .unwrap()
    }
    fn entry(backup: bool, now: u64) -> Value {
        let (node, key, endpoint, fee) = if backup {
            ("2", "b", "[2606:4700::1]:4444", 200)
        } else {
            ("1", "a", "8.8.4.4:4444", 100)
        };
        json!({"kind":"pool","node":node.repeat(40),"key":key.repeat(64),"endpoint":endpoint,"fee_bps":fee,"issued":now,"expires":now+900})
    }
    fn snapshot(rows: &[Value]) -> Vec<u8> {
        serde_json::to_vec(&json!({"version":1,"network":"mainnet","services":rows})).unwrap()
    }

    #[test]
    fn independent_approvals_and_no_inherited_defaults() {
        let mut config = args();
        let key = "a".repeat(64);
        let second = "b".repeat(64);
        assert!(config.policy(None, Some(&second), false).is_err());
        assert!(config.policy(Some(&key), None, false).is_err());
        assert!(config.policy(Some(&key), Some(&key), false).is_err());
        assert!(config.policy(Some(&key), Some(&second), true).is_err());
        config.backup_pool_node = config.pool_node.clone();
        assert!(config.policy(Some(&key), Some(&second), false).is_err());
        config.backup_pool_node = None;
        config.backup_max_pool_fee_bps = None;
        assert!(!config
            .policy(Some(&key), None, false)
            .unwrap()
            .unwrap()
            .has_backup());
        for k in [
            "0".repeat(64),
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            assert!(config.policy(Some(&k), None, false).is_err());
        }
    }

    #[test]
    fn no_node_or_key_swap_replay_or_mixed_network() {
        let d = approved();
        let a = entry(false, 1000);
        for (field, value) in [
            ("kind", json!("tower")),
            ("node", json!("2".repeat(40))),
            ("key", json!("b".repeat(64))),
            ("fee_bps", json!(101)),
            ("expires", json!(1901)),
            ("expires", json!(1800)),
        ] {
            let mut changed = a.clone();
            changed[field] = value;
            assert!(
                d.select(&snapshot(&[changed]), 1000, false).is_err(),
                "{field}"
            );
        }
        for (field, value) in [("version", json!(2)), ("network", json!("test"))] {
            let mut v: Value = serde_json::from_slice(&snapshot(std::slice::from_ref(&a))).unwrap();
            v[field] = value;
            assert!(d
                .select(&serde_json::to_vec(&v).unwrap(), 1000, false)
                .is_err());
        }
        assert!(d
            .select(&snapshot(&[a.clone(), a.clone()]), 1000, false)
            .is_err());
        let single = snapshot(&[a]);
        assert!(d.select(&single, 400, false).is_ok());
        assert!(d.select(&single, 399, false).is_err());
        assert!(d.select(&single, 1900, false).is_err());
        assert!(d.select(&[0u8; 131073], 1000, false).is_err());
        assert!(d.select(b"{}", 1000, false).is_err());
    }

    #[test]
    fn desktop_route_follows_the_selected_operator_and_fee() {
        let mut d = approved();
        let empty = snapshot(&[]);
        let preset = |fee| {
            Approval::new(
                Some(DESKTOP_POOL_NODE),
                Some(crate::config::DEFAULT_POOL_PUBKEY),
                fee,
            )
            .unwrap()
        };
        d.primary = preset(DESKTOP_POOL_FEE_BPS);
        let route = d.select(&empty, 1000, false).unwrap();
        assert_eq!(route.endpoint.to_string(), DESKTOP_POOL_SOCKET);
        assert!(!route.backup);
        assert_eq!(route.fee_bps, DESKTOP_POOL_FEE_BPS);
        let mut current = entry(false, 1000);
        current["node"] = json!(DESKTOP_POOL_NODE);
        current["key"] = json!(crate::config::DEFAULT_POOL_PUBKEY);
        assert_eq!(
            d.select(&snapshot(&[current.clone()]), 1000, false)
                .unwrap()
                .endpoint
                .to_string(),
            "8.8.4.4:4444"
        );
        current["fee_bps"] = json!(DESKTOP_POOL_FEE_BPS + 1);
        assert!(d.select(&snapshot(&[current]), 1000, false).is_err());
        d.primary = preset(DESKTOP_POOL_FEE_BPS - 1);
        assert!(d.select(&empty, 1000, false).is_err());
        d.primary = preset(DESKTOP_POOL_FEE_BPS);
        d.primary.node = "a".repeat(40);
        assert!(d.select(&empty, 1000, false).is_err());
        d.primary = preset(DESKTOP_POOL_FEE_BPS);
        d.primary.key = "b".repeat(64);
        assert!(d.select(&empty, 1000, false).is_err());
        d = approved();
        d.backup = Some(preset(DESKTOP_POOL_FEE_BPS));
        assert!(d.select(&empty, 1000, true).unwrap().backup);
    }

    #[test]
    fn only_public_numeric_sockets() {
        let d = approved();
        for address in [
            "localhost:1",
            "127.0.0.1:4444",
            "[::1]:4444",
            "[::ffff:8.8.4.4]:4444",
            "10.1.2.3:443",
            "100.64.0.1:4444",
            "169.254.1.1:4444",
            "172.31.1.1:4444",
            "239.4.4.1:4444",
            "192.0.2.1:4444",
            "[2001:db8::1]:4444",
            "[fc00::1]:4444",
            "[2606:4700::1%1]:4444",
            "8.8.8.8:0",
            "pool.example:4444",
        ] {
            let mut a = entry(false, 1000);
            a["endpoint"] = json!(address);
            assert!(d.select(&snapshot(&[a]), 1000, false).is_err(), "{address}");
        }
    }

    #[test]
    fn primary_and_backup_have_separate_limits_and_preference() {
        let d = approved();
        let mut a = entry(false, 1000);
        let mut b = entry(true, 1000);
        let both = snapshot(&[b.clone(), a.clone()]);
        assert!(!d.select(&both, 1000, false).unwrap().backup);
        assert!(d.select(&both, 1000, true).unwrap().backup);
        assert!(
            !d.select(&snapshot(std::slice::from_ref(&a)), 1000, true)
                .unwrap()
                .backup
        );
        a["fee_bps"] = json!(101);
        assert!(
            d.select(&snapshot(&[a.clone(), b.clone()]), 1000, false)
                .unwrap()
                .backup
        );
        b["fee_bps"] = json!(201);
        assert!(d.select(&snapshot(&[a, b]), 1000, false).is_err());
    }

    #[test]
    fn reconnect_rereads_private_local_snapshot_and_tracks_address_changes() {
        let mut d = approved();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        d.file = std::env::temp_dir().join(format!("dminer-{}-{now}.json", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        drop(options.open(&d.file).unwrap());
        let mut row = entry(false, now - 1);
        fs::write(&d.file, snapshot(&[row.clone()])).unwrap();
        assert_eq!(
            d.resolve(false).unwrap().endpoint.to_string(),
            "8.8.4.4:4444"
        );
        row["endpoint"] = json!("8.8.4.5:4545");
        fs::write(&d.file, snapshot(&[row])).unwrap();
        assert_eq!(
            d.resolve(false).unwrap().endpoint.to_string(),
            "8.8.4.5:4545"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&d.file, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(d.resolve(false).is_err());
        }
        fs::remove_file(&d.file).unwrap();
        assert!(d.resolve(false).is_err());
    }
}
