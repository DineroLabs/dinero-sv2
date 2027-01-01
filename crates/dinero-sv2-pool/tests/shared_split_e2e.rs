//! Regtest E2E: two shared-mode miners split a found block's coinbase.
//!
//! Two `#[ignore]` tests share one scenario
//! (`run_shared_split_scenario`), differing only in how many blocks are
//! mined before the pool builds its shared block:
//!
//! - `shared_block_coinbase_pays_window_contributors` mines 25 blocks
//!   (just past Utreexo v2 activation).
//! - `shared_block_at_dnrw_mandatory_height_includes_witness_commitment`
//!   mines up to DNRW's mandatory witness-commitment height (10_670) so
//!   the shared coinbase's DNRW commitment is checked against a real
//!   daemon's mandatory-commitment gate, not just below it.
//!
//! ## What the shared scenario asserts
//!
//! 1. Two miners connect over the real SV2 wire (Noise NX handshake,
//!    `SetupConnection`, `OpenStandardMiningChannel`), then opt into
//!    shared/PPLNS mode via `MSG_SET_REWARD_MODE` with distinct
//!    34-byte taproot payout scripts.
//! 2. They submit accepted standard shares at different rates (miner A
//!    submits more than miner B), so their PPLNS window weights
//!    diverge.
//! 3. One of them grinds a nonce that meets the (trivial regtest)
//!    block target and submits it. The pool assembles the pool-owned
//!    shared coinbase and calls `submitblock` against a real regtest
//!    `dinerod`.
//! 4. The daemon **accepts** the block (it lands in the chain — this
//!    is the actual consensus backstop: multi-output coinbase + v2
//!    utreexo leaves + DNRF-over-all-scripts). We fetch it back via
//!    `getblock` and assert:
//!    - the coinbase pays BOTH miners' payout scripts,
//!    - the higher-weight miner (A) is paid strictly more than B,
//!    - the pool's fee output matches the configured 200 bps,
//!    - the DNRF filter commitment is present (height ≥ 1),
//!    - the sum of all coinbase output values equals the block reward.
//!
//!    The DNRW-mandatory-height test additionally asserts the coinbase
//!    contains the DNRW witness-commitment output (script prefix
//!    `6a25444e5257 01`).
//!
//! Run (both tests; the DNRW one takes several minutes — see its doc
//! comment): `DINEROD_BIN=/path/to/dinerod cargo test -p dinero-sv2-pool
//! --test shared_split_e2e -- --ignored --nocapture`
//!
//! ## Harness notes
//!
//! - `RegtestDaemon` below is ported from
//!   `tests/regression_bad_utreexo_root.rs` (spawn/cookie-wait
//!   lifecycle); kept local per this crate's testing convention of not
//!   sharing test-only helpers across integration-test binaries.
//! - The pool binary is located via Cargo's `CARGO_BIN_EXE_<name>` env
//!   var, which Cargo sets automatically for integration tests in a
//!   crate that also builds a `[[bin]]` — no manual path guessing.
//! - Share difficulty is set to the loosest possible
//!   (`--share-leading-bits 0`, vardiff disabled) so **every** hash is
//!   an accepted share; miner A/B are differentiated purely by *share
//!   count*, not by per-share difficulty weight. Whether a given nonce
//!   also happens to be a block-target hit is checked locally so the
//!   accumulation phase can skip those (regtest's block target has a
//!   ~50% per-nonce hit rate, so without this filter almost every
//!   share would also be a premature block).
//! - The PPLNS split is baked into the shared coinbase only at
//!   template-*refresh* time (the pool's producer loop), not at
//!   share-submit time. After accumulating shares, this test actively
//!   waits for a fresh `NewMiningJob` (detected via a changed
//!   `merkle_root`) before grinding for the block, so the winning
//!   block's coinbase actually reflects the accumulated weights.
//! - This test discovered (and this crate now fixes) a real
//!   consensus-mismatch bug: `shared_template.rs` and two call sites
//!   in `main.rs` hardcoded `UTREEXO_MATURITY_LEAF_HEIGHT_MAINNET`
//!   (60_000) with no way to point at regtest's real activation height
//!   (20, confirmed against
//!   `dinero-v8/include/consensus/utreexo_maturity_leaf_activation.h`).
//!   A new `--utreexo-maturity-leaf-height` pool flag (default 60_000,
//!   mainnet-identical) makes this test — and any non-mainnet
//!   deployment — possible. See the task-7 report for detail.

use anyhow::{bail, ensure, Context, Result};
use dinero_sv2_codec::{
    decode_new_template, decode_open_standard_mining_channel_success,
    decode_setup_connection_success, decode_submit_shares_error,
    encode_open_standard_mining_channel, encode_setup_connection, encode_submit_shares,
    sv2::encode_set_reward_mode,
};
use dinero_sv2_common::{
    HeaderAssembly, NewTemplateDinero, OpenStandardMiningChannel, SetRewardMode, SetupConnection,
    SubmitSharesDinero, PROTOCOL_MINING, PROTOCOL_VERSION,
};
use dinero_sv2_jd::witness_commitment::WITNESS_COMMITMENT_MANDATORY_HEIGHT;
use dinero_sv2_pool::{
    mapper,
    rpc::{Auth, RpcClient},
    target::{compact_to_target, hash_meets_target},
};
use dinero_sv2_transport::{
    NoiseSession, MSG_NEW_MINING_JOB, MSG_OPEN_STANDARD_MINING_CHANNEL,
    MSG_OPEN_STANDARD_MINING_CHANNEL_ERROR, MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
    MSG_SETUP_CONNECTION, MSG_SETUP_CONNECTION_ERROR, MSG_SETUP_CONNECTION_SUCCESS,
    MSG_SET_REWARD_MODE, MSG_SUBMIT_SHARES_ERROR, MSG_SUBMIT_SHARES_STANDARD,
    MSG_SUBMIT_SHARES_SUCCESS, MSG_WINDOW_STATUS,
};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

// ---------------------------------------------------------------------------
// Regtest dinerod lifecycle (ported from regression_bad_utreexo_root.rs;
// distinct port so the two `--ignored` integration-test binaries can run
// concurrently without colliding).
// ---------------------------------------------------------------------------

struct RegtestDaemon {
    orchard: bool,
    child: Child,
    _datadir: PathBuf,
    rpc_url: String,
    cookie_path: PathBuf,
}

impl RegtestDaemon {
    /// `port` distinguishes concurrently-running `--ignored` tests in
    /// this file (and the datadir path folds in the port too) so two
    /// scenarios can run in the same `cargo test -- --ignored` process
    /// without colliding on a bind address or on-disk state.
    fn spawn(port: u16) -> Result<Self> {
        Self::spawn_at_dnrs(port, 26)
    }

    fn spawn_at_dnrs(port: u16, dnrs_height: u32) -> Result<Self> {
        Self::spawn_with_args(port, dnrs_height, &[])
    }

    fn spawn_with_args(port: u16, dnrs_height: u32, extra: &[String]) -> Result<Self> {
        Self::spawn_fixture(port, dnrs_height, extra, None)
    }

