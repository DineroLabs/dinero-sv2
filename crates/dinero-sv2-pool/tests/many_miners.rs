//! Many miners on one pool, against a stand-in node with the request limits of
//! a real one: 50 requests per second from one address (100 after a quiet
//! spell) and 64 at a time. Orchard work is built by the node, one request per
//! miner, so a pool that asks for everybody at once is refused for most.
//! No daemon is needed. The same check against a real node is
//! `many_shared_miners_all_get_work_for_each_new_block` in shared_split_e2e.rs.
use anyhow::{bail, ensure, Context, Result};
use dinero_sv2_codec::{
    decode_job_height, decode_open_standard_mining_channel_success, decode_submit_shares_error,
    encode_open_standard_mining_channel, encode_setup_connection, encode_submit_shares,
    sv2::{
        decode_immutable_coinbase, encode_set_reward_mode, FLAG_IMMUTABLE_SOLO, FLAG_JOB_HEIGHT,
    },
};
use dinero_sv2_common::{
    sha256d, HeaderAssembly, NewTemplateDinero, OpenStandardMiningChannel, SetRewardMode,
    SetupConnection, SubmitSharesDinero, PROTOCOL_MINING, PROTOCOL_VERSION,
};
use dinero_sv2_pool::target::{compact_to_target, hash_meets_target};
use dinero_sv2_transport::*;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const BITS: u32 = 0x207f_ffff;
const REWARD: u64 = 100_0000_0000;

/// What the node knows and how it behaves right now.
struct Node {
    height: u64,
    allowance: f64,
    refilled: Instant,
    working: usize,
    /// Refuse every per-miner job while set, as a busy node does.
    hold_miner_jobs: bool,
    /// The same for this many further per-miner jobs.
    refuse_miner_jobs: u32,
    /// Every poll fails while set.
    fail_polls: bool,
    /// This many further per-miner jobs fail for another reason.
    fail_miner_jobs: u32,
    /// Hang up on this many further per-miner jobs without an answer.
    hang_up_on_miner_jobs: u32,
    miner_job_takes: Duration,
    /// How long the node checks a block that is handed in.
    block_takes: Duration,
    blocks_handed_in: u64,
    base_jobs_built: u64,
    miner_jobs_asked: u64,
    miner_jobs_refused: u64,
    miner_jobs_built: u64,
    others_refused: u64,
}

impl Node {
    fn tip(&self) -> [u8; 32] {
        sha256d(&self.height.to_le_bytes())
    }

    /// The real node's rule (`HttpRpcServer::checkRpcRate`).
    fn admit(&mut self) -> bool {
        let now = Instant::now();
        let gained = now.duration_since(self.refilled).as_secs_f64() * 50.0;
        self.allowance = (self.allowance + gained).min(100.0);
        self.refilled = now;
        if self.allowance >= 1.0 {
            self.allowance -= 1.0;
            return true;
        }
        false
    }
}

fn job(node: &Node, params: &Value) -> Value {
    let mut outputs = Vec::new();
    let pool_script = [vec![0x51, 0x20], vec![0xFE; 32]].concat();
    match params["coinbase_outputs"].as_array() {
        Some(wanted) => {
            for output in wanted {
                outputs.push((
                    output["value_una"].as_u64().unwrap(),
                    hex::decode(output["script_pubkey_hex"].as_str().unwrap()).unwrap(),
                ));
            }
        }
        None => outputs.push((REWARD, pool_script)),
    }
    // The commitments a real coinbase carries.
    for tag in [b"DNRS\x02", b"DNRW\x01", b"DNRF\x01"] {
        outputs.push((0, [&[0x6a, 37], &tag[..], &[9; 32]].concat()));
    }
    let extranonce = params["coinbase_extranonce"].as_u64().unwrap_or(0) as u32;
    let mut coinbase = vec![1, 0, 0, 0, 0, 1, 1];
    coinbase.extend([0; 32]);
    coinbase.extend([0xff; 4]);
    coinbase.extend([9, 4]);
    coinbase.extend((node.height as u32 + 1).to_le_bytes());
    coinbase.extend(extranonce.to_le_bytes());
    coinbase.extend([0xff; 4]);
    coinbase.push(outputs.len() as u8);
    for (value, script) in outputs {
        coinbase.extend(value.to_le_bytes());
        coinbase.push(script.len() as u8);
        coinbase.extend(script);
    }
    coinbase.extend([1, 32]);
    coinbase.extend([0; 32]);
    coinbase.extend([0; 4]);

    let time = 1_800_000_000u64 + node.height * 60;
    let mut header = vec![1, 0, 0, 0];
    header.extend(node.tip());
    // The coinbase id leaves out the segwit marker and the witness.
    let end = coinbase.len();
    let stripped = [&coinbase[..4], &coinbase[6..end - 38], &coinbase[end - 4..]].concat();
    header.extend(sha256d(&stripped));
    header.extend([7; 32]);
    header.extend(time.to_le_bytes());
    header.extend(BITS.to_le_bytes());
    header.extend([0; 16]);
    let mut previous = node.tip();
    previous.reverse();
    let mut reply = json!({
        "profile": "orchard-v1",
        "job_id": format!("job-{}-{extranonce}", node.height),
        "height": node.height + 1,
        "prev_hash": hex::encode(previous),
        "header_hex": hex::encode(&header),
        "coinbase_hex": hex::encode(&coinbase),
        "coinbase_value_una": REWARD,
        "transaction_count": 1,
        "total_fees_una": 0,
        "min_time": time,
        "max_time": time + 7200,
    });
    if params["include_block"].as_bool() == Some(true) {
        let block = [header, vec![1], coinbase].concat();
        reply["block_hex"] = json!(hex::encode(block));
        reply["coinbase_merkle_path"] = json!([]);
    }
    reply
}

