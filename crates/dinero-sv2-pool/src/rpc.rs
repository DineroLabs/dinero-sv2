//! JSON-RPC client for dinerod (pool side).
//!
//! Mirrors `dinero-tp::rpc` and adds [`submit_block`]. Kept local to
//! the pool crate until a third consumer appears and earns a shared
//! `dinero-sv2-rpc` crate.

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::pace::Pace;

/// The node refused a request before looking at it: too many at once (503) or
/// too many per second (429). Nothing was done, so asking again is safe for
/// every request, a found block included.
#[derive(Debug, thiserror::Error)]
#[error("node is busy (rpc {method}: {reason})")]
pub struct NodeBusy {
    method: String,
    reason: String,
}

/// True when the connection failed or broke off. A request that ran into its
/// time limit does not count: the node may still be working on it.
pub fn connection_lost(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(|cause| {
            !cause.is_timeout() && (cause.is_request() || cause.is_body() || cause.is_decode())
        })
}

/// The same without a node that is not there at all.
fn connection_broke_off(error: &anyhow::Error) -> bool {
    connection_lost(error)
        && !error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
            .any(reqwest::Error::is_connect)
}

/// How to authenticate against dinerod.
#[derive(Clone, Debug)]
pub enum Auth {
    /// Path to dinerod's `.cookie` file.
    Cookie(String),
    /// Explicit user + password (`rpcuser` / `rpcpassword`).
    UserPass(String, String),
}

impl Auth {
    fn to_header(&self) -> Result<String> {
        let user_pass = match self {
            Auth::Cookie(p) => std::fs::read_to_string(Path::new(p))
                .with_context(|| format!("reading cookie {p}"))?
                .trim()
                .to_string(),
            Auth::UserPass(u, p) => format!("{u}:{p}"),
        };
        Ok(format!("Basic {}", B64.encode(user_pass)))
    }
}

/// Dinerod JSON-RPC client.
#[derive(Clone)]
pub struct RpcClient {
    http: Client,
    url: String,
    auth_header: String,
    timeout: Duration,
    miner_jobs: Arc<Pace>,
}

#[derive(Serialize)]
struct Request<'a, T: Serialize> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: T,
}

/// Outcome of `submitblock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitBlockResult {
    /// Block accepted by dinerod (result was null).
    Accepted,
    /// Block rejected with a string reason from dinerod.
    Rejected(String),
}

impl RpcClient {
    fn without_embedded_error(method: &str, value: Value) -> Result<Value> {
        if let Some(error) = value
            .as_object()
            .and_then(|object| object.get("error"))
            .filter(|error| !error.is_null())
        {
            return Err(anyhow!("rpc {method} error: {error}"));
        }
        Ok(value)
    }

    /// Build a new JSON-RPC client with the default 15s per-request
    /// timeout (right for the pool's own steady-state calls).
    pub fn new(url: String, auth: Auth) -> Result<Self> {
        Self::with_timeout(url, auth, Duration::from_secs(15))
    }

    /// Build a new JSON-RPC client with a caller-chosen per-request
    /// timeout. Mainly for tests that issue calls slower than the
    /// pool's own steady-state 15s budget (e.g. large batched
    /// `generatetoaddress` calls against a regtest daemon).
    pub fn with_timeout(url: String, auth: Auth, timeout: Duration) -> Result<Self> {
        Ok(Self {
            http: Client::builder()
                .timeout(timeout)
                .build()
                .context("building reqwest client")?,
            url,
            auth_header: auth.to_header()?,
            timeout,
            miner_jobs: Arc::default(),
        })
    }

    /// Generic JSON-RPC call. Public mainly so integration tests can
    /// reach RPC methods the pool doesn't wrap natively.
    pub async fn call_raw(&self, method: &str, params: Value) -> Result<Value> {
        self.call(method, params).await
    }