    fn spawn_fixture(
        port: u16,
        dnrs_height: u32,
        extra: &[String],
        seed: Option<&Path>,
    ) -> Result<Self> {
        Self::spawn_profile(port, dnrs_height, extra, seed, false)
    }
    fn spawn_orchard(port: u16) -> Result<Self> {
        Self::spawn_profile(port, 26, &[], None, true)
    }
    fn spawn_profile(
        port: u16,
        dnrs_height: u32,
        extra: &[String],
        seed: Option<&Path>,
        orchard: bool,
    ) -> Result<Self> {
        let binary = if orchard {
            std::env::var("DINERO_ORCHARD_DAEMON_BIN")
                .context("set DINERO_ORCHARD_DAEMON_BIN to the Core coupled-cycle fixture")?
        } else {
            std::env::var("DINEROD_BIN").unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_default();
                format!("{home}/src/dinero/build/dinerod")
            })
        };
        if !Path::new(&binary).is_file() {
            bail!("dinerod binary not found at {binary}; set DINEROD_BIN");
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let datadir = PathBuf::from(format!(
            "/tmp/dinero-sv2-shared-split-e2e-{port}-{}-{nanos}",
            std::process::id()
        ));
        let datadir = if orchard {
            std::fs::create_dir_all(&datadir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&datadir, std::fs::Permissions::from_mode(0o700))?;
            }
            datadir.join("original")
        } else {
            datadir
        };
        if datadir.exists() {
            std::fs::remove_dir_all(&datadir).ok();
        }
        std::fs::create_dir_all(&datadir).context("mkdir datadir")?;
        if let Some(seed) = seed {
            // Optional developer acceleration: copy an explicitly supplied,
            // stopped disposable fixture. Never open/mutate the source DB.
            copy_fixture(seed, &datadir)?;
        }

        let rpc_url = format!("http://127.0.0.1:{port}");

        let mut command = Command::new(&binary);
        if orchard {
            command
                .env("DINERO_TEST_AUTOMATIC_STORAGE_UPGRADE", "1")
                .arg("--lightning.oracles.enable=0")
                .arg("--p2p.offline=1");
        } else {
            command.arg(format!("--consensus-state-commitment-height={dnrs_height}"));
        }
        let child = command
            .arg("--regtest")
            .arg(format!("--wallet-socket-port={}", port + 10))
            .arg(format!("--datadir={}", datadir.display()))
            .arg("--rpc")
            .arg(format!("--rpcport={port}"))
            .arg("--rpcbind=127.0.0.1")
            .arg("--listen=0")
            .arg("--connect=127.0.0.1:1")
            .args(extra)
            .stdin(if orchard {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            // Keep startup logs outside every fresh guarded datadir.
            .stdout(std::fs::File::create(datadir.with_extension("stdout.log"))?)
            .stderr(std::fs::File::create(datadir.with_extension("stderr.log"))?)
            .spawn()
            .context("spawning dinerod")?;

        let cookie_path = datadir.join(".cookie");
        Ok(Self {
            orchard,
            child,
            _datadir: datadir,
            rpc_url,
            cookie_path,
        })
    }

    async fn wait_for_rpc(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last_error = "cookie not available".to_owned();
        while Instant::now() < deadline {
            if self.orchard
                && !std::fs::read_to_string(self._datadir.with_extension("stdout.log"))
                    .unwrap_or_default()
                    .contains("READY Orchard wallet cycle JSON-RPC daemon")
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            // The cookie is written before the HTTP listener starts. Wait for
            // an actual RPC response so a fast test cannot race daemon startup.
            if self.cookie_path.exists() {
                match RpcClient::with_timeout(
                    self.rpc_url.clone(),
                    Auth::Cookie(self.cookie_path.display().to_string()),
                    Duration::from_secs(1),
                ) {
                    Ok(rpc) => match rpc.call_raw("getblockcount", serde_json::json!([])).await {
                        Ok(value) if value.as_u64().is_some() => return Ok(()),
                        Ok(value) => {
                            last_error = format!("unexpected block count response: {value}")
                        }
                        Err(error) => last_error = format!("{error:#}"),
                    },
                    Err(error) => last_error = format!("{error:#}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        bail!(
            "timed out waiting for daemon RPC at {}: {last_error}",
            self.rpc_url
        )
    }
}

fn copy_fixture(source: &Path, destination: &Path) -> Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".cookie" | "dinerod.lock" | "stdout.log" | "stderr.log")
        ) {
            continue;
        }
        let target = destination.join(&name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            std::fs::create_dir_all(&target)?;
            copy_fixture(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

impl Drop for RegtestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Pool process lifecycle
// ---------------------------------------------------------------------------

struct PoolProcess {
    child: Child,
    bind: SocketAddr,
    stderr_log: PathBuf,
}

impl PoolProcess {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        bind: SocketAddr,
        rpc_url: &str,
        cookie_path: &Path,
        payout_address: &str,
        journal_path: &Path,
        key_path: &Path,
        stderr_log: PathBuf,
    ) -> Result<Self> {
        Self::spawn_paced(
            bind,
            rpc_url,
            cookie_path,
            payout_address,
            journal_path,
            key_path,
            stderr_log,
            1,
            2,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_paced(
        bind: SocketAddr,
        rpc_url: &str,
        cookie_path: &Path,
        payout_address: &str,
        journal_path: &Path,
        key_path: &Path,
        stderr_log: PathBuf,
        poll_secs: u64,
        refresh_same_tip_secs: u64,
    ) -> Result<Self> {
        // Candidate qualification supplies the already-packaged executable.
        // Cargo's binary remains the default for source-level process tests.
        let binary = std::env::var("DINEROPOOL_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_dinero-sv2-pool").to_owned());
        anyhow::ensure!(
            Path::new(&binary).is_file(),
            "pool binary not found: {binary}"
        );
        eprintln!("pool process executable: {binary}");
        let stderr_file = std::fs::File::create(&stderr_log).context("creating pool stderr log")?;

        let child = Command::new(binary)
            .env("RUST_LOG", "dinero_sv2_pool=info")
            .arg("--ops-bind=")
            .arg("--bind")
            .arg(bind.to_string())
            .arg("--rpc-url")
            .arg(rpc_url)
            .arg("--cookie")
            .arg(cookie_path.display().to_string())
            .arg("--payout-address")
            .arg(payout_address)
            .arg("--state-commitment-height")
            .arg("1")
            .arg("--poll-secs")
            .arg(poll_secs.to_string())
            .arg("--refresh-same-tip-secs")
            .arg(refresh_same_tip_secs.to_string())
            .arg("--vardiff-target-seconds")
            .arg("0")
            .arg("--share-leading-bits")
            .arg("0")
            .arg("--shared-fee-bps")
            .arg("200")
            .arg("--pplns-journal")
            .arg(journal_path.display().to_string())
            .arg("--tp-key")
            .arg(key_path.display().to_string())
            // The daemon under test (dinero-v8) activates the Utreexo
            // maturity-leaf v2 fork at height 20 on regtest (see
            // UTREEXO_MATURITY_LEAF_HEIGHT_REGTEST in
            // include/consensus/utreexo_maturity_leaf_activation.h),
            // NOT mainnet's 60_000. Without this flag every
            // pool-recomputed utreexo_root past height 20 mismatches
            // the daemon's and submitblock rejects with
            // bad-utreexo-root.
            .arg("--utreexo-maturity-leaf-height")
            .arg("20")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .context("spawning dinero-sv2-pool")?;

        Ok(Self {
            child,
            bind,
            stderr_log,
        })
    }

    async fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            // The spawned pool logs this after binding its listener. A separate
            // probe can reach an unrelated socket and leaves an empty handshake.
            if let Some(status) = self.child.try_wait()? {
                bail!(
                    "pool on {} exited during startup ({status}); stderr tail:\n{}",
                    self.bind,
                    self.tail_log()
                );
            }
            if std::fs::read_to_string(&self.stderr_log)
                .is_ok_and(|log| log.contains("dinero-sv2-pool listening"))
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!(
                    "pool never started listening on {}; stderr tail:\n{}",
                    self.bind,
                    self.tail_log()
                );
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Last ~4000 bytes of the pool's stderr log — used to surface the
    /// real rejection reason (`dinerod rejected our block`) when an assertion fails downstream instead of a bare
    /// timeout.
    fn tail_log(&self) -> String {
        match std::fs::read_to_string(&self.stderr_log) {
            Ok(s) => {
                let start = s.len().saturating_sub(4000);
                String::from_utf8_lossy(&s.as_bytes()[start..]).into_owned()
            }
            Err(e) => format!("<could not read pool log: {e}>"),
        }
    }
}

#[tokio::test]
async fn pool_readiness_belongs_to_the_started_process() -> Result<()> {
    let other = std::net::TcpListener::bind("127.0.0.1:0")?;
    let dir = tempfile::tempdir()?;
    let mut pool = PoolProcess {
        child: Command::new(env!("CARGO_BIN_EXE_dinero-sv2-pool"))
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
        bind: other.local_addr()?,
        stderr_log: dir.path().join("pool.log"),
    };
    pool.child.wait()?;
    assert!(pool.wait_ready().await.is_err());
    Ok(())
}

impl Drop for PoolProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Minimal SV2 miner client: enough of the wire protocol to open a
// shared-mode channel, grind headers locally, and submit shares.
// ---------------------------------------------------------------------------

struct MinerConn {
    session: NoiseSession<TcpStream>,
    channel_id: u32,
    wire: NewTemplateDinero,
    seq: u32,
}

impl MinerConn {
    async fn connect(
        pool_addr: SocketAddr,
        payout_script: Vec<u8>,
        request_id: u32,
    ) -> Result<Self> {
        Self::connect_within(
            pool_addr,
            payout_script,
            request_id,
            Duration::from_secs(15),
        )
        .await
    }

    async fn connect_within(
        pool_addr: SocketAddr,
        payout_script: Vec<u8>,
        request_id: u32,
        first_job_within: Duration,
    ) -> Result<Self> {
        let tcp = TcpStream::connect(pool_addr)
            .await
            .context("connect to pool")?;
        let mut session = NoiseSession::initiate_nx(tcp, None)
            .await
            .context("noise handshake")?;

        // ---- SetupConnection ----
        let setup = SetupConnection {
            protocol: PROTOCOL_MINING,
            min_version: PROTOCOL_VERSION,
            max_version: PROTOCOL_VERSION,
            flags: 0,
            user_agent: b"shared-split-e2e".to_vec(),
        };
        session
            .write_frame(MSG_SETUP_CONNECTION, &encode_setup_connection(&setup)?)
            .await?;
        let f = session
            .read_frame()
            .await?
            .context("EOF after SetupConnection")?;
        match f.msg_type {
            MSG_SETUP_CONNECTION_SUCCESS => {
                decode_setup_connection_success(&f.payload)?;
            }
            MSG_SETUP_CONNECTION_ERROR => {
                bail!(
                    "SetupConnection.Error: {}",
                    String::from_utf8_lossy(&f.payload)
                )
            }
            other => bail!("unexpected reply to SetupConnection: 0x{other:02x}"),
        }

        // ---- OpenStandardMiningChannel ----
        let open = OpenStandardMiningChannel {
            request_id,
            user_identity: format!("shared-split-e2e-{request_id}").into_bytes(),
            nominal_hash_rate_bits: f32::to_bits(1_000_000.0),
            max_target: [0xFFu8; 32],
        };
        session
            .write_frame(
                MSG_OPEN_STANDARD_MINING_CHANNEL,
                &encode_open_standard_mining_channel(&open)?,
            )
            .await?;
        let f = session
            .read_frame()
            .await?
            .context("EOF after OpenStandardMiningChannel")?;
        let channel_id = match f.msg_type {
            MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS => {
                decode_open_standard_mining_channel_success(&f.payload)?.channel_id
            }
            MSG_OPEN_STANDARD_MINING_CHANNEL_ERROR => bail!(
                "OpenStandardMiningChannel.Error: {}",
                String::from_utf8_lossy(&f.payload)
            ),
            other => bail!("unexpected reply to OpenStandardMiningChannel: 0x{other:02x}"),
        };

        // ---- SetRewardMode (shared) ----
        let srm = SetRewardMode {
            channel_id,
            mode: 1,
            payout_script,
        };
        session
            .write_frame(MSG_SET_REWARD_MODE, &encode_set_reward_mode(&srm)?)
            .await?;

        let mut conn = MinerConn {
            session,
            channel_id,
            wire: NewTemplateDinero {
                template_id: 0,
                future_template: false,
                version: 0,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                utreexo_root: [0u8; 32],
                timestamp: 0,
                difficulty: 0,
                coinbase_outputs_commitment: [0u8; 32],
            },
            seq: 0,
        };
        // `serve_miner` always pushes an initial SOLO job unconditionally
        // right after channel-open (documented pre-Task-6 behaviour,
        // independent of the SetRewardMode we just sent) — so the FIRST
        // `NewMiningJob` frame on this connection is the solo one, with a
        // completely different merkle_root/utreexo_root than the shared
        // template. Waiting for that first NewMiningJob (and only that)
        // would leave `self.wire` pointed at the wrong header — hashes
        // computed against it are uncorrelated with what the pool
        // actually validates shared shares against.
        //
        // `push_shared_job` always sends `SetNewPrevHash` → `NewMiningJob`
        // → `MSG_WINDOW_STATUS`, in that order, and only in shared mode.
        // Waiting for `MSG_WINDOW_STATUS` instead guarantees the most
        // recent `NewMiningJob` we've folded into `self.wire` by the time
        // it arrives is the real shared one.
        conn.wait_for_frame(MSG_WINDOW_STATUS, first_job_within)
            .await
            .context("waiting for first shared job (WindowStatus)")?;
        Ok(conn)
    }

    /// Read frames until one of type `want` arrives, updating `self.wire`
    /// on every `NewMiningJob` seen along the way (including the one
    /// returned, if it matches). Frames of other types are drained and
    /// discarded.
    async fn wait_for_frame(&mut self, want: u8, overall_timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + overall_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "timed out waiting for frame type 0x{want:02x} on channel {}",
                    self.channel_id
                );
            }
            let outer = tokio::time::timeout(remaining, self.session.read_frame()).await;
            let frame = match outer {
                Ok(inner) => {
                    inner?.ok_or_else(|| anyhow::anyhow!("pool closed connection (EOF)"))?
                }
                Err(_) => bail!(
                    "timed out waiting for frame type 0x{want:02x} on channel {}",
                    self.channel_id
                ),
            };
            if frame.msg_type == MSG_NEW_MINING_JOB {
                self.wire = decode_new_template(&frame.payload)?;
            }
            if frame.msg_type == want {
                return Ok(());
            }
        }
    }

    /// Submit one share and drain frames until we see the matching
    /// success/error ack (any `NewMiningJob`/`WindowStatus`/etc. pushed
    /// in between is drained and, for `NewMiningJob`, folded into
    /// `self.wire`).
    async fn submit_and_ack(
        &mut self,
        share: &SubmitSharesDinero,
        overall_timeout: Duration,
    ) -> Result<()> {
        self.seq += 1;
        let mut s = share.clone();
        s.sequence_number = self.seq;
        let payload = encode_submit_shares(&s);
        self.session
            .write_frame(MSG_SUBMIT_SHARES_STANDARD, &payload)
            .await?;

        let deadline = Instant::now() + overall_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "timed out waiting for share ack on channel {}",
                    self.channel_id
                );
            }
            let outer = tokio::time::timeout(remaining, self.session.read_frame()).await;
            let frame = match outer {
                Ok(inner) => {
                    inner?.ok_or_else(|| anyhow::anyhow!("pool closed connection (EOF)"))?
                }
                Err(_) => bail!(
                    "timed out waiting for share ack on channel {}",
                    self.channel_id
                ),
            };
            if frame.msg_type == MSG_NEW_MINING_JOB {
                self.wire = decode_new_template(&frame.payload)?;
            }
            match frame.msg_type {
                MSG_SUBMIT_SHARES_SUCCESS => return Ok(()),
                MSG_SUBMIT_SHARES_ERROR => {
                    let e = decode_submit_shares_error(&frame.payload)?;
                    bail!("share rejected: {}", String::from_utf8_lossy(&e.error_code));
                }
                _ => {}
            }
        }
    }

    /// Submit exactly `count` accepted-but-not-block-worthy shares
    /// against whatever wire template is currently known. Share target
    /// is the pool-wide loosest possible (every hash is accepted — see
    /// `--share-leading-bits 0`), so the only filtering needed here is
    /// against the block target, to avoid accidentally submitting a
    /// premature block during weight accumulation.
    async fn accumulate_shares(&mut self, count: usize) -> Result<()> {
        let mut submitted = 0usize;
        let mut nonce: u32 = 0;
        while submitted < count {
            let block_target = compact_to_target(self.wire.difficulty);
            let share = SubmitSharesDinero {
                channel_id: self.channel_id,
                sequence_number: 0,
                job_id: self.wire.template_id as u32,
                nonce,
                timestamp: self.wire.timestamp,
                version: self.wire.version,
            };
            let hash = HeaderAssembly::hash(&self.wire, &share);
            if !hash_meets_target(&hash, &block_target) {
                self.submit_and_ack(&share, Duration::from_secs(10)).await?;
                submitted += 1;
            }
            nonce = nonce.wrapping_add(1);
            if nonce == 0 {
                bail!(
                    "nonce space exhausted accumulating shares (channel {})",
                    self.channel_id
                );
            }
        }
        Ok(())
    }

    /// Block until a `NewMiningJob` with a different `merkle_root` than
    /// `old_merkle_root` is observed — proof the pool's periodic
    /// template refresh has baked the just-accumulated PPLNS weights
    /// into a fresh shared coinbase (the split only happens at
    /// refresh time, not at share-submit time).
    async fn wait_for_refreshed_job(
        &mut self,
        old_merkle_root: [u8; 32],
        overall_timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + overall_timeout;
        while self.wire.merkle_root == old_merkle_root {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "no refreshed shared job (changed merkle_root) within {:?} on channel {}",
                    overall_timeout,
                    self.channel_id
                );
            }
            let slice = remaining.min(Duration::from_secs(1));
            match tokio::time::timeout(slice, self.session.read_frame()).await {
                Ok(inner) => {
                    let frame =
                        inner?.ok_or_else(|| anyhow::anyhow!("pool closed connection (EOF)"))?;
                    if frame.msg_type == MSG_NEW_MINING_JOB {
                        self.wire = decode_new_template(&frame.payload)?;
                    }
                }
                Err(_) => continue,
            }
        }
        Ok(())
    }

    /// Grind nonces against the *current* `self.wire` until one meets
    /// the block target, then submit it.
    async fn find_and_submit_block(&mut self) -> Result<()> {
        let mut nonce: u32 = 0;
        loop {
            let block_target = compact_to_target(self.wire.difficulty);
            let share = SubmitSharesDinero {
                channel_id: self.channel_id,
                sequence_number: 0,
                job_id: self.wire.template_id as u32,
                nonce,
                timestamp: self.wire.timestamp,
                version: self.wire.version,
            };
            let hash = HeaderAssembly::hash(&self.wire, &share);
            if hash_meets_target(&hash, &block_target) {
                self.submit_and_ack(&share, Duration::from_secs(10)).await?;
                return Ok(());
            }
            nonce = nonce.wrapping_add(1);
            if nonce == 0 {
                bail!("nonce space exhausted searching for a block-target hash");
            }
        }
    }
}