async fn answer(stream: &mut TcpStream, status: &str, body: Value) {
    let body = body.to_string();
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve(mut stream: TcpStream, node: Arc<Mutex<Node>>) {
    let admitted = node.lock().unwrap().admit();
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let request: Value = loop {
        let Ok(count @ 1..) = stream.read(&mut buffer).await else {
            return;
        };
        bytes.extend_from_slice(&buffer[..count]);
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        if let Ok(request) = serde_json::from_slice(&bytes[end + 4..]) {
            break request;
        }
    };
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    let params = request["params"].clone();
    let miner_job = method == "mining.getjob" && params["base_job_id"].is_string();
    if miner_job && node.lock().unwrap().hang_up_on_miner_jobs > 0 {
        node.lock().unwrap().hang_up_on_miner_jobs -= 1;
        return;
    }
    let refusal = {
        let mut node = node.lock().unwrap();
        let refusal = if !admitted {
            Some((
                "429 Too Many Requests",
                -32000,
                "Rate limit exceeded. Try again shortly.",
            ))
        } else if node.working >= 64
            || (miner_job && (node.hold_miner_jobs || node.refuse_miner_jobs > 0))
        {
            Some((
                "503 Service Unavailable",
                -32603,
                "RPC server busy: too many concurrent requests",
            ))
        } else {
            node.working += 1;
            None
        };
        if refusal.is_some() {
            if miner_job {
                node.refuse_miner_jobs = node.refuse_miner_jobs.saturating_sub(1);
                node.miner_jobs_refused += 1;
            } else {
                node.others_refused += 1;
            }
        }
        refusal
    };
    if let Some((status, code, message)) = refusal {
        return answer(
            &mut stream,
            status,
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": message}}),
        )
        .await;
    }
    let takes = {
        let mut node = node.lock().unwrap();
        node.miner_jobs_asked += u64::from(miner_job);
        node.blocks_handed_in += u64::from(method == "submitblock");
        match method.as_str() {
            "submitblock" => node.block_takes,
            _ if miner_job => node.miner_job_takes,
            _ => Duration::ZERO,
        }
    };
    tokio::time::sleep(takes).await;
    let result = {
        let mut node = node.lock().unwrap();
        node.working -= 1;
        let mut tip = node.tip();
        tip.reverse();
        let tip = hex::encode(tip);
        match method.as_str() {
            "getblockchaininfo" if node.fail_polls => json!({"error": "not now"}),
            "getblockchaininfo" => json!({
                "blocks": node.height, "headers": node.height, "bestblockhash": tip,
                "chainwork": format!("0x{:x}", node.height), "initialblockdownload": false,
            }),
            "getblocktemplate" => json!({
                "profile": "orchard-v1", "height": node.height + 1, "previousblockhash": tip,
            }),
            "mining.getjob" if miner_job && node.fail_miner_jobs > 0 => {
                node.fail_miner_jobs -= 1;
                json!({"error": "Selected Orchard mining construction unavailable"})
            }
            "mining.getjob" => {
                if miner_job {
                    node.miner_jobs_built += 1;
                } else {
                    node.base_jobs_built += 1;
                }
                job(&node, &params)
            }
            "submitblock" => {
                node.height += 1;
                json!({})
            }
            _ => json!({"error": format!("unexpected request {method}")}),
        }
    };
    answer(
        &mut stream,
        "200 OK",
        json!({"jsonrpc": "1.0", "id": 0, "result": result, "error": null}),
    )
    .await;
}

async fn start_node() -> Result<(Arc<Mutex<Node>>, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let node = Arc::new(Mutex::new(Node {
        height: 1000,
        allowance: 100.0,
        refilled: Instant::now(),
        working: 0,
        hold_miner_jobs: false,
        refuse_miner_jobs: 0,
        fail_polls: false,
        fail_miner_jobs: 0,
        hang_up_on_miner_jobs: 0,
        miner_job_takes: Duration::from_millis(20),
        block_takes: Duration::ZERO,
        blocks_handed_in: 0,
        base_jobs_built: 0,
        miner_jobs_asked: 0,
        miner_jobs_refused: 0,
        miner_jobs_built: 0,
        others_refused: 0,
    }));
    let shared = node.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, shared.clone()));
        }
    });
    Ok((node, url))
}