    /// Work for one miner, built by the node. Waits for its turn and keeps
    /// asking a node that is busy or drops the connection: only an answer ends
    /// it, or the caller dropping it because newer work replaced this one.
    pub async fn miner_job(&self, params: Value) -> Result<Value> {
        let _waiting = self.miner_jobs.wait();
        loop {
            let turn = self.miner_jobs.turn().await;
            match self.call_once("mining.getjob", &params).await {
                Err(error) if error.is::<NodeBusy>() || connection_lost(&error) => {
                    drop(turn);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                answer => return answer,
            }
        }
    }

    /// Miners still waiting for this node to build their work.
    pub fn miner_jobs_waiting(&self) -> usize {
        self.miner_jobs.waiting()
    }

    /// One request that changes nothing in the node. Asked again when the
    /// connection breaks off, as a node with too many connections does it.
    async fn call<P: Serialize>(&self, method: &str, params: P) -> Result<Value> {
        for _ in 0..3 {
            match self.call_while_busy(method, &params).await {
                Err(error) if connection_broke_off(&error) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                answer => return answer,
            }
        }
        self.call_while_busy(method, &params).await
    }

    /// One request, repeated for up to its time limit while the node is busy.
    async fn call_while_busy<P: Serialize>(&self, method: &str, params: P) -> Result<Value> {
        let started = Instant::now();
        let mut pause = Duration::from_millis(50);
        loop {
            match self.call_once(method, &params).await {
                Err(error) if error.is::<NodeBusy>() && started.elapsed() < self.timeout => {
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(Duration::from_millis(400));
                }
                answer => return answer,
            }
        }
    }

    async fn call_once<P: Serialize>(&self, method: &str, params: P) -> Result<Value> {
        let req = Request {
            jsonrpc: "1.0",
            id: 0,
            method,
            params,
        };
        let resp = self
            .http
            .post(&self.url)
            .header("Authorization", &self.auth_header)
            .json(&req)
            .send()
            .await
            .with_context(|| format!("posting {method}"))?;
        if matches!(resp.status().as_u16(), 429 | 503) {
            let reason = resp.text().await.unwrap_or_default();
            return Err(NodeBusy {
                method: method.to_owned(),
                reason,
            }
            .into());
        }
        let body: Value = resp.json().await.context("decoding RPC JSON")?;
        if let Some(err) =
            body.get("error")
                .and_then(|e| if e.is_null() { None } else { Some(e.clone()) })
        {
            return Err(anyhow!("rpc {method} error: {err}"));
        }
        Ok(body.get("result").cloned().unwrap_or_else(|| body.clone()))
    }

    /// Human-readable endpoint used in health/failover logs.
    pub fn endpoint(&self) -> &str {
        &self.url
    }

    /// Chain identity, height, header height and cumulative work used by the
    /// backend selector. Selection is by validated chainwork, never node vote.
    pub async fn get_blockchain_info(&self) -> Result<Value> {
        let value = self
            .call("getblockchaininfo", serde_json::json!([]))
            .await?;
        Self::without_embedded_error("getblockchaininfo", value)
    }

    /// True when this daemon can read the supplied full block. Used to resolve
    /// the otherwise-ambiguous case where submitblock timed out after the daemon
    /// had already accepted and stored the block. Header-only knowledge is not
    /// sufficient evidence of block acceptance.
    pub async fn has_block(&self, display_hash: &str) -> bool {
        let value = match self
            .call("getblock", serde_json::json!([display_hash, 1]))
            .await
        {
            Ok(value) => value,
            Err(_) => return false,
        };
        let Ok(value) = Self::without_embedded_error("getblock", value) else {
            return false;
        };
        value
            .get("hash")
            .and_then(Value::as_str)
            .map(|hash| hash.eq_ignore_ascii_case(display_hash))
            .unwrap_or(false)
    }

    /// Current tip hash (display-order hex).
    pub async fn get_best_block_hash(&self) -> Result<String> {
        let v = self.call("getbestblockhash", serde_json::json!([])).await?;
        Ok(v.as_str().map(str::to_owned).unwrap_or_default())
    }

    /// Fetch a block template for the given payout address.
    pub async fn get_block_template(&self, address: &str) -> Result<Value> {
        let value = self
            .call(
                "getblocktemplate",
                serde_json::json!([{ "address": address, "capabilities":["orchard-immutable-jobs-v1"] }]),
            )
            .await?;
        Self::without_embedded_error("getblocktemplate", value)
    }

    /// Ask the daemon to rebuild every commitment for a reduced transaction set.
    /// The caller verifies that exclusions were honored by older backends.
    pub async fn get_block_template_excluding(
        &self,
        address: &str,
        txids: &[String],
    ) -> Result<Value> {
        let value = self
            .call(
                "getblocktemplate",
                serde_json::json!([{
                    "address": address, "exclude_txids": txids,
                }]),
            )
            .await?;
        Self::without_embedded_error("getblocktemplate", value)
    }

    /// Fetch the post-tip Utreexo forest state (forest roots + leaf
    /// count). This is the PRE-coinbase state for the next block —
    /// what JD miners need to locally recompute `utreexo_root` after
    /// they pick their own coinbase outputs.
    pub async fn get_utreexo_roots(&self) -> Result<Value> {
        self.call("getutreexoroots", serde_json::json!([])).await
    }

    /// Fetch complete, flat inclusion proofs via getproofupdates (1-100
    /// outpoints). Unlike getutxoproofs_batch, this endpoint includes the leaf
    /// hash needed to verify each proof against the template forest. Entries
    /// may fail individually; selection and exclusion are caller policy.
    pub async fn get_utxo_proof_updates(&self, outpoints: &[(String, u32)]) -> Result<Value> {
        anyhow::ensure!(
            (1..=100).contains(&outpoints.len()),
            "proof updates require 1-100 outpoints"
        );
        let arr: Vec<Value> = outpoints
            .iter()
            .map(|(txid, vout)| serde_json::json!({"txid": txid, "vout": vout}))
            .collect();
        let value = self
            .call("getproofupdates", serde_json::json!([{ "outpoints": arr }]))
            .await?;
        Self::without_embedded_error("getproofupdates", value)
    }

    /// Submit a serialized block (hex).
    ///
    /// Dinero's `submitblock` returns `null` on acceptance (BIP22) but
    /// some handlers in the daemon emit an empty object `{}` instead.
    /// Both are treated as success. Rejections always carry an
    /// `error` (and usually a `code`) field in the result object.
    pub async fn submit_block(&self, block_hex: &str) -> Result<SubmitBlockResult> {
        let v = self
            .call_while_busy("submitblock", serde_json::json!([block_hex]))
            .await?;
        if v.is_null() {
            return Ok(SubmitBlockResult::Accepted);
        }
        if let Some(s) = v.as_str() {
            return Ok(SubmitBlockResult::Rejected(s.to_string()));
        }
        if let Some(obj) = v.as_object() {
            let has_error = obj.get("error").map(|e| !e.is_null()).unwrap_or(false);
            let has_code = obj.get("code").map(|c| !c.is_null()).unwrap_or(false);
            if !has_error && !has_code {
                return Ok(SubmitBlockResult::Accepted);
            }
        }
        Ok(SubmitBlockResult::Rejected(v.to_string()))
    }
}