/// 34-byte P2TR-shaped scriptPubKey (OP_1 OP_PUSHBYTES_32 <32 bytes>)
/// filled with `fill` — matches the pool's `SetRewardMode` shape check
/// (`len == 34 && [0] == 0x51 && [1] == 0x20`); doesn't need to be a
/// real, spendable taproot output for this test.
fn payout_script(fill: u8) -> Vec<u8> {
    let mut s = vec![0x51, 0x20];
    s.extend(std::iter::repeat(fill).take(32));
    s
}

/// Read a Bitcoin CompactSize varint at `off`. Returns `(value, bytes_consumed)`.
fn read_compact_size(buf: &[u8], off: usize) -> Result<(u64, usize)> {
    if off >= buf.len() {
        bail!("compactsize out of range: off={off} len={}", buf.len());
    }
    let first = buf[off];
    if first < 0xFD {
        Ok((first as u64, 1))
    } else if first == 0xFD {
        if off + 3 > buf.len() {
            bail!("compactsize u16 truncated");
        }
        Ok((u16::from_le_bytes([buf[off + 1], buf[off + 2]]) as u64, 3))
    } else if first == 0xFE {
        if off + 5 > buf.len() {
            bail!("compactsize u32 truncated");
        }
        let v = u32::from_le_bytes([buf[off + 1], buf[off + 2], buf[off + 3], buf[off + 4]]);
        Ok((v as u64, 5))
    } else {
        if off + 9 > buf.len() {
            bail!("compactsize u64 truncated");
        }
        let mut a = [0u8; 8];
        a.copy_from_slice(&buf[off + 1..off + 9]);
        Ok((u64::from_le_bytes(a), 9))
    }
}

/// Parse the first transaction of a block's raw hex (128-byte Dinero header
/// followed by a tx count varint and segwit-form coinbase) into its output list:
/// `(value_una, script_pubkey)` pairs, read directly off the consensus
/// bytes the daemon actually stored (`getblock <hash> 0`) — independent
/// of any RPC convenience/decode layer.
fn parse_block_coinbase_outputs(block_hex: &str) -> Result<Vec<(u64, Vec<u8>)>> {
    let bytes = hex::decode(block_hex).context("block hex decode")?;
    if bytes.len() < 128 {
        bail!(
            "block shorter than the 128-byte Dinero header: {} bytes",
            bytes.len()
        );
    }
    let mut cur = 128usize;
    let (tx_count, n) = read_compact_size(&bytes, cur)?;
    cur += n;
    if tx_count == 0 {
        bail!("block has no coinbase");
    }
    let tx = &bytes[cur..];

    let mut off = 4usize; // version
    let has_witness = tx.get(off) == Some(&0x00) && tx.get(off + 1) == Some(&0x01);
    if has_witness {
        off += 2;
    }
    let (in_count, n2) = read_compact_size(tx, off)?;
    off += n2;
    for _ in 0..in_count {
        off += 36; // prevout (32 txid + 4 index)
        let (ss_len, n3) = read_compact_size(tx, off)?;
        off += n3 + ss_len as usize;
        off += 4; // sequence
    }
    let (out_count, n4) = read_compact_size(tx, off)?;
    off += n4;
    let mut outputs = Vec::with_capacity(out_count as usize);
    for _ in 0..out_count {
        if off + 8 > tx.len() {
            bail!("output value overflow");
        }
        let mut val = [0u8; 8];
        val.copy_from_slice(&tx[off..off + 8]);
        let value_una = u64::from_le_bytes(val);
        off += 8;
        let (spk_len, n5) = read_compact_size(tx, off)?;
        off += n5;
        if off + spk_len as usize > tx.len() {
            bail!("output scriptPubKey overflow");
        }
        let spk = tx[off..off + spk_len as usize].to_vec();
        off += spk_len as usize;
        outputs.push((value_una, spk));
    }
    Ok(outputs)
}

// ---------------------------------------------------------------------------
// Shared scenario: spawn daemon + pool, mine `setup_blocks`, run the
// two-miner PPLNS split, submit the winning block, and hand back
// everything the caller needs to assert on. Both `#[ignore]` tests below
// share this — the only difference between "just past Utreexo v2
// activation" and "past DNRW's mandatory witness-commitment height" is
// `setup_blocks` plus a distinct daemon/pool port pair (so both can run
// concurrently in one `cargo test -- --ignored` invocation without
// colliding).
// ---------------------------------------------------------------------------

const SHARES_A: usize = 6;
const SHARES_B: usize = 2;

/// What the two `#[ignore]` tests below assert on beyond what
/// `run_shared_split_scenario` itself already checks (split ratio, fee,
/// DNRF, reward sum — all internal to the function since they don't
/// depend on `setup_blocks`).
struct SharedSplitOutcome {
    height: u64,
    outputs: Vec<(u64, Vec<u8>)>,
}

/// Mine `total_blocks` regtest blocks to `address` in batches of at most
/// 1000 per `generatetoaddress` RPC call. Returns wall time spent mining.
async fn mine_blocks(rpc: &RpcClient, address: &str, total_blocks: u32) -> Result<Duration> {
    let start = Instant::now();
    let mut remaining = total_blocks;
    while remaining > 0 {
        let batch = remaining.min(1000);
        let _ = rpc
            .call_raw("generatetoaddress", serde_json::json!([batch, address]))
            .await
            .context("generatetoaddress (setup batch)")?;
        remaining -= batch;
    }
    Ok(start.elapsed())
}