struct Pool {
    child: Child,
    bind: SocketAddr,
    dir: tempfile::TempDir,
}

impl Pool {
    async fn start(node: &str, refresh_same_tip_secs: u64) -> Result<Self> {
        Self::start_with_open_files(node, refresh_same_tip_secs, 4096).await
    }

    async fn start_with_open_files(
        node: &str,
        refresh_same_tip_secs: u64,
        open_files: u32,
    ) -> Result<Self> {
        // Another program may take the free port before the pool does.
        for _ in 0..4 {
            match Self::try_start(node, refresh_same_tip_secs, open_files).await {
                Err(error) if error.to_string().contains("binding") => {}
                started => return started,
            }
        }
        Self::try_start(node, refresh_same_tip_secs, open_files).await
    }

    async fn try_start(node: &str, refresh_same_tip_secs: u64, open_files: u32) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        // Ask the system for a free port, then hand it to the pool. The
        // system may name the same one again before the pool has taken it.
        static TAKEN: Mutex<Vec<u16>> = Mutex::new(Vec::new());
        let bind = loop {
            let free = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
            let mut taken = TAKEN.lock().unwrap();
            if !taken.contains(&free.port()) {
                taken.push(free.port());
                break free;
            }
        };
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("ulimit -n {open_files}; exec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_dinero-sv2-pool"))
            .args(["--ops-bind=", "--rpc-user", "u", "--rpc-password", "p"])
            .args(["--rpc-url", node, "--bind", &bind.to_string()])
            .args(["--payout-address", "rdin-test"])
            .args(["--vardiff-target-seconds", "0", "--share-leading-bits", "0"])
            .arg("--refresh-same-tip-secs")
            .arg(refresh_same_tip_secs.to_string())
            .arg("--pplns-journal")
            .arg(dir.path().join("pplns.jsonl"))
            .arg("--tp-key")
            .arg(dir.path().join("pool.key"))
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.path().join("log"))?)
            .spawn()?;
        let mut pool = Self { child, bind, dir };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !pool.log().contains("listening") {
            ensure!(
                Instant::now() < deadline && pool.child.try_wait()?.is_none(),
                "pool did not start: {}",
                pool.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(pool)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Shown by the test runner only when a test fails.
        for line in self
            .log()
            .lines()
            .filter(|line| line.contains("WARN") || line.contains("Error"))
            .take(20)
        {
            println!("pool: {line}");
        }
    }
}

struct Miner {
    session: NoiseSession<TcpStream>,
    channel: u32,
    payout_script: Vec<u8>,
    job: Option<NewTemplateDinero>,
    /// The last job pays this miner alone.
    own_coinbase: bool,
    sequence: u32,
}

impl Miner {
    /// A miner that shares its rewards.
    async fn connect(pool: SocketAddr, number: u32) -> Result<Self> {
        Self::open(pool, number, 1).await
    }

    async fn open(pool: SocketAddr, number: u32, mode: u8) -> Result<Self> {
        let line = TcpStream::connect(pool).await.context("connecting")?;
        Self::open_on(line, number, mode).await
    }

    async fn open_on(line: TcpStream, number: u32, mode: u8) -> Result<Self> {
        let mut session = NoiseSession::initiate_nx(line, None)
            .await
            .context("first encrypted messages")?;
        let setup = SetupConnection {
            protocol: PROTOCOL_MINING,
            min_version: PROTOCOL_VERSION,
            max_version: PROTOCOL_VERSION,
            flags: FLAG_JOB_HEIGHT | FLAG_IMMUTABLE_SOLO,
            user_agent: b"many-miners".to_vec(),
        };
        session
            .write_frame(MSG_SETUP_CONNECTION, &encode_setup_connection(&setup)?)
            .await?;
        let reply = session.read_frame().await?.context("closed at setup")?;
        ensure!(
            reply.msg_type == MSG_SETUP_CONNECTION_SUCCESS,
            "setup refused"
        );
        let open = OpenStandardMiningChannel {
            request_id: number,
            user_identity: format!("miner-{number}").into_bytes(),
            nominal_hash_rate_bits: f32::to_bits(1_000_000.0),
            max_target: [0xff; 32],
        };
        session
            .write_frame(
                MSG_OPEN_STANDARD_MINING_CHANNEL,
                &encode_open_standard_mining_channel(&open)?,
            )
            .await?;
        let reply = session.read_frame().await?.context("closed at open")?;
        ensure!(
            reply.msg_type == MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
            "channel refused"
        );
        let channel = decode_open_standard_mining_channel_success(&reply.payload)?.channel_id;
        let mut miner = Self {
            session,
            channel,
            payout_script: [vec![0x51, 0x20], sha256d(&number.to_le_bytes()).to_vec()].concat(),
            job: None,
            own_coinbase: false,
            sequence: 0,
        };
        miner.choose(mode).await?;
        Ok(miner)
    }

    /// 0 = mine alone, 1 = share the rewards.
    async fn choose(&mut self, mode: u8) -> Result<()> {
        let choice = SetRewardMode {
            channel_id: self.channel,
            mode,
            payout_script: self.payout_script.clone(),
        };
        self.session
            .write_frame(MSG_SET_REWARD_MODE, &encode_set_reward_mode(&choice)?)
            .await?;
        Ok(())
    }

    async fn next_job(&mut self) -> Result<NewTemplateDinero> {
        loop {
            let frame = self.session.read_frame().await?.context("pool closed")?;
            if let Some(job) = self.take_job(&frame)? {
                return Ok(job);
            }
        }
    }

    fn take_job(&mut self, frame: &Frame) -> Result<Option<NewTemplateDinero>> {
        match frame.msg_type {
            MSG_IMMUTABLE_COINBASE => {
                let proof = decode_immutable_coinbase(&frame.payload)?;
                let paid: Vec<_> = proof
                    .outputs
                    .iter()
                    .filter(|output| output.value_una > 0)
                    .collect();
                ensure!(
                    paid.len() == 1
                        && paid[0].script_pubkey == self.payout_script
                        && paid[0].value_una == REWARD,
                    "solo work does not pay this miner"
                );
                self.own_coinbase = true;
                self.job = None;
                Ok(None)
            }
            MSG_NEW_MINING_JOB => {
                let (job, _) = decode_job_height(&frame.payload, true)?;
                // The proof comes right before the job it belongs to.
                self.own_coinbase &= self.job.is_none();
                self.job = Some(job.clone());
                Ok(Some(job))
            }
            _ => Ok(None),
        }
    }

    /// Send one share that is, or is not, a block.
    async fn send_share(&mut self, nonce: &mut u32, block: bool) -> Result<()> {
        let job = self.job.clone().context("no work yet")?;
        self.sequence += 1;
        let share = loop {
            let share = SubmitSharesDinero {
                channel_id: self.channel,
                sequence_number: self.sequence,
                job_id: job.template_id as u32,
                nonce: *nonce,
                timestamp: job.timestamp,
                version: job.version,
            };
            *nonce += 1;
            if hash_meets_target(
                &HeaderAssembly::hash(&job, &share),
                &compact_to_target(BITS),
            ) == block
            {
                break share;
            }
        };
        self.session
            .write_frame(MSG_SUBMIT_SHARES_STANDARD, &encode_submit_shares(&share))
            .await
    }

    /// One share that is not a block. Returns the pool's verdict.
    async fn share(&mut self, nonce: &mut u32) -> Result<()> {
        self.send_share(nonce, false).await?;
        loop {
            let frame = self.session.read_frame().await?.context("pool closed")?;
            match frame.msg_type {
                MSG_SUBMIT_SHARES_SUCCESS => return Ok(()),
                MSG_SUBMIT_SHARES_ERROR => bail!(
                    "share refused: {}",
                    String::from_utf8_lossy(
                        &decode_submit_shares_error(&frame.payload)?.error_code
                    )
                ),
                _ => {
                    self.take_job(&frame)?;
                }
            }
        }
    }
}