/// Run the full two-miner shared-split scenario against a freshly spawned
/// regtest `dinerod` + `dinero-sv2-pool`, mining `setup_blocks` blocks
/// before the pool ever touches the chain (so the shared block the pool
/// builds lands at height `setup_blocks + 1`). `daemon_port`/`pool_port`
/// must be disjoint from any other concurrently-running instance of this
/// scenario (see `RegtestDaemon::spawn`'s doc comment).
async fn run_shared_split_scenario(
    setup_blocks: u32,
    daemon_port: u16,
    pool_port: u16,
    label: &str,
) -> Result<SharedSplitOutcome> {
    run_shared_split_profile(setup_blocks, daemon_port, pool_port, label, false).await
}
async fn run_shared_split_profile(
    setup_blocks: u32,
    daemon_port: u16,
    pool_port: u16,
    label: &str,
    orchard: bool,
) -> Result<SharedSplitOutcome> {
    let started = Instant::now();

    let daemon = if orchard {
        RegtestDaemon::spawn_orchard(daemon_port)
    } else {
        RegtestDaemon::spawn(daemon_port)
    }
    .context("spawn regtest dinerod")?;
    daemon.wait_for_rpc().await.context("wait for RPC")?;
    let rpc = RpcClient::new(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
    )?;
    // A dedicated client with a much longer per-request timeout, used
    // only for the batched `generatetoaddress` setup-mining calls below:
    // a single 1000-block batch on a non-trivial chain regularly takes
    // 30-40s (measured), well past the 15s budget `rpc`'s default
    // timeout gives the pool's own steady-state calls.
    let mining_rpc = RpcClient::with_timeout(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
        Duration::from_secs(180),
    )?;

    // Wallet + payout address for the pool's own getblocktemplate calls.
    let create = rpc
        .call_raw(
            "wallet.createhd",
            serde_json::json!(["regtestw", "", false]),
        )
        .await
        .context("createhd")?;
    let address = create
        .get("first_address")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("createhd did not return first_address: {create}"))?
        .to_string();

    let mine_setup_elapsed = if orchard {
        let started = Instant::now();
        let core = std::env::var("DINERO_ORCHARD_CORE_SOURCE")
            .context("set DINERO_ORCHARD_CORE_SOURCE")?;
        let status = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/orchard_prefix.py"
            ))
            .arg(core)
            .arg(&daemon.cookie_path)
            .arg(&daemon.rpc_url)
            .arg(&address)
            .status()?;
        anyhow::ensure!(status.success(), "coupled historical prefix failed");
        started.elapsed()
    } else {
        mine_blocks(&mining_rpc, &address, setup_blocks)
            .await
            .context("mining setup blocks")?
    };
    eprintln!(
        "{label}: mined {setup_blocks} setup blocks in {:.1}s",
        mine_setup_elapsed.as_secs_f64()
    );

    // Snapshot the reward + the pool's fee script from a throwaway GBT
    // call before the pool starts touching the mempool/template cycle
    // itself. Since we never mine another block until our own shared
    // block lands, this template describes the identical next-block
    // reward and coinbase shape the pool will build against.
    let mut gbt = rpc
        .get_block_template(&address)
        .await
        .context("getblocktemplate (pre-pool snapshot)")?;
    if orchard {
        anyhow::ensure!(
            gbt["profile"] == "orchard-v1",
            "missing Orchard GBT contract"
        );
        let job = rpc
            .call_raw("mining.getjob", serde_json::json!({"address":address}))
            .await?;
        gbt["coinbasevalue"] = job["coinbase_value_una"].clone();
        gbt["coinbasetxn"] = serde_json::json!({"data":job["coinbase_hex"]});
    }
    let expected_reward_una = gbt
        .get("coinbasevalue")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("missing coinbasevalue in getblocktemplate"))?;
    let coinbase_hex = gbt
        .get("coinbasetxn")
        .and_then(|c| c.get("data"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing coinbasetxn.data in getblocktemplate"))?;
    let fee_script = mapper::extract_fee_script(coinbase_hex).context("extract_fee_script")?;
    let pre_pool_height = gbt
        .get("height")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("missing height in getblocktemplate"))?;

    let tmpdir = std::env::temp_dir().join(format!(
        "dinero-sv2-shared-split-e2e-pool-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&tmpdir).context("mkdir pool tempdir")?;
    let journal_path = tmpdir.join("pplns.jsonl");
    let key_path = tmpdir.join("pool.key");
    let stderr_log = tmpdir.join("pool.stderr.log");

    let pool_bind: SocketAddr = format!("127.0.0.1:{pool_port}").parse()?;
    let mut pool = PoolProcess::spawn(
        pool_bind,
        &daemon.rpc_url,
        &daemon.cookie_path,
        &address,
        &journal_path,
        &key_path,
        stderr_log.clone(),
    )
    .context("spawn dinero-sv2-pool")?;
    pool.wait_ready()
        .await
        .context("pool did not start listening")?;

    let script_a = payout_script(0xA1);
    let script_b = payout_script(0xB2);

    let mut miner_a = MinerConn::connect(pool.bind, script_a.clone(), 1)
        .await
        .with_context(|| format!("miner A connect + shared handshake: {}", pool.tail_log()))?;
    let mut miner_b = MinerConn::connect(pool.bind, script_b.clone(), 2)
        .await
        .with_context(|| format!("miner B connect + shared handshake: {}", pool.tail_log()))?;

    let pre_accumulation_merkle_root = miner_a.wire.merkle_root;

    // A contributes 3x B's share count → strictly more PPLNS weight
    // (every accepted share carries identical weight here, since both
    // channels share the same, loosest-possible target).
    miner_a
        .accumulate_shares(SHARES_A)
        .await
        .context("miner A share accumulation")?;
    miner_b
        .accumulate_shares(SHARES_B)
        .await
        .context("miner B share accumulation")?;

    // The split is only baked into the shared coinbase at the next
    // template refresh (poll-driven, --refresh-same-tip-secs 2 above).
    // Wait for proof it happened rather than guessing with a sleep.
    miner_a
        .wait_for_refreshed_job(pre_accumulation_merkle_root, Duration::from_secs(20))
        .await
        .context("waiting for PPLNS-weighted template refresh")?;

    // Grind + submit the block-worthy share. Doesn't matter which
    // connection does this — the shared coinbase split is entirely
    // window-weight-based, not "whoever finds the block".
    let pre_submit_height: u64 = rpc
        .call_raw("getblockcount", serde_json::json!([]))
        .await?
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("getblockcount: not a u64"))?;
    // `getblockcount` reports the current TIP height; `pre_pool_height`
    // (from getblocktemplate's `height` field) is the height of the NEXT
    // block to be mined — i.e. exactly `pre_submit_height + 1`.
    assert_eq!(
        pre_submit_height + 1,
        pre_pool_height,
        "unexpected chain tip drift before block submission"
    );

    miner_a
        .find_and_submit_block()
        .await
        .context("grind + submit block-target share")?;

    // Poll for the daemon to actually accept the block into the chain.
    let deadline = Instant::now() + Duration::from_secs(20);
    let block_hash = loop {
        let count: u64 = rpc
            .call_raw("getblockcount", serde_json::json!([]))
            .await?
            .as_u64()
            .unwrap_or(pre_submit_height);
        if count > pre_submit_height {
            break rpc
                .call_raw("getbestblockhash", serde_json::json!([]))
                .await?
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("getbestblockhash: not a string"))?
                .to_string();
        }
        if Instant::now() > deadline {
            bail!(
                "dinerod never accepted the shared block (chain tip stuck at {pre_submit_height}). \
                 pool stderr tail:\n{}",
                pool.tail_log()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    // ---- Fetch the block back and verify the coinbase split ----
    // `getblock <hash> 1` (the default/JSON form) always returns `tx` as
    // a plain txid-string array regardless of a verbosity argument — no
    // full-transaction-object mode. `wallet.getrawtransaction <txid>
    // true` in turn reported "Transaction not found" for our just-mined
    // coinbase (its chain-db tx-index lookup path, unrelated to this
    // crate). Sidestep both: `getblock <hash> 0` returns the RAW block
    // hex (documented in dinerod's rpc_context_getblock), which we parse
    // ourselves — the strongest possible check, since it reads exactly
    // the consensus bytes the daemon stored, independent of any RPC
    // convenience layer.
    let block_json = rpc
        .call_raw("getblock", serde_json::json!([block_hash, 1]))
        .await
        .context("getblock (json)")?;
    let height = block_json
        .get("height")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("getblock: missing height"))?;
    assert_eq!(
        height, pre_pool_height,
        "found block is not the expected next height"
    );
    let n_tx = block_json
        .get("nTx")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("getblock: missing nTx"))?;
    assert_eq!(
        n_tx, 1,
        "expected a coinbase-only shared block (Task 5/6 scope)"
    );

    let block_hex = rpc
        .call_raw("getblock", serde_json::json!([block_hash, 0]))
        .await
        .context("getblock (raw hex)")?;
    let block_hex = block_hex
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("getblock verbosity=0: not a string: {block_hex}"))?;
    let outputs = parse_block_coinbase_outputs(block_hex)
        .context("parsing coinbase outputs from raw block hex")?;

    let find_value = |script: &[u8]| -> Option<u64> {
        outputs.iter().find(|(_, s)| s == script).map(|(v, _)| *v)
    };

    let value_a = find_value(&script_a).ok_or_else(|| {
        anyhow::anyhow!(
            "coinbase does not pay miner A's script; outputs: {:?}\npool stderr tail:\n{}",
            outputs
                .iter()
                .map(|(v, s)| format!("{}:{}", hex::encode(s), v))
                .collect::<Vec<_>>(),
            pool.tail_log()
        )
    })?;
    let value_b = find_value(&script_b).ok_or_else(|| {
        anyhow::anyhow!(
            "coinbase does not pay miner B's script; outputs: {:?}\npool stderr tail:\n{}",
            outputs
                .iter()
                .map(|(v, s)| format!("{}:{}", hex::encode(s), v))
                .collect::<Vec<_>>(),
            pool.tail_log()
        )
    })?;
    assert!(
        value_a > value_b,
        "miner A contributed 3x the shares of miner B and must be paid strictly more \
         (A={value_a} una, B={value_b} una)"
    );

    // Stronger than "strictly more": A:B share counts are SHARES_A:
    // SHARES_B == 3:1, and every accepted share carries identical
    // weight here (see the module doc comment), so the split should
    // land A at ~3x B, not just "some amount more". Integer math means
    // compute_split's remainder-handling can fold a few una into the
    // fee/finder output (see its doc comment above), so allow a 1%
    // band around the ideal 3:1 ratio rather than requiring an exact
    // match.
    let expected_a = 3 * value_b;
    let tolerance = expected_a / 100;
    let diff = value_a.abs_diff(expected_a);
    assert!(
        diff <= tolerance,
        "miner A's payout should be ~3x miner B's (share ratio {SHARES_A}:{SHARES_B}); \
         A={value_a} una, B={value_b} una, expected≈{expected_a} una (±{tolerance} una / 1%)"
    );

    // Fee output: 200 bps of the block reward, plus a small (< a few
    // una) rounding remainder the split absorbs into the fee slice —
    // see split::compute_split's remainder-handling doc comment.
    let fee_value = find_value(&fee_script).ok_or_else(|| {
        anyhow::anyhow!(
            "coinbase does not pay the pool's fee script ({})",
            hex::encode(&fee_script)
        )
    })?;
    let expected_fee_una = (u128::from(expected_reward_una) * 200 / 10_000) as u64;
    assert!(
        fee_value >= expected_fee_una && fee_value <= expected_fee_una + 10,
        "fee output {fee_value} una not within [{expected_fee_una}, {}] (200 bps of {expected_reward_una})",
        expected_fee_una + 10
    );

    // DNRF filter commitment MUST be present (DNRF activates at height
    // 1 on regtest, well below our mined height). DNRW mandatory-ness is
    // height-gated (see `WITNESS_COMMITMENT_MANDATORY_HEIGHT`) — the
    // caller decides whether to assert on it based on `setup_blocks`.
    const DNRF_MAGIC: [u8; 6] = [0x6a, 0x25, 0x44, 0x4e, 0x52, 0x46];
    assert!(
        outputs.iter().any(|(_, s)| s.starts_with(&DNRF_MAGIC)),
        "coinbase is missing the DNRF filter commitment output"
    );

    // The first pooled block crosses the DNRS boundary (setup height 25).
    // Compare to the independently fetched daemon template, then require the
    // actual pool submission to have connected under daemon enforcement.
    if orchard {
        assert_eq!(
            outputs
                .iter()
                .filter(|(_, script)| script.len() == 39 && &script[2..7] == b"DNRS\x02")
                .count(),
            1
        );
    } else {
        let expected_root = dinero_sv2_pool::mapper::state_commitment_root(coinbase_hex)?;
        assert!(
            expected_root.is_some(),
            "daemon template must contain DNRS at activation"
        );
        let expected = dinero_sv2_jd::coinbase::state_commitment_output(expected_root.unwrap());
        assert_eq!(
            outputs
                .iter()
                .filter(|(_, s)| s.len() >= 6 && &s[2..6] == b"DNRS")
                .count(),
            1
        );
        assert!(outputs
            .iter()
            .any(|(v, s)| *v == 0 && *s == expected.script_pubkey));
    }

    // Every value output sums exactly to the block reward.
    let total: u64 = outputs.iter().map(|(v, _)| *v).sum();
    assert_eq!(
        total, expected_reward_una,
        "coinbase output sum != block reward"
    );

    let scenario_elapsed = started.elapsed();
    eprintln!(
        "{label}: PASS in {:.1}s (of which {:.1}s mining {setup_blocks} setup blocks) — \
         block {block_hash} height={height} A={value_a} B={value_b} fee={fee_value} \
         total={total} reward={expected_reward_una}",
        scenario_elapsed.as_secs_f64(),
        mine_setup_elapsed.as_secs_f64(),
    );

    Ok(SharedSplitOutcome { height, outputs })
}

// ---------------------------------------------------------------------------
// The tests themselves
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "spawns regtest dinerod + dinero-sv2-pool; run with --ignored"]
async fn shared_block_coinbase_pays_window_contributors() -> Result<()> {
    // Mine well past the regtest Utreexo maturity-leaf v2 activation
    // height (20) so the shared block we're about to build exercises v2
    // leaves, not the legacy v1 path. Far below DNRW's mandatory height
    // (10_670, see the sibling test below), so DNRW is NOT asserted
    // either way here — the builder already gates on height.
    const SETUP_BLOCKS: u32 = 25;
    let outcome = run_shared_split_scenario(
        SETUP_BLOCKS,
        29_979,
        29_980,
        "shared_block_coinbase_pays_window_contributors",
    )
    .await?;
    assert_eq!(
        outcome.height,
        u64::from(SETUP_BLOCKS) + 1,
        "found block is not the expected next height"
    );
    Ok(())
}

/// Uses the real coupled activation/PoW fixture, never production parameters.
#[tokio::test]
#[ignore = "requires DINERO_ORCHARD_DAEMON_BIN and DINERO_ORCHARD_CORE_SOURCE"]
async fn shared_pool_crosses_orchard_with_exact_contributor_payouts() -> Result<()> {
    let outcome = run_shared_split_profile(101, 39_979, 39_980, "orchard_shared", true).await?;
    assert_eq!(outcome.height, 102);
    Ok(())
}