/// Wait until every miner has work on `parent`; returns the longest wait.
async fn all_have_work(
    miners: Vec<Miner>,
    parent: [u8; 32],
    since: Instant,
) -> Result<(Vec<Miner>, Duration)> {
    let count = miners.len();
    let mut waiting = tokio::task::JoinSet::new();
    for mut miner in miners {
        waiting.spawn(async move {
            while miner.job.as_ref().map(|job| job.prev_block_hash) != Some(parent) {
                miner.next_job().await?;
            }
            Ok::<_, anyhow::Error>((miner, since.elapsed()))
        });
    }
    let mut ready = Vec::new();
    let mut longest = Duration::ZERO;
    while ready.len() < count {
        let next = tokio::time::timeout(Duration::from_secs(40), waiting.join_next()).await;
        let Ok(Some(done)) = next else {
            bail!("{} of {count} miners got no work", count - ready.len());
        };
        let (miner, wait) = done??;
        longest = longest.max(wait);
        ready.push(miner);
    }
    Ok((ready, longest))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_miner_gets_work_for_a_new_block_within_the_nodes_limits() -> Result<()> {
    const MINERS: u32 = 150;
    let (node, url) = start_node().await?;
    // New weights every second: a refresh may not push back the miners that
    // still wait for work.
    let pool = Pool::start(&url, 1).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Another program on the same computer asks the same node a little.
    let (address, asks) = (
        url["http://".len()..].to_owned(),
        Duration::from_millis(150),
    );
    let neighbour = tokio::spawn(async move {
        let body = r#"{"id":0,"method":"getblockchaininfo","params":[]}"#;
        let request = format!(
            "POST / HTTP/1.1\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        loop {
            tokio::time::sleep(asks).await;
            if let Ok(mut stream) = TcpStream::connect(&address).await {
                let _ = stream.write_all(request.as_bytes()).await;
                let _ = stream.read_to_end(&mut Vec::new()).await;
            }
        }
    });

    // All at once, as after a restart of the pool.
    let began = Instant::now();
    let mut connecting = tokio::task::JoinSet::new();
    for number in 0..MINERS {
        if number == 100 {
            // macOS queues only 128 connections and breaks the others.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        connecting.spawn(Miner::connect(pool.bind, number));
    }
    let mut miners = Vec::new();
    while let Some(miner) = connecting.join_next().await {
        miners.push(miner??);
    }
    let parent = node.lock().unwrap().tip();
    let (mut miners, longest) = all_have_work(miners, parent, began).await?;
    eprintln!("first work: last miner after {longest:?}");
    ensure!(
        longest < Duration::from_secs(8),
        "a miner waited {longest:?} for its first work"
    );

    for _ in 0..2 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let parent = {
            let mut node = node.lock().unwrap();
            node.height += 1;
            node.tip()
        };
        let longest;
        (miners, longest) = all_have_work(miners, parent, Instant::now()).await?;
        eprintln!("new block: last miner after {longest:?}");
        ensure!(
            longest < Duration::from_secs(8),
            "a miner waited {longest:?} for work on a new block"
        );
        let mut roots: Vec<_> = miners
            .iter()
            .map(|miner| miner.job.as_ref().unwrap().merkle_root)
            .collect();
        roots.sort();
        roots.dedup();
        ensure!(roots.len() == miners.len(), "two miners share one header");
    }
    neighbour.abort();
    let log = pool.log();
    ensure!(
        !log.contains("no mining-safe backend"),
        "a refused poll paused every miner"
    );
    let node = node.lock().unwrap();
    eprintln!(
        "node: {} miner jobs built, {} refused, {} other requests refused",
        node.miner_jobs_built, node.miner_jobs_refused, node.others_refused
    );
    ensure!(
        node.others_refused == 0,
        "the pool used up the node's allowance for everybody else"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shares_keep_counting_while_the_next_work_is_delayed() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 1).await?;
    let mut miner = Miner::connect(pool.bind, 1).await?;
    let first = tokio::time::timeout(Duration::from_secs(10), miner.next_job())
        .await
        .context("no first work")??;

    // The node turns busy: the next refresh cannot be built for a while.
    node.lock().unwrap().hold_miner_jobs = true;
    let refused = |node: &Arc<Mutex<Node>>| node.lock().unwrap().miner_jobs_refused;
    let deadline = Instant::now() + Duration::from_secs(10);
    while refused(&node) == 0 {
        ensure!(Instant::now() < deadline, "no refresh was attempted");
        // Take any work that was already on its way.
        let _ = tokio::time::timeout(Duration::from_millis(50), miner.next_job()).await;
    }
    let held = miner.job.clone().unwrap();
    let mut nonce = 0;
    for _ in 0..5 {
        tokio::time::timeout(Duration::from_secs(1), miner.share(&mut nonce))
            .await
            .context("a share got no answer while new work was delayed")??;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    ensure!(
        miner.job.as_ref().unwrap().template_id == held.template_id,
        "work arrived although the node refused to build it"
    );
    ensure!(
        refused(&node) >= 2,
        "the pool did not ask again after a refusal"
    );

    // Free again: the delayed work arrives without waiting for a new block.
    node.lock().unwrap().hold_miner_jobs = false;
    let next = tokio::time::timeout(Duration::from_secs(3), miner.next_job())
        .await
        .context("the delayed work never arrived")??;
    ensure!(next.template_id > first.template_id, "old work sent again");
    miner.share(&mut nonce).await?;
    Ok(())
}

/// The node may take its time to check a found block. Everybody mines on
/// meanwhile, the miner that found it included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handing_in_a_block_holds_up_nobody() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 1).await?;
    let mut finder = Miner::connect(pool.bind, 1).await?;
    let mut other = Miner::connect(pool.bind, 2).await?;
    for miner in [&mut finder, &mut other] {
        tokio::time::timeout(Duration::from_secs(10), miner.next_job()).await??;
    }
    let asked = {
        let mut node = node.lock().unwrap();
        node.miner_job_takes = Duration::from_millis(600);
        node.block_takes = Duration::from_secs(8);
        node.miner_jobs_asked
    };
    // Both have their next work under way: now one of them finds a block.
    let deadline = Instant::now() + Duration::from_secs(10);
    while node.lock().unwrap().miner_jobs_asked < asked + 2 {
        ensure!(Instant::now() < deadline, "no refresh was attempted");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    finder.send_share(&mut 0, true).await?;
    while node.lock().unwrap().blocks_handed_in == 0 {
        ensure!(Instant::now() < deadline, "the block was not handed in");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut nonce = 1_000_000;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(1), finder.share(&mut nonce))
            .await
            .context("the finder is cut off while its block is handed in")?
        {
            // The first answer is the one for the block.
            Err(error) if !error.to_string().contains("stale-share") => return Err(error),
            _ => {}
        }
    }

    let mut refreshed = 0;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while other.next_job().await.is_ok() {
            refreshed += 1;
        }
    })
    .await;
    ensure!(
        node.lock().unwrap().height == 1000,
        "the block was finished too early, so nothing was tested"
    );
    ensure!(
        refreshed >= 3,
        "the other miner got new work only {refreshed} time(s) in five seconds"
    );
    Ok(())
}

/// A miner that finds a block may be gone before it gets its answer. The block
/// is as good as any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_counts_even_if_its_finder_is_gone() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 600).await?;
    let handed_in = || node.lock().unwrap().blocks_handed_in;
    for number in 1..=16 {
        let line = TcpStream::connect(pool.bind).await?;
        // Closing breaks the line off at once instead of saying goodbye.
        #[allow(deprecated)]
        line.set_linger(Some(Duration::ZERO))?;
        // What the system still holds back is lost then, so let it hold nothing.
        line.set_nodelay(true)?;
        let mut miner = Miner::open_on(line, number, 1).await?;
        let parent = node.lock().unwrap().tip();
        tokio::time::timeout(Duration::from_secs(10), async {
            while miner.next_job().await?.prev_block_hash != parent {}
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("no work")??;
        let before = handed_in();
        miner.send_share(&mut (number * 1000), true).await?;
        // Gone before the answer, but if possible not before the share is read.
        tokio::time::sleep(Duration::from_millis(u64::from(number % 4))).await;
        drop(miner);
        let deadline = Instant::now() + Duration::from_millis(400);
        while handed_in() == before && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let accepted = pool.log().matches("accepted shared share").count() as u64;
    ensure!(accepted >= 4, "only {accepted} of 16 shares arrived");
    ensure!(
        handed_in() == accepted,
        "{} of {accepted} blocks were thrown away with their finders",
        accepted - handed_in()
    );
    Ok(())
}

/// New work for everybody normally waits until nobody is left in the queue.
/// Somebody who is always waiting must not put it off for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_comes_even_if_the_queue_never_empties() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 1).await?;
    let mut miner = Miner::connect(pool.bind, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), miner.next_job()).await??;
    node.lock().unwrap().hold_miner_jobs = true;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = node.lock().unwrap().base_jobs_built;
    tokio::time::sleep(Duration::from_secs(3)).await;
    ensure!(
        node.lock().unwrap().base_jobs_built == before,
        "the refresh did not wait for the queue"
    );
    tokio::time::sleep(Duration::from_secs(8)).await;
    ensure!(
        node.lock().unwrap().base_jobs_built > before,
        "no refresh in fourteen seconds"
    );
    Ok(())
}