/// Regtest `dinerod` hardcodes `WITNESS_COMMITMENT_MANDATORY_HEIGHT =
/// 10670` in `consensus/block_validation.cpp` with NO chain-gating —
/// unlike the Utreexo maturity-leaf activation height used by the
/// sibling test above, there is no lower regtest-specific override
/// anywhere in `dinero-v8` (confirmed by reading `block_validation.cpp`
/// directly: the constant is a bare `constexpr` inside `FullRulesActive`,
/// not looked up per-chain). So the only way to exercise "our shared
/// coinbase's DNRW witness commitment survives a real daemon's
/// mandatory-commitment check" is to actually mine up to that height.
///
/// Timed on this machine: batched `generatetoaddress(1000, ...)` calls
/// cost ~24s for the first 1000 blocks, then level off around ~35-40s
/// per subsequent 1000 once the chain/wallet state stabilizes — i.e.
/// ~10_669 setup blocks costs several minutes of wall time, nowhere near
/// the ~90s this repo's other regtest E2E tests budget for. There is no
/// faster path to a real consensus check at this height, so this is
/// implemented as-is with a generous `#[ignore]` and this doc comment
/// instead of skipped.
#[tokio::test]
#[ignore = "spawns regtest dinerod + dinero-sv2-pool; mines ~10_669 regtest blocks to reach \
            DNRW's mandatory witness-commitment height (10_670) — takes several minutes, see \
            doc comment. Run with --ignored --nocapture to see progress."]
async fn shared_block_at_dnrw_mandatory_height_includes_witness_commitment() -> Result<()> {
    let setup_blocks: u32 = (WITNESS_COMMITMENT_MANDATORY_HEIGHT - 1)
        .try_into()
        .expect("WITNESS_COMMITMENT_MANDATORY_HEIGHT fits in u32");
    let outcome = run_shared_split_scenario(
        setup_blocks,
        29_981,
        29_982,
        "shared_block_at_dnrw_mandatory_height_includes_witness_commitment",
    )
    .await?;
    assert_eq!(
        outcome.height, WITNESS_COMMITMENT_MANDATORY_HEIGHT,
        "found block is not at DNRW's mandatory-commitment height"
    );

    // The whole point of this test: at a DNRW-mandatory height, the
    // shared coinbase MUST carry the DNRW witness-commitment output
    // (script prefix 0x6a 0x25 0x44 0x4e 0x52 0x57 0x01 — OP_RETURN,
    // 37-byte push, "DNRW" magic, version 1) in addition to every
    // assertion already made inside `run_shared_split_scenario` (split
    // ratio, fee, DNRF, reward sum).
    const DNRW_MAGIC_AND_VERSION: [u8; 7] = [0x6a, 0x25, 0x44, 0x4e, 0x52, 0x57, 0x01];
    assert!(
        outcome
            .outputs
            .iter()
            .any(|(_, s)| s.starts_with(&DNRW_MAGIC_AND_VERSION)),
        "coinbase at DNRW-mandatory height {} is missing the DNRW witness commitment output; \
         outputs: {:?}",
        outcome.height,
        outcome
            .outputs
            .iter()
            .map(|(v, s)| format!("{}:{}", hex::encode(s), v))
            .collect::<Vec<_>>()
    );

    Ok(())
}

/// The actual CPU miner must consume the extended CoinbaseContext and submit
/// a valid miner-owned coinbase through the live pool's extended-share path.
#[tokio::test]
#[ignore = "requires DINEROD_BIN and DINEROMINER_BIN; starts real isolated processes"]
async fn solo_miner_preserves_dnrs_through_pool() -> Result<()> {
    run_solo_miner(false).await
}

#[tokio::test]
#[ignore = "requires an actual GPU and DINEROGPUMINER_BIN"]
async fn solo_gpu_miner_preserves_dnrs_through_pool() -> Result<()> {
    run_solo_miner(true).await
}