/// Shared work from before a spell of solo mining is not worth anything on the
/// block after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_shared_work_earns_nothing_after_a_spell_of_solo_mining() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 600).await?;
    let mut miner = Miner::connect(pool.bind, 1).await?;
    let within = Duration::from_secs(5);
    let old = tokio::time::timeout(within, miner.next_job()).await??;
    miner.choose(0).await?;
    tokio::time::timeout(within, miner.next_job()).await??;
    let parent = {
        let mut node = node.lock().unwrap();
        node.height += 1;
        node.tip()
    };
    while tokio::time::timeout(within, miner.next_job())
        .await??
        .prev_block_hash
        != parent
    {}
    node.lock().unwrap().hold_miner_jobs = true;
    miner.choose(1).await?;
    miner.job = Some(old);
    let answer = tokio::time::timeout(within, miner.share(&mut 0)).await?;
    ensure!(answer.is_err(), "a share for the block before was credited");
    Ok(())
}

/// The node fails for a moment while a solo miner still waits for its first
/// work, and comes back with the same template as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_solo_miner_is_not_forgotten_when_the_node_fails_for_a_moment() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 600).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    node.lock().unwrap().hold_miner_jobs = true;
    let mut miner = Miner::open(pool.bind, 1, 0).await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while node.lock().unwrap().miner_jobs_refused == 0 {
        ensure!(Instant::now() < deadline, "no work was asked for");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    node.lock().unwrap().fail_polls = true;
    while !pool.log().contains("no mining-safe backend") {
        ensure!(Instant::now() < deadline, "the failure went unnoticed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let mut node = node.lock().unwrap();
        node.fail_polls = false;
        node.hold_miner_jobs = false;
    }
    tokio::time::timeout(Duration::from_secs(8), miner.next_job())
        .await
        .context("the waiting miner was forgotten")??;
    miner.share(&mut 0).await?;
    Ok(())
}

/// Nobody waits any more for the work of a miner that left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_for_a_miner_that_left_is_no_longer_asked_for() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 1).await?;
    let mut miner = Miner::connect(pool.bind, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), miner.next_job()).await??;
    node.lock().unwrap().hold_miner_jobs = true;
    let refused = || node.lock().unwrap().miner_jobs_refused;
    let deadline = Instant::now() + Duration::from_secs(10);
    while refused() < 2 {
        ensure!(Instant::now() < deadline, "the pool does not ask again");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(miner);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after_leaving = refused();
    tokio::time::sleep(Duration::from_secs(2)).await;
    ensure!(
        refused() == after_leaving,
        "the pool still asks for a miner that left"
    );
    Ok(())
}

/// A miner whose work could not be built has nothing to do. The node is asked
/// again soon, not only when there is new work for everybody.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_miner_gets_work_soon_after_a_failed_try() -> Result<()> {
    let (node, url) = start_node().await?;
    // No refresh in reach.
    let pool = Pool::start(&url, 600).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    for (number, mode, fail, hang_up, refuse) in [
        (1, 0, 1, 0, 0),
        (2, 1, 1, 0, 0),
        (3, 0, 0, 2, 0),
        (4, 1, 0, 2, 0),
        (5, 1, 0, 0, 3),
    ] {
        {
            let mut node = node.lock().unwrap();
            node.fail_miner_jobs = fail;
            node.hang_up_on_miner_jobs = hang_up;
            node.refuse_miner_jobs = refuse;
        }
        let began = Instant::now();
        let mut miner = Miner::open(pool.bind, number, mode).await?;
        tokio::time::timeout(Duration::from_secs(8), miner.next_job())
            .await
            .with_context(|| format!("miner {number} got no work after a failed try"))??;
        ensure!(
            began.elapsed() < Duration::from_secs(2),
            "miner {number} waited {:?}",
            began.elapsed()
        );
        ensure!(miner.own_coinbase == (mode == 0), "the wrong kind of work");
        {
            let node = node.lock().unwrap();
            ensure!(
                node.fail_miner_jobs + node.hang_up_on_miner_jobs + node.refuse_miner_jobs == 0,
                "no try failed, so nothing was tested"
            );
        }
        miner.share(&mut 0).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_between_shared_and_solo_brings_matching_work_at_once() -> Result<()> {
    let (_node, url) = start_node().await?;
    // No refresh in reach: only the change itself can bring new work.
    let pool = Pool::start(&url, 600).await?;
    let mut miner = Miner::connect(pool.bind, 1).await?;
    let within = Duration::from_secs(3);
    tokio::time::timeout(Duration::from_secs(10), miner.next_job()).await??;
    ensure!(
        !miner.own_coinbase,
        "shared work was announced as solo work"
    );
    miner.share(&mut 0).await?;
    for (mode, solo) in [(0, true), (1, false), (0, true)] {
        miner.choose(mode).await?;
        tokio::time::timeout(within, miner.next_job())
            .await
            .with_context(|| format!("no work after choosing mode {mode}"))??;
        ensure!(miner.own_coinbase == solo, "work does not match the choice");
        // Each kind of work has its own header, so these are new shares.
        miner.share(&mut 1000).await.or_else(|error| {
            // Going back to a kind repeats its header.
            if error.to_string().contains("duplicate") {
                Ok(())
            } else {
                Err(error)
            }
        })?;
    }
    Ok(())
}

/// A line that delivers one byte at a time, so that new work regularly arrives
/// while a share is still on its way in.
async fn slow_line(pool: SocketAddr) -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let far = TcpStream::connect(pool).await.unwrap();
            let _ = far.set_nodelay(true);
            let (mut from_miner, mut to_miner) = near.into_split();
            let (mut from_pool, mut to_pool) = far.into_split();
            tokio::spawn(async move {
                let mut byte = [0u8; 1];
                while matches!(from_miner.read(&mut byte).await, Ok(1)) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    if to_pool.write_all(&byte).await.is_err() {
                        return;
                    }
                }
            });
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut from_pool, &mut to_miner).await;
            });
        }
    });
    Ok(address)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_work_does_not_break_a_share_that_is_still_arriving() -> Result<()> {
    let (node, url) = start_node().await?;
    let pool = Pool::start(&url, 1).await?;
    let mut miner = Miner::connect(slow_line(pool.bind).await?, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), miner.next_job()).await??;
    let first = miner.job.clone().unwrap().template_id;
    let mut nonce = 0;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut parent = node.lock().unwrap().tip();
    let mut accepted = 0;
    while Instant::now() < deadline {
        // A pool that lost its place in the stream may also just fall silent.
        let answer = tokio::time::timeout(Duration::from_secs(3), miner.share(&mut nonce))
            .await
            .unwrap_or_else(|_| bail!("the pool no longer answers"));
        match answer {
            Ok(()) => accepted += 1,
            // The share was for the work before this one.
            Err(error) if error.to_string().contains("stale-share") => {}
            Err(error) => return Err(error.context(format!("after {accepted} shares"))),
        }
        let job = miner.job.as_ref().unwrap();
        if job.prev_block_hash == parent && accepted % 10 == 0 {
            let mut node = node.lock().unwrap();
            node.height += 1;
            parent = node.tip();
        }
    }
    let last = miner.job.unwrap().template_id;
    ensure!(accepted >= 30, "only {accepted} shares were accepted");
    ensure!(last >= first + 4, "too little new work to test anything");
    Ok(())
}

/// Connections that say nothing are closed after a while, and the pool keeps
/// working for everybody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_connections_are_closed_while_the_pool_keeps_running() -> Result<()> {
    let (_node, url) = start_node().await?;
    let mut pool = Pool::start_with_open_files(&url, 15, 64).await?;
    let mut silent = Vec::new();
    for _ in 0..90 {
        silent.push(TcpStream::connect(pool.bind).await?);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    if let Some(status) = pool.child.try_wait()? {
        bail!("the pool stopped ({status})");
    }
    // One that gets past the encryption and then falls silent.
    drop(silent.split_off(20));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut greeted = NoiseSession::initiate_nx(TcpStream::connect(pool.bind).await?, None).await?;

    let closed = tokio::time::timeout(Duration::from_secs(20), async {
        for line in &mut silent {
            let mut byte = [0u8; 1];
            let _ = line.read(&mut byte).await;
        }
        let _ = greeted.read_frame().await;
    });
    closed.await.context("silent connections stay open")?;

    let mut miner = Miner::connect(pool.bind, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), miner.next_job())
        .await
        .context("no work after the silent connections were gone")??;
    Ok(())
}