async fn run_solo_miner(gpu: bool) -> Result<()> {
    // CPU and GPU cases may run concurrently in the ignored-test suite.
    let (rpc_port, pool_port) = if gpu { (29987, 29988) } else { (29985, 29986) };
    let daemon = RegtestDaemon::spawn_at_dnrs(rpc_port, 2)?;
    daemon.wait_for_rpc().await?;
    let rpc = RpcClient::new(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
    )?;
    let create = rpc
        .call_raw("wallet.createhd", serde_json::json!(["solo", "", false]))
        .await?;
    let address = create["first_address"].as_str().context("wallet address")?;
    mine_blocks(&rpc, address, 1).await?;
    let gbt = rpc.get_block_template(address).await?;
    let expected =
        mapper::state_commitment_root(gbt["coinbasetxn"]["data"].as_str().context("coinbase")?)?
            .context("DNRS")?;
    let dir = tempfile::tempdir()?;
    let key_path = dir.path().join("pool.key");
    let keys = dinero_sv2_transport::StaticKeys::load_or_generate(&key_path)?;
    let mut pool = PoolProcess::spawn(
        format!("127.0.0.1:{pool_port}").parse()?,
        &daemon.rpc_url,
        &daemon.cookie_path,
        address,
        &dir.path().join("journal"),
        &key_path,
        dir.path().join("pool.log"),
    )?;
    pool.wait_ready().await?;
    struct Miner(std::process::Child);
    impl Drop for Miner {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let miner_bin = std::env::var(if gpu {
        "DINEROGPUMINER_BIN"
    } else {
        "DINEROMINER_BIN"
    })
    .context("set miner binary path")?;
    let script = payout_script(0x71);
    let mut miner = Miner(
        Command::new(miner_bin)
            .args([
                "--pool",
                &format!("127.0.0.1:{pool_port}"),
                "--reward-mode",
                "solo",
                "--no-save",
                "--plain",
            ])
            .args(if gpu {
                vec!["--batch-size", "4096"]
            } else {
                vec!["--threads", "1"]
            })
            .arg("--server-pubkey")
            .arg(keys.public_hex())
            .arg("--payout-script-hex")
            .arg(hex::encode(&script))
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(dir.path().join("miner-output.log"))?)
            .stderr(std::fs::File::create(dir.path().join("miner.log"))?)
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let height = rpc
            .call_raw("getblockcount", serde_json::json!([]))
            .await?
            .as_u64()
            .unwrap_or(0);
        if height >= 2 {
            break;
        }
        if Instant::now() >= deadline || miner.0.try_wait()?.is_some() {
            bail!(
                "solo miner did not connect a block; miner={} pool={}",
                std::fs::read_to_string(dir.path().join("miner.log"))?,
                std::fs::read_to_string(dir.path().join("pool.log"))?
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let output = std::fs::read_to_string(dir.path().join("miner-output.log"))?;
    let version_line = output
        .lines()
        .find(|line| line.starts_with("[software_versions] "))
        .context("miner must report negotiated software versions")?;
    let versions: serde_json::Value =
        serde_json::from_str(version_line.trim_start_matches("[software_versions] "))?;
    assert_eq!(versions["pool_version"], env!("CARGO_PKG_VERSION"));
    assert!(
        output
            .lines()
            .filter_map(|line| line.strip_prefix("[job_height] "))
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|job| job["height"] == 2),
        "miner must receive the real mining height"
    );
    assert!(versions["miner_version"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    let hash = rpc.call_raw("getblockhash", serde_json::json!([2])).await?;
    let raw = rpc
        .call_raw("getblock", serde_json::json!([hash, 0]))
        .await?;
    let outputs = parse_block_coinbase_outputs(raw.as_str().context("raw block")?)?;
    let dnrs = dinero_sv2_jd::coinbase::state_commitment_output(expected);
    assert!(outputs
        .iter()
        .any(|(v, s)| *v == 0 && *s == dnrs.script_pubkey));
    assert!(outputs.iter().any(|(v, s)| *v > 0 && *s == script));
    eprintln!("solo miner (gpu={gpu}) -> pool -> daemon: accepted DNRS block {hash}");
    Ok(())
}

/// Regression for the September proof/template refusal incident. Uses real
/// shielded transactions and the production pool process, not a hand-built
/// block submitted by the test in place of the pool.
#[tokio::test]
#[ignore = "requires DINEROD_BIN; mines an isolated regtest chain"]
async fn shared_pool_confirms_unshield_with_transparent_inputs_in_same_template() -> Result<()> {
    run_shared_shielded_mining(false, None, false).await
}

#[tokio::test]
#[ignore = "requires compact+timing DINEROD_BIN; real pool and signed transactions"]
async fn compact_timing_pool_mining() -> Result<()> {
    run_shared_shielded_mining(true, None, false).await
}

#[tokio::test]
#[ignore = "requires compact+timing DINEROD_BIN and DINEROMINER_BIN"]
async fn compact_timing_cpu_worker() -> Result<()> {
    run_shared_shielded_mining(true, Some(false), false).await
}

#[tokio::test]
#[ignore = "requires compact+timing DINEROD_BIN, DINEROGPUMINER_BIN and real GPU"]
async fn compact_timing_gpu_worker() -> Result<()> {
    run_shared_shielded_mining(true, Some(true), false).await
}

/// Same compact/DNRW/commitment scenario with real work checked by the daemon.
/// This is an admission/compatibility test, not a cadence benchmark.
#[tokio::test]
#[ignore = "requires PoW-enforced compact DINEROD_BIN and DINEROMINER_BIN"]
async fn pow_enforced_compact_cpu_worker() -> Result<()> {
    run_shared_shielded_mining(true, Some(false), true).await
}

#[tokio::test]
#[ignore = "requires PoW-enforced compact DINEROD_BIN, DINEROGPUMINER_BIN and real GPU"]
async fn pow_enforced_compact_gpu_worker() -> Result<()> {
    run_shared_shielded_mining(true, Some(true), true).await
}

struct ActualWorker {
    child: Child,
}
impl ActualWorker {
    fn spawn(
        gpu: bool,
        pool: SocketAddr,
        pubkey: &str,
        script: &[u8],
        logs: &Path,
    ) -> Result<Self> {
        let binary = std::env::var(if gpu {
            "DINEROGPUMINER_BIN"
        } else {
            "DINEROMINER_BIN"
        })
        .context("set the actual worker binary path")?;
        let mut cmd = Command::new(binary);
        cmd.args([
            "--pool",
            &pool.to_string(),
            "--reward-mode",
            "shared",
            "--no-save",
            "--plain",
            "--max-blocks",
            "1",
        ])
        .args(if gpu {
            vec!["--batch-size", "4096"]
        } else {
            vec!["--threads", "1"]
        })
        .args([
            "--server-pubkey",
            pubkey,
            "--payout-script-hex",
            &hex::encode(script),
        ])
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(logs.join("worker-output.log"))?)
        .stderr(std::fs::File::create(logs.join("worker.log"))?);
        Ok(Self {
            child: cmd.spawn()?,
        })
    }
    fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill()?;
        }
        self.child.wait()?;
        Ok(())
    }
}
impl Drop for ActualWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

async fn run_shared_shielded_mining(
    compact: bool,
    worker_gpu: Option<bool>,
    enforce_pow: bool,
) -> Result<()> {
    ensure!(
        !enforce_pow || compact,
        "PoW scenario requires compact profile"
    );
    // Compact cases cross the real DNRW threshold too: acceptance below it
    // cannot qualify the pool's witness commitment construction.
    let funding_height = if compact { 10_670 } else { 101 };
    // The fixed genesis is months in the past. Activate new arithmetic at
    // height 1 for wall-clock setup; the core activation-boundary test covers
    // the historical prefix. This easy-target fixture cannot measure cadence.
    let timing_height = if enforce_pow { 1 } else { funding_height + 2 };
    let (mut rpc_port, mut pool_port) = match (compact, worker_gpu) {
        (false, _) => (29991, 29992),
        (true, None) => (29881, 29882),
        (true, Some(false)) => (29883, 29884),
        (true, Some(true)) => (29885, 29886),
    };
    if enforce_pow {
        rpc_port -= 100;
        pool_port -= 100;
    }
    let mut extra = if compact {
        vec![
            "--consensus-shielded-epoch-reset-height=1".to_owned(),
            "--consensus-shielded-spend-auth-height=2".to_owned(),
            format!("--consensus-shielded-compact-height={}", funding_height + 1),
            format!("--consensus-sixty-second-height={timing_height}"),
        ]
    } else {
        vec![]
    };
    if enforce_pow {
        extra.push("--regtest-enforce-pow".to_owned());
    }
    // Never accidentally reuse ordinary-regtest history for PoW qualification.
    // The daemon also binds this copied profile to all consensus parameters.
    let seed = std::env::var(if enforce_pow {
        "DINERO_POW_MINING_FIXTURE"
    } else {
        "DINERO_MINING_FIXTURE"
    })
    .ok()
    .filter(|_| compact);
    let daemon = RegtestDaemon::spawn_fixture(rpc_port, 1, &extra, seed.as_deref().map(Path::new))?;
    daemon.wait_for_rpc().await?;
    let rpc = RpcClient::with_timeout(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
        Duration::from_secs(60),
    )?;
    if enforce_pow {
        let info = rpc
            .call_raw("getconsensusinfo", serde_json::json!([]))
            .await?;
        ensure!(
            info["regtest_pow_enforced"] == true,
            "daemon did not enable PoW enforcement: {info}"
        );
    }
    eprintln!(
        "daemon evidence: {} (PoW enforced={enforce_pow})",
        daemon._datadir.display()
    );
    let address_value = if seed.is_some() {
        rpc.call_raw("wallet.getnewaddress", serde_json::json!([]))
            .await?["address"]
            .clone()
    } else {
        rpc.call_raw(
            "wallet.createhd",
            serde_json::json!(["proof-regression", "", false]),
        )
        .await?["first_address"]
            .clone()
    };
    let address = address_value.as_str().context("wallet address")?;
    let initial_height = rpc
        .call_raw("getblockcount", serde_json::json!([]))
        .await?
        .as_u64()
        .context("initial height")?;
    ensure!(
        initial_height <= u64::from(funding_height),
        "seed fixture already crossed activation"
    );
    ensure!(
        rpc.call_raw("getrawmempool", serde_json::json!([]))
            .await?
            .as_array()
            .is_some_and(|txs| txs.is_empty()),
        "seed fixture must have an empty mempool"
    );
    // This fixture passes the real DNRW height. Keep its bulk setup-mining
    // timeout separate from the wallet/pool RPC deadline: later 1000-block
    // batches exceed 60 seconds on an ordinary loaded machine.
    let mining_rpc = RpcClient::with_timeout(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
        Duration::from_secs(300),
    )?;
    let setup_time =
        mine_blocks(&mining_rpc, address, funding_height - initial_height as u32).await?;
    eprintln!("funded compact={compact} worker={worker_gpu:?} at height {funding_height} in {setup_time:?}");
    if compact {
        let info = rpc
            .call_raw("getconsensusinfo", serde_json::json!([]))
            .await?;
        ensure!(
            info["target_spacing_seconds"] == if enforce_pow { 60 } else { 120 },
            "fixture timing profile mismatch: {info}"
        );
    }
    let shield = rpc
        .call_raw("wallet.shield", serde_json::json!([1.0]))
        .await?;
    ensure!(shield["txid"].as_str().is_some(), "shield failed: {shield}");
    if compact {
        // Template selection has a bounded proof-work budget. Qualify each
        // shape through the pool without assuming two expensive packages
        // always fit that budget under concurrent load.
        mine_and_check_template(
            &rpc,
            &daemon,
            address,
            funding_height + 1,
            timing_height,
            true,
            worker_gpu,
            pool_port,
            &[shield["txid"].as_str().context("shield txid")?],
            Some(true),
        )
        .await?;
        let unshield = rpc
            .call_raw("wallet.unshield", serde_json::json!([1.0]))
            .await?;
        let id = unshield["txid"].as_str().context("unshield txid")?;
        mine_and_check_template(
            &rpc,
            &daemon,
            address,
            funding_height + 2,
            timing_height,
            true,
            worker_gpu,
            pool_port,
            &[id],
            Some(false),
        )
        .await?;
        return Ok(());
    }
    mine_blocks(&rpc, address, 1).await?;
    let unshield = rpc
        .call_raw("wallet.unshield", serde_json::json!([1.0]))
        .await?;
    let unshield_id = unshield["txid"].as_str().context("unshield txid")?;
    // A second shield supplies transparent inputs, exercising the complete
    // proof RPC while the unshield contributes only transparent outputs.
    let second = rpc
        .call_raw("wallet.shield", serde_json::json!([1.0]))
        .await?;
    let second_id = second["txid"].as_str().context("second shield txid")?;
    mine_and_check_template(
        &rpc,
        &daemon,
        address,
        timing_height,
        timing_height,
        false,
        worker_gpu,
        pool_port,
        &[unshield_id, second_id],
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn mine_and_check_template(
    rpc: &RpcClient,
    daemon: &RegtestDaemon,
    address: &str,
    expected_height: u32,
    timing_height: u32,
    compact: bool,
    worker_gpu: Option<bool>,
    pool_port: u16,
    expected_ids: &[&str],
    transparent_inputs: Option<bool>,
) -> Result<()> {
    if compact {
        let info = rpc
            .call_raw("getconsensusinfo", serde_json::json!([]))
            .await?;
        ensure!(
            info["target_spacing_seconds"]
                == if expected_height >= timing_height {
                    60
                } else {
                    120
                },
            "timing activation not applied: {info}"
        );
    }
    let gbt = rpc.get_block_template(address).await?;
    let mapped = mapper::map_template(&gbt, 1)?;
    ensure!(
        mapped.mempool_txs.len() == expected_ids.len(),
        "daemon omitted test transactions: {}",
        gbt["transactions"]
    );
    match transparent_inputs {
        Some(true) => ensure!(
            mapped.mempool_txs.iter().all(|tx| !tx.inputs.is_empty()),
            "missing shield inputs"
        ),
        Some(false) => ensure!(
            mapped
                .mempool_txs
                .iter()
                .all(|tx| tx.inputs.is_empty() && !tx.outputs.is_empty()),
            "missing zero-input unshield"
        ),
        None => {
            ensure!(
                mapped
                    .mempool_txs
                    .iter()
                    .any(|tx| tx.inputs.is_empty() && !tx.outputs.is_empty()),
                "missing zero-input unshield"
            );
            ensure!(
                mapped.mempool_txs.iter().any(|tx| !tx.inputs.is_empty()),
                "missing transparent inputs"
            );
        }
    }
    if compact {
        for tx in &mapped.mempool_txs {
            ensure!(
                tx.data.get(..4) == Some(&[6, 0, 0, 0x40]),
                "fixture did not produce compact wire bytes"
            );
        }
    }
    let expected_dnrs = mapper::state_commitment_root(&mapped.coinbase_full_hex)?;
    let mut spent_scripts = Vec::new();
    for tx in &mapped.mempool_txs {
        for (id, vout) in &tx.inputs {
            let display = hex::encode(id.iter().rev().copied().collect::<Vec<_>>());
            let proof = rpc.get_utxo_proof_updates(&[(display, *vout)]).await?;
            spent_scripts.push(hex::decode(
                proof["proofs"][0]["script_pubkey"]
                    .as_str()
                    .context("spent script from daemon proof")?,
            )?);
        }
    }
    let evidence_dir = tempfile::Builder::new()
        .prefix("dinero-compact-pool-")
        .tempdir()?
        .keep();
    eprintln!("pool evidence: {}", evidence_dir.display());
    let key_path = evidence_dir.as_path().join("key");
    let keys = dinero_sv2_transport::StaticKeys::load_or_generate(&key_path)?;
    let mut pool = PoolProcess::spawn(
        format!("127.0.0.1:{pool_port}").parse()?,
        &daemon.rpc_url,
        &daemon.cookie_path,
        address,
        &evidence_dir.as_path().join("journal"),
        &key_path,
        evidence_dir.as_path().join("pool.log"),
    )?;
    pool.wait_ready().await?;
    let mut worker = if let Some(gpu) = worker_gpu {
        Some(ActualWorker::spawn(
            gpu,
            pool.bind,
            &keys.public_hex(),
            &payout_script(0xA5),
            evidence_dir.as_path(),
        )?)
    } else {
        let mut miner = MinerConn::connect(pool.bind, payout_script(0xA5), 1)
            .await
            .with_context(|| format!("shared handshake: {}", pool.tail_log()))?;
        miner.find_and_submit_block().await?;
        None
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if rpc
            .call_raw("getblockcount", serde_json::json!([]))
            .await?
            .as_u64()
            .is_some_and(|h| h >= u64::from(expected_height))
        {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "pool failed to confirm unshield: {}",
            pool.tail_log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if let Some(worker) = worker.as_mut() {
        worker.stop()?;
    }
    // Real workers may have advanced again before the RPC poll. Inspect the
    // exact activation block, not whichever later tip happens to be current.
    let tip_value = rpc
        .call_raw("getblockhash", serde_json::json!([expected_height]))
        .await?;
    let tip = tip_value
        .as_str()
        .context("activation block hash")?
        .to_owned();
    let block = rpc
        .call_raw("getblock", serde_json::json!([tip, 1]))
        .await?;
    let txids = block["tx"].as_array().context("block txids")?;
    ensure!(
        expected_ids
            .iter()
            .all(|id| txids.contains(&serde_json::json!(id))),
        "pool dropped shielded transactions: {block}"
    );
    // Acceptance alone is insufficient: the daemon currently logs a DNRF
    // hash mismatch without rejecting. Check the stored coinbase commitment
    // against the full output-plus-spent-input filter independently.
    let raw = rpc
        .call_raw("getblock", serde_json::json!([tip, 0]))
        .await?;
    let coinbase_outputs = parse_block_coinbase_outputs(raw.as_str().context("raw block")?)?;
    // Inspect the persisted block directly: the wallet transaction lookup is
    // not a historical transaction index. This also pins the exact block if
    // an actual worker has already advanced the tip again.
    let raw_bytes = hex::decode(raw.as_str().context("raw block bytes")?)?;
    ensure!(raw_bytes.len() >= 128, "truncated mined header");
    let bits = u32::from_le_bytes(raw_bytes[108..112].try_into()?);
    ensure!(
        bits == mapped.wire.difficulty,
        "worker changed daemon ASERT target"
    );
    let hash = dinero_sv2_common::sha256d(&raw_bytes[..128]);
    ensure!(
        hash_meets_target(&hash, &compact_to_target(bits)),
        "stored pool block has invalid proof of work"
    );
    std::fs::write(
        evidence_dir.join("accepted-block.hex"),
        raw.as_str().unwrap(),
    )?;
    std::fs::write(
        evidence_dir.join("template.json"),
        serde_json::to_vec_pretty(&gbt)?,
    )?;
    for tx in &mapped.mempool_txs {
        ensure!(
            raw_bytes
                .windows(tx.data.len())
                .filter(|part| *part == tx.data)
                .count()
                == 1,
            "mined compact transaction bytes changed"
        );
    }
    let dnrs_script = dinero_sv2_jd::coinbase::state_commitment_output(
        expected_dnrs.context("expected daemon DNRS")?,
    )
    .script_pubkey;
    ensure!(
        coinbase_outputs
            .iter()
            .filter(|(value, script)| *value == 0 && *script == dnrs_script)
            .count()
            == 1,
        "pool changed the exact mined shielded state commitment"
    );
    let paid: u64 = coinbase_outputs.iter().map(|(value, _)| *value).sum();
    ensure!(
        paid == mapped.coinbase_value_una,
        "payout sum differs from subsidy plus selected fees"
    );
    if compact {
        let fees: u64 = gbt["transactions"]
            .as_array()
            .context("GBT transactions")?
            .iter()
            .map(|tx| tx["fee"].as_u64().context("GBT transaction fee"))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .sum();
        ensure!(
            paid == 10_000_000_000 + fees,
            "60-second activation changed the 100 DIN reward or lost fees"
        );
        let wtxids: Vec<_> = mapped
            .mempool_txs
            .iter()
            .map(|tx| dinero_sv2_common::sha256d(&tx.data))
            .collect();
        let witness_script = dinero_sv2_jd::witness_commitment::build_dnrw_script(
            &dinero_sv2_jd::witness_commitment::witness_merkle_root(&wtxids),
        );
        ensure!(
            coinbase_outputs
                .iter()
                .any(|(value, script)| *value == 0 && *script == witness_script),
            "stored DNRW differs from exact compact transaction bytes"
        );
    }
    let scripts: Vec<&[u8]> = coinbase_outputs
        .iter()
        .chain(mapped.mempool_txs.iter().flat_map(|tx| tx.outputs.iter()))
        .filter(|(_, script)| !script.is_empty() && script[0] != 0x6a)
        .map(|(_, script)| script.as_slice())
        .chain(spent_scripts.iter().map(Vec::as_slice))
        .collect();
    let (filter, _) =
        dinero_sv2_jd::block_filter::gcs_build(&mapped.wire.prev_block_hash, &scripts);
    let expected_dnrf = dinero_sv2_jd::filter_commitment::build_dnrf_script(
        &dinero_sv2_jd::block_filter::gcs_filter_hash(&filter),
    );
    ensure!(
        coinbase_outputs
            .iter()
            .any(|(_, script)| *script == expected_dnrf),
        "stored DNRF omits spent scripts or differs from the full block filter"
    );
    eprintln!("shared pool worker={worker_gpu:?} confirmed {expected_ids:?} at height {expected_height} in block {tip}");
    Ok(())
}

/// Forward to the real daemon, but fail one selected chain-input proof. This
/// exercises recovery without corrupting the wallet, mempool or consensus state.
struct FaultyProofProxy {
    url: String,
    task: tokio::task::JoinHandle<()>,
    failures: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    exclusions: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}

impl Drop for FaultyProofProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FaultyProofProxy {
    async fn spawn(rpc: RpcClient, bad_txid: String, bad_vout: u32) -> Result<Self> {
        use std::sync::{atomic::Ordering, Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let exclusions = Arc::new(Mutex::new(Vec::new()));
        let observed_failures = failures.clone();
        let observed_exclusions = exclusions.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let rpc = rpc.clone();
                let bad_txid = bad_txid.clone();
                let failures = observed_failures.clone();
                let exclusions = observed_exclusions.clone();
                connections.spawn(async move {
                    let handle = async {
                        let mut request = Vec::new();
                        let (body_start, content_length) = loop {
                            let mut buf = [0; 4096];
                            let n = stream.read(&mut buf).await?;
                            ensure!(n > 0 && request.len() < 2_000_000, "invalid proxy request");
                            request.extend_from_slice(&buf[..n]);
                            if let Some(end) = request.windows(4).position(|v| v == b"\r\n\r\n") {
                                let headers = std::str::from_utf8(&request[..end])?;
                                let length = headers.lines().find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok()).flatten()
                                }).context("proxy content length")?;
                                ensure!(length < 2_000_000, "proxy body too large");
                                break (end + 4, length);
                            }
                        };
                        while request.len() < body_start + content_length {
                            let mut buf = [0; 4096];
                            let n = stream.read(&mut buf).await?;
                            ensure!(n > 0, "truncated proxy body");
                            request.extend_from_slice(&buf[..n]);
                        }
                        let call: serde_json::Value = serde_json::from_slice(
                            &request[body_start..body_start + content_length])?;
                        let method = call["method"].as_str().context("proxy method")?;
                        if method == "getblocktemplate" && call["params"][0]["exclude_txids"].is_array() {
                            exclusions.lock().unwrap().push(call["params"][0]["exclude_txids"].clone());
                        }
                        let response = match rpc.call_raw(method, call["params"].clone()).await {
                            Ok(mut result) => {
                                if method == "getproofupdates" {
                                    if let Some(proofs) = result["proofs"].as_array_mut() {
                                        for proof in proofs {
                                            if proof["txid"] == bad_txid && proof["vout"] == bad_vout {
                                                ensure!(proof["success"] == true, "fixture proof already failed: {proof}");
                                                proof["success"] = serde_json::json!(false);
                                                proof["error"] = serde_json::json!("injected per-transaction proof failure");
                                                failures.fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                    }
                                }
                                serde_json::json!({"result":result,"error":null,"id":call["id"]})
                            }
                            Err(error) => serde_json::json!({"result":null,"error":error.to_string(),"id":call["id"]}),
                        };
                        let body = serde_json::to_vec(&response)?;
                        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await?;
                        stream.write_all(&body).await?;
                        Ok::<_, anyhow::Error>(())
                    };
                    match tokio::time::timeout(Duration::from_secs(60), handle).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => eprintln!("proof proxy request failed: {error:#}"),
                        Err(error) => eprintln!("proof proxy timed out: {error}"),
                    }
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Ok(Self {
            url,
            task,
            failures,
            exclusions,
        })
    }
}

#[tokio::test]
#[ignore = "requires DINEROD_BIN with getblocktemplate exclude_txids support"]
async fn shared_pool_recovers_from_bad_proof_with_daemon_rebuilt_dnrs() -> Result<()> {
    run_pool_proof_recovery(false, false, false).await
}

#[tokio::test]
#[ignore = "requires compact+timing DINEROD_BIN; injected per-transaction proof failure"]
async fn compact_timing_pool_proof_recovery() -> Result<()> {
    run_pool_proof_recovery(true, false, false).await
}

#[tokio::test]
#[ignore = "requires PoW-enforced compact DINEROD_BIN; injected proof failure"]
async fn pow_enforced_compact_pool_proof_recovery() -> Result<()> {
    run_pool_proof_recovery(true, true, false).await
}

#[tokio::test]
#[ignore = "requires PoW-enforced compact DINEROD_BIN; measures RPC under live pool load"]
async fn pow_enforced_compact_pool_state_rpc_load() -> Result<()> {
    run_pool_proof_recovery(true, true, true).await
}

async fn run_pool_proof_recovery(
    compact: bool,
    enforce_pow: bool,
    observe_load: bool,
) -> Result<()> {
    ensure!(
        !enforce_pow || compact,
        "PoW recovery requires compact profile"
    );
    let (rpc_port, pool_port, funding_height) = if enforce_pow {
        (29787, 29788, 123)
    } else if compact {
        (29887, 29888, 123)
    } else {
        (29995, 29996, 101)
    };
    let mut extra = if compact {
        vec![
            "--consensus-shielded-epoch-reset-height=1".to_owned(),
            "--consensus-shielded-spend-auth-height=2".to_owned(),
            "--consensus-shielded-compact-height=124".to_owned(),
            format!(
                "--consensus-sixty-second-height={}",
                if enforce_pow { 1 } else { 125 }
            ),
        ]
    } else {
        vec![]
    };
    if enforce_pow {
        extra.push("--regtest-enforce-pow".to_owned());
    }
    let daemon = RegtestDaemon::spawn_with_args(rpc_port, 1, &extra)?;
    daemon.wait_for_rpc().await?;
    let rpc = RpcClient::with_timeout(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
        Duration::from_secs(60),
    )?;
    if enforce_pow {
        let info = rpc
            .call_raw("getconsensusinfo", serde_json::json!([]))
            .await?;
        ensure!(
            info["regtest_pow_enforced"] == true && info["target_spacing_seconds"] == 60,
            "recovery daemon did not enable PoW/timing profile: {info}"
        );
    }
    eprintln!(
        "recovery daemon evidence: {} (PoW enforced={enforce_pow})",
        daemon._datadir.display()
    );
    let wallet = rpc
        .call_raw(
            "wallet.createhd",
            serde_json::json!(["proof-failure", "", false]),
        )
        .await?;
    let address = wallet["first_address"].as_str().context("wallet address")?;
    mine_blocks(&rpc, address, funding_height).await?;
    rpc.call_raw("wallet.shield", serde_json::json!([1.0]))
        .await?;
    mine_blocks(&rpc, address, 1).await?;
    let unshield = if compact {
        serde_json::Value::Null
    } else {
        rpc.call_raw("wallet.unshield", serde_json::json!([1.0]))
            .await?
    };
    let unshield_id = unshield["txid"].as_str();
    ensure!(
        compact || unshield_id.is_some(),
        "ordinary recovery needs a valid unshield"
    );
    let shield = rpc
        .call_raw("wallet.shield", serde_json::json!([1.0]))
        .await?;
    let shield_id = shield["txid"].as_str().context("shield txid")?;
    let original = mapper::map_template(&rpc.get_block_template(address).await?, 1)?;
    if compact {
        ensure!(
            original
                .mempool_txs
                .iter()
                .all(|tx| tx.data.get(..4) == Some(&[6, 0, 0, 0x40])),
            "recovery fixture did not use compact transactions"
        );
    }
    ensure!(
        original.mempool_txs.len() == if compact { 1 } else { 2 },
        "recovery fixture transaction count"
    );
    let input = original
        .mempool_txs
        .iter()
        .find_map(|tx| tx.inputs.first())
        .context("shield input")?;
    let mut input_id = input.0;
    input_id.reverse();
    let proxy = FaultyProofProxy::spawn(rpc.clone(), hex::encode(input_id), input.1).await?;
    let dir = tempfile::Builder::new()
        .prefix("dinero-proof-recovery-")
        .tempdir()?
        .keep();
    eprintln!("proof recovery evidence: {}", dir.as_path().display());
    let mut pool = PoolProcess::spawn(
        format!("127.0.0.1:{pool_port}").parse()?,
        &proxy.url,
        &daemon.cookie_path,
        address,
        &dir.as_path().join("journal"),
        &dir.as_path().join("key"),
        dir.as_path().join("pool.log"),
    )?;
    pool.wait_ready().await?;
    let mut miner = MinerConn::connect(pool.bind, payout_script(0xB6), 1)
        .await
        .with_context(|| format!("recovery shared handshake: {}", pool.tail_log()))?;
    miner.find_and_submit_block().await?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while rpc
        .call_raw("getblockcount", serde_json::json!([]))
        .await?
        .as_u64()
        != Some(u64::from(funding_height + 2))
    {
        ensure!(
            Instant::now() < deadline,
            "proof recovery did not mine: {}",
            pool.tail_log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    ensure!(
        proxy.failures.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "proof fault not exercised"
    );
    ensure!(
        proxy
            .exclusions
            .lock()
            .unwrap()
            .iter()
            .any(|ids| ids == &serde_json::json!([shield_id])),
        "pool did not request the bad transaction's exclusion"
    );
    // Observe the live workload separately from the recovery assertions below.
    // Busy responses are measured, never treated as a successful state read.
    let mut observed_roots = Vec::new();
    let mut observed_max_gap = Duration::ZERO;
    if observe_load {
        let tip_before = rpc.get_best_block_hash().await?;
        let start = Instant::now();
        let mut last_success = start;
        let mut busy_count = 0;
        let mut max_gap = Duration::ZERO;
        let mut max_latency = Duration::ZERO;
        let exclusions_before = proxy.exclusions.lock().unwrap().len();
        while start.elapsed() < Duration::from_secs(30) {
            let request_start = Instant::now();
            match rpc
                .call_raw("daemon.shieldedroot", serde_json::json!([]))
                .await
            {
                Ok(value) => {
                    max_gap = max_gap.max(last_success.elapsed());
                    last_success = Instant::now();
                    observed_roots.push(
                        value["shielded_root"]
                            .as_str()
                            .context("load probe shielded root")?
                            .to_owned(),
                    );
                }
                Err(error) if error.to_string().contains("shielded_state_busy") => {
                    busy_count += 1;
                }
                Err(error) => return Err(error),
            }
            max_latency = max_latency.max(request_start.elapsed());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        max_gap = max_gap.max(last_success.elapsed());
        observed_max_gap = max_gap;
        let exclusions_after = proxy.exclusions.lock().unwrap().len();
        let report = serde_json::json!({
            "duration_ms": start.elapsed().as_millis(),
            "successful_reads": observed_roots.len(),
            "busy_responses": busy_count,
            "max_success_gap_ms": max_gap.as_millis(),
            "max_rpc_latency_ms": max_latency.as_millis(),
            "exclusion_rebuilds": exclusions_after - exclusions_before,
            "tip": tip_before,
        });
        eprintln!("live pool shielded-state RPC observation: {report}");
        std::fs::write(
            dir.join("state-rpc-load.json"),
            serde_json::to_vec_pretty(&report)?,
        )?;
        ensure!(
            rpc.get_best_block_hash().await? == tip_before,
            "tip changed during live pool observation"
        );
        ensure!(
            exclusions_after > exclusions_before,
            "pool did not rebuild templates during observation"
        );
    }
    // Recovery is complete. Quiesce this fixture before inspecting the accepted
    // state: its one-second polling otherwise keeps rebuilding templates for
    // the deliberately retained shield and can starve the root RPC's try_lock.
    // Dropping the proxy also cancels its in-flight forwarding tasks; the bounded
    // busy retry below allows an already-running daemon request to finish.
    drop(miner);
    drop(pool);
    drop(proxy);
    let tip = rpc.get_best_block_hash().await?;
    let block = rpc
        .call_raw("getblock", serde_json::json!([tip, 1]))
        .await?;
    let txids = block["tx"].as_array().context("block txids")?;
    ensure!(
        txids.len() == if compact { 1 } else { 2 }
            && unshield_id.map_or(true, |id| txids.contains(&serde_json::json!(id)))
            && !txids.contains(&serde_json::json!(shield_id)),
        "wrong recovery transaction set: {block}"
    );
    let mempool = rpc.call_raw("getrawmempool", serde_json::json!([])).await?;
    ensure!(
        mempool
            .as_array()
            .context("mempool")?
            .contains(&serde_json::json!(shield_id)),
        "excluded transaction was evicted: {mempool}"
    );
    // An already-running template validation can still hold the shielded-state
    // lock. Retry only that explicit busy response; connection timeouts and
    // every other RPC error still fail.
    let root_deadline = Instant::now() + Duration::from_secs(30);
    let info = loop {
        match rpc
            .call_raw("daemon.shieldedroot", serde_json::json!([]))
            .await
        {
            Ok(value) => break value,
            Err(error)
                if error.to_string().contains("shielded_state_busy")
                    && Instant::now() < root_deadline =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    };
    ensure!(
        rpc.get_best_block_hash().await? == tip,
        "recovery tip changed while reading the accepted shielded state"
    );
    ensure!(
        observed_roots
            .iter()
            .all(|root| Some(root.as_str()) == info["shielded_root"].as_str()),
        "live pool state reads differed from the quiescent accepted state"
    );
    let mut root = hex::decode(info["shielded_root"].as_str().context("shielded root")?)?;
    root.reverse();
    ensure!(
        mapper::state_commitment_root(&original.coinbase_full_hex)?
            .as_ref()
            .map(|r| r.as_slice())
            != Some(root.as_slice()),
        "recovery reused original DNRS"
    );
    let raw = rpc
        .call_raw("getblock", serde_json::json!([tip, 0]))
        .await?;
    let raw = raw.as_str().context("raw recovery block")?;
    let bytes = hex::decode(raw)?;
    ensure!(bytes.len() >= 128, "truncated recovery header");
    let bits = u32::from_le_bytes(bytes[108..112].try_into()?);
    ensure!(
        hash_meets_target(
            &dinero_sv2_common::sha256d(&bytes[..128]),
            &compact_to_target(bits)
        ),
        "recovery block has invalid proof of work"
    );
    let expected_dnrs = dinero_sv2_jd::coinbase::state_commitment_output(
        root.try_into()
            .map_err(|_| anyhow::anyhow!("shielded root length"))?,
    )
    .script_pubkey;
    ensure!(
        parse_block_coinbase_outputs(raw)?
            .iter()
            .filter(|(value, script)| *value == 0 && *script == expected_dnrs)
            .count()
            == 1,
        "recovery block DNRS does not match the accepted shielded state"
    );
    std::fs::write(dir.join("accepted-block.hex"), raw)?;
    ensure!(
        !observe_load || !observed_roots.is_empty(),
        "shielded-state RPC was unavailable for the entire 30-second live pool observation"
    );
    // Qualification budget for this fixed-tip, one-pool workload: at least one
    // consistent state read every five seconds. Busy remains valid while a
    // mutator owns the lock; no mutator runs during this observation.
    ensure!(
        !observe_load || observed_max_gap < Duration::from_secs(5),
        "shielded-state RPC success gap exceeded five seconds: {observed_max_gap:?}"
    );
    eprintln!("pool recovered from injected proof failure: unshield={unshield_id:?}, retained shield {shield_id} in mempool; block {tip}");
    Ok(())
}

/// One new job as one miner saw it.
struct SeenJob {
    miner: usize,
    parent: [u8; 32],
    at: Instant,
}

/// Every Orchard job is built by the node, one request per miner, and the node
/// limits how fast it answers. With the pool's default pace, every sharing
/// miner must still have work for a new block within a few seconds, and nobody
/// may be left on the old block until the next refresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Orchard node: DINERO_ORCHARD_DAEMON_BIN, DINERO_ORCHARD_CORE_SOURCE"]
async fn many_shared_miners_all_get_work_for_each_new_block() -> Result<()> {
    let number = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let miners = number("DINEROPOOL_LOAD_MINERS", 150) as usize;
    let other_requests = number("DINEROPOOL_LOAD_OTHER_REQUESTS_PER_SEC", 0);
    let allowed = Duration::from_secs(number("DINEROPOOL_LOAD_ALLOWED_SECS", 8));
    let port = number("DINEROPOOL_LOAD_PORT", 29714) as u16;
    // The height the miners first work on. Not the activation block itself:
    // the node prepares that one differently, and mainnet is long past it.
    let first_height = number("DINEROPOOL_LOAD_FIRST_HEIGHT", 103);
    let blocks = number("DINEROPOOL_LOAD_BLOCKS", 3);

    let daemon = RegtestDaemon::spawn_orchard(port)?;
    daemon.wait_for_rpc().await?;
    let rpc = RpcClient::new(
        daemon.rpc_url.clone(),
        Auth::Cookie(daemon.cookie_path.display().to_string()),
    )?;
    let created = rpc
        .call_raw("wallet.createhd", serde_json::json!(["loadw", "", false]))
        .await?;
    let address = created["first_address"]
        .as_str()
        .context("createhd returned no address")?
        .to_owned();
    let status = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/orchard_prefix.py"
        ))
        .arg(
            std::env::var("DINERO_ORCHARD_CORE_SOURCE")
                .context("set DINERO_ORCHARD_CORE_SOURCE")?,
        )
        .arg(&daemon.cookie_path)
        .arg(&daemon.rpc_url)
        .arg(&address)
        .status()?;
    ensure!(status.success(), "historical prefix failed");
    for height in 102..first_height {
        rpc.call_raw("generatetoaddress", serde_json::json!([1, address]))
            .await
            .with_context(|| format!("block {height} before the pool starts"))?;
    }
    let tip = rpc
        .call_raw("getblockcount", serde_json::json!([]))
        .await?
        .as_u64();
    ensure!(
        tip == Some(first_height - 1),
        "the chain is at {tip:?}, not just below {first_height}"
    );
    let rules = rpc
        .call_raw("getconsensusinfo", serde_json::json!([]))
        .await?;
    eprintln!(
        "the node switches to the Dinero pool at block {}",
        rules["dinero_shielded_activation_height"]
    );

    let dir = std::env::temp_dir().join(format!("dinero-sv2-many-miners-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let mut pool = PoolProcess::spawn_paced(
        SocketAddr::from(([127, 0, 0, 1], port + 20)),
        &daemon.rpc_url,
        &daemon.cookie_path,
        &address,
        &dir.join("pplns.jsonl"),
        &dir.join("pool.key"),
        dir.join("pool.stderr.log"),
        2,
        15,
    )?;
    pool.wait_ready().await?;
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Everything else that asks the same node from the same address.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let other = {
        let (rpc, stop) = (rpc.clone(), stop.clone());
        tokio::spawn(async move {
            if other_requests == 0 {
                return;
            }
            let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / other_requests));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                tick.tick().await;
                let rpc = rpc.clone();
                tokio::spawn(async move {
                    let _ = rpc.call_raw("getblockcount", serde_json::json!([])).await;
                });
            }
        })
    };

    // All at once, as after a pool restart.
    let began = Instant::now();
    let mut joining = tokio::task::JoinSet::new();
    for miner in 0..miners {
        if miner > 0 && miner % 100 == 0 {
            // macOS queues only 128 new connections.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let bind = pool.bind;
        joining.spawn(async move {
            let mut script = payout_script(0xC3);
            script[2..10].copy_from_slice(&(miner as u64).to_be_bytes());
            let conn =
                MinerConn::connect_within(bind, script, miner as u32, Duration::from_secs(60))
                    .await?;
            Ok::<_, anyhow::Error>((miner, conn, Instant::now()))
        });
    }
    let mut waits = Vec::new();
    let mut connected = Vec::new();
    while let Some(joined) = joining.join_next().await {
        let (miner, conn, at) = joined??;
        waits.push(at.duration_since(began));
        connected.push((miner, conn));
    }
    let report = |what: &str, waits: &mut Vec<Duration>| {
        waits.sort();
        let at = |share: usize| waits[(waits.len() - 1) * share / 100].as_secs_f64();
        eprintln!(
            "{what}: {} miners, half after {:.2} s, 90% after {:.2} s, last after {:.2} s",
            waits.len(),
            at(50),
            at(90),
            at(100)
        );
        *waits.last().expect("at least one miner")
    };
    let mut slowest = report("all connect at once", &mut waits);

    let (seen, mut jobs) = tokio::sync::mpsc::unbounded_channel::<SeenJob>();
    let mut readers = tokio::task::JoinSet::new();
    for (miner, mut conn) in connected {
        let seen = seen.clone();
        readers.spawn(async move {
            while let Ok(Some(frame)) = conn.session.read_frame().await {
                if frame.msg_type == MSG_NEW_MINING_JOB {
                    let Ok(job) = decode_new_template(&frame.payload) else {
                        break;
                    };
                    let _ = seen.send(SeenJob {
                        miner,
                        parent: job.prev_block_hash,
                        at: Instant::now(),
                    });
                }
            }
        });
    }

    for round in 1..=blocks {
        // Let the request allowance recover, as between two real blocks.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let before = rpc
            .call_raw("getblockcount", serde_json::json!([]))
            .await?
            .as_u64();
        rpc.call_raw("generatetoaddress", serde_json::json!([1, address]))
            .await
            .context("a block from outside the pool")?;
        let mined = Instant::now();
        let tip = rpc.get_best_block_hash().await?;
        let after = rpc
            .call_raw("getblockcount", serde_json::json!([]))
            .await?
            .as_u64();
        ensure!(after > before, "the outside block did not connect");
        let mut parent: [u8; 32] = hex::decode(&tip)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("tip is not a hash"))?;
        parent.reverse();
        let mut first = std::collections::HashMap::new();
        let deadline = mined + Duration::from_secs(60);
        while first.len() < miners && Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, jobs.recv()).await {
                Ok(Some(job)) if job.parent == parent => {
                    first
                        .entry(job.miner)
                        .or_insert(job.at.duration_since(mined));
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        ensure!(
            first.len() == miners,
            "only {} of {miners} miners ever got work for block {round}",
            first.len()
        );
        let mut waits: Vec<_> = first.into_values().collect();
        slowest = slowest.max(report(
            &format!("new block {}", first_height + round - 1),
            &mut waits,
        ));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = other.await;

    let log = std::fs::read_to_string(&pool.stderr_log)?;
    let refused = log.matches("channel job unavailable").count();
    let paused = log.matches("no mining-safe backend").count();
    eprintln!("refused job requests: {refused}; all miners paused by a refused poll: {paused}");
    eprintln!("pool log: {}", pool.stderr_log.display());
    ensure!(
        slowest <= allowed,
        "a miner waited {:.1} s for work, more than {} s",
        slowest.as_secs_f64(),
        allowed.as_secs()
    );
    ensure!(
        paused == 0,
        "a refused poll paused every miner {paused} time(s)"
    );
    Ok(())
}
