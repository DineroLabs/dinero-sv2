//! Health-aware dinerod backend selection and block-submission fanout.
//!
//! There is deliberately no quorum: Dinero follows the valid chain with the
//! greatest cumulative proof of work. A backend must also successfully serve a
//! gated `getblocktemplate`, which rejects IBD, safe-mode and active/header-tip
//! mismatch states before the pool hands its work to miners.

use crate::rpc::{connection_lost, NodeBusy, RpcClient, SubmitBlockResult};
use anyhow::{anyhow, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendHealth {
    pub index: usize,
    pub endpoint: String,
    pub best_hash: String,
    pub blocks: u64,
    pub headers: u64,
    pub chainwork: String,
    pub initial_block_download: bool,
}

impl BackendHealth {
    fn from_rpc(index: usize, endpoint: String, value: &Value) -> Result<Self> {
        let chainwork = normalize_chainwork(
            value
                .get("chainwork")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .ok_or_else(|| anyhow!("backend {endpoint} returned invalid chainwork"))?;
        let best_hash = value
            .get("bestblockhash")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if best_hash.is_empty() {
            return Err(anyhow!("backend {endpoint} returned no bestblockhash"));
        }
        Ok(Self {
            index,
            endpoint,
            best_hash,
            blocks: value.get("blocks").and_then(Value::as_u64).unwrap_or(0),
            headers: value.get("headers").and_then(Value::as_u64).unwrap_or(0),
            chainwork,
            initial_block_download: value
                .get("initialblockdownload")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        })
    }
}

#[derive(Clone)]
pub struct BackendLease {
    pub client: Arc<RpcClient>,
    pub health: BackendHealth,
    pub epoch: u64,
    pub switched: bool,
}

struct SelectionState {
    active_index: Option<usize>,
    epoch: u64,
}

/// Outcome of offering a found block to [`BackendPool::submit_found_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockSubmission {
    /// The block was sent to the backends; this is their verdict.
    Submitted(SubmitBlockResult),
    /// The block was not sent: another block on the same parent is already
    /// in flight or already accepted, so this one could only be an orphan.
    Skipped(&'static str),
}

/// How many recently won parents to remember. Only the current tip's parent
/// matters in practice; a few more cover a burst of quick blocks.
const ACCEPTED_PARENTS_KEPT: usize = 16;

/// How long a found block is offered again to a node that is busy or drops the
/// connection without an answer. After that the next block is usually there.
const RESUBMIT_FOR: Duration = Duration::from_secs(60);

/// Parents with a block submission in flight, and parents a block of ours
/// was already accepted on, with the moment of that acceptance.
#[derive(Default)]
struct SubmitGate {
    selected_parent: Option<[u8; 32]>,
    in_flight: HashSet<[u8; 32]>,
    accepted: VecDeque<([u8; 32], Instant)>,
}

impl SubmitGate {
    fn won(&self, parent: &[u8; 32]) -> bool {
        self.accepted.iter().any(|(won, _)| won == parent)
    }
}

/// Holds a parent's in-flight slot; dropping it frees the slot even if the
/// submitting task is cancelled mid-request.
struct SubmitPermit<'a> {
    gate: &'a Mutex<SubmitGate>,
    parent: [u8; 32],
}

impl SubmitPermit<'_> {
    fn record_accepted(&self) {
        let mut gate = self.gate.lock().unwrap();
        if !gate.won(&self.parent) {
            if gate.accepted.len() == ACCEPTED_PARENTS_KEPT {
                gate.accepted.pop_front();
            }
            gate.accepted.push_back((self.parent, Instant::now()));
        }
    }
}

impl Drop for SubmitPermit<'_> {
    fn drop(&mut self) {
        self.gate.lock().unwrap().in_flight.remove(&self.parent);
    }
}

pub struct BackendPool {
    clients: Vec<Arc<RpcClient>>,
    selection: Mutex<SelectionState>,
    submit_gate: Mutex<SubmitGate>,
}

impl BackendPool {
    pub fn new(clients: Vec<Arc<RpcClient>>) -> Result<Self> {
        if clients.is_empty() {
            return Err(anyhow!("at least one dinerod RPC backend is required"));
        }
        Ok(Self {
            clients,
            selection: Mutex::new(SelectionState {
                active_index: None,
                epoch: 0,
            }),
            submit_gate: Mutex::new(SubmitGate::default()),
        })
    }

    pub fn len(&self) -> usize {
        self.clients.len()
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Probe every backend concurrently, require a mining-safe template, then
    /// select the greatest-work result. On equal work, retain the current
    /// backend to prevent oscillation; otherwise use stable CLI order.
    pub async fn select_template(&self, payout: &str) -> Result<(BackendLease, Value)> {
        let asked = Instant::now();
        let mut probes = JoinSet::new();
        for (index, client) in self.clients.iter().cloned().enumerate() {
            let payout = payout.to_owned();
            probes.spawn(async move {
                let info = client.get_blockchain_info().await?;
                let health = BackendHealth::from_rpc(index, client.endpoint().to_owned(), &info)?;
                if health.initial_block_download {
                    return Err(anyhow!("{} is in initial block download", health.endpoint));
                }
                // This RPC is the authoritative daemon safety gate. In
                // particular it rejects equal-height active/header hash splits.
                let template = client.get_block_template(&payout).await?;
                Ok::<_, anyhow::Error>((client, health, template))
            });
        }

        let mut ready = Vec::new();
        let mut errors = Vec::new();
        while let Some(result) = probes.join_next().await {
            match result {
                Ok(Ok(candidate)) => ready.push(candidate),
                Ok(Err(e)) => errors.push(e.to_string()),
                Err(e) => errors.push(format!("backend probe task failed: {e}")),
            }
        }
        if ready.is_empty() {
            return Err(anyhow!(
                "no mining-safe dinerod backend: {}",
                errors.join("; ")
            ));
        }

        let current = self
            .selection
            .lock()
            .expect("backend selection mutex")
            .active_index;
        let selected = choose_best_candidate(&ready, current);
        let (client, health, template) = ready.swap_remove(selected);

        let (epoch, switched) = {
            let mut state = self.selection.lock().expect("backend selection mutex");
            let switched = state.active_index != Some(health.index);
            if switched {
                state.epoch = state.epoch.wrapping_add(1).max(1);
                state.active_index = Some(health.index);
            }
            (state.epoch, switched)
        };

        // A parent which becomes selected again after a reorg starts a new
        // mining race. Remembering an earlier win must not suppress it forever.
        // The same holds for a parent that is still the tip in an answer the
        // node gave after the win: our block was undone between two polls.
        // Health hashes are display-order; header parents are raw-byte order.
        if let Ok(mut parent) = hex::decode(&health.best_hash) {
            if parent.len() == 32 {
                parent.reverse();
                let parent: [u8; 32] = parent.try_into().expect("checked parent length");
                let mut gate = self.submit_gate.lock().expect("submission gate mutex");
                let reselected = gate.selected_parent.replace(parent) != Some(parent);
                gate.accepted
                    .retain(|(won, at)| *won != parent || !(reselected || *at < asked));
            }
        }

        Ok((
            BackendLease {
                client,
                health,
                epoch,
                switched,
            },
            template,
        ))
    }

    /// Submit a block found by a miner, at most once per parent: while a
    /// block on the same parent is in flight, or after one was accepted,
    /// further candidates are skipped. A rejected or failed submission frees
    /// the parent so the next candidate may try.
    pub async fn submit_found_block(&self, block_hex: &str) -> Result<BlockSubmission> {
        let parent = block_parent(block_hex)?;
        let permit = {
            let mut gate = self.submit_gate.lock().unwrap();
            if gate.won(&parent) {
                return Ok(BlockSubmission::Skipped(
                    "a block on this parent was already accepted",
                ));
            }
            if !gate.in_flight.insert(parent) {
                return Ok(BlockSubmission::Skipped(
                    "a block on this parent is already being submitted",
                ));
            }
            SubmitPermit {
                gate: &self.submit_gate,
                parent,
            }
        };
        let result = self.submit_block(block_hex).await?;
        if result == SubmitBlockResult::Accepted {
            permit.record_accepted();
        }
        Ok(BlockSubmission::Submitted(result))
    }

    /// Submit to every configured backend concurrently. Any acceptance wins.
    /// A transport timeout is reconciled by querying the submitted block hash,
    /// eliminating the old "acceptance unknown" operational state.
    pub async fn submit_block(&self, block_hex: &str) -> Result<SubmitBlockResult> {
        let hash_candidates = block_hash_candidates(block_hex)?;
        let mut submits = JoinSet::new();
        for client in &self.clients {
            let client = Arc::clone(client);
            let block_hex = block_hex.to_owned();
            let hashes = hash_candidates.clone();
            submits.spawn(async move {
                let started = Instant::now();
                let mut lost_an_answer = false;
                loop {
                    let answer = client.submit_block(&block_hex).await;
                    match &answer {
                        Ok(SubmitBlockResult::Accepted) => return answer,
                        Ok(SubmitBlockResult::Rejected(_)) if !lost_an_answer => return answer,
                        // Without an answer the node may still have taken the
                        // block, and may then refuse our second copy of it.
                        _ => {}
                    }
                    for hash in &hashes {
                        if client.has_block(hash).await {
                            return Ok(SubmitBlockResult::Accepted);
                        }
                    }
                    let lost = answer.as_ref().is_err_and(connection_lost);
                    let busy = answer.as_ref().is_err_and(|error| error.is::<NodeBusy>());
                    if !(lost || busy) || started.elapsed() > RESUBMIT_FOR {
                        return answer;
                    }
                    lost_an_answer |= lost;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            });
        }

        let mut rejections = Vec::new();
        let mut errors = Vec::new();
        while let Some(result) = submits.join_next().await {
            match result {
                Ok(Ok(SubmitBlockResult::Accepted)) => {
                    // The others get it too, but nobody has to wait for them.
                    submits.detach_all();
                    return Ok(SubmitBlockResult::Accepted);
                }
                Ok(Ok(SubmitBlockResult::Rejected(reason))) => rejections.push(reason),
                Ok(Err(e)) => errors.push(e.to_string()),
                Err(e) => errors.push(format!("submit task failed: {e}")),
            }
        }
        if !rejections.is_empty() {
            return Ok(SubmitBlockResult::Rejected(rejections.join("; ")));
        }
        Err(anyhow!(
            "all block submissions failed: {}",
            errors.join("; ")
        ))
    }
}

fn normalize_chainwork(input: &str) -> Option<String> {
    // dinerod reports chainwork 0x-prefixed ("0x0000...3f68"), Bitcoin-style
    // RPCs report it bare. Accept both: rejecting the prefixed form made every
    // real backend look unusable, so the pool produced no templates at all.
    // Strip before trimming zeros, so "0x0000ab" and "0000ab" normalise alike
    // and compare_chainwork (which is length-first) cannot rank them wrongly.
    let digits = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let normalized = digits.trim_start_matches('0').to_ascii_lowercase();
    Some(if normalized.is_empty() {
        "0".into()
    } else {
        normalized
    })
}

fn compare_chainwork(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn choose_best_candidate(
    candidates: &[(Arc<RpcClient>, BackendHealth, Value)],
    current: Option<usize>,
) -> usize {
    let mut best = 0;
    for i in 1..candidates.len() {
        let order = compare_chainwork(&candidates[i].1.chainwork, &candidates[best].1.chainwork);
        let candidate_is_current = Some(candidates[i].1.index) == current;
        let best_is_current = Some(candidates[best].1.index) == current;
        let stable_tie_winner = candidate_is_current
            || (!best_is_current && candidates[i].1.index < candidates[best].1.index);
        if order == Ordering::Greater || (order == Ordering::Equal && stable_tie_winner) {
            best = i;
        }
    }
    best
}

/// The prev-block-hash field (header bytes 4..36) of a serialized block.
fn block_parent(block_hex: &str) -> Result<[u8; 32]> {
    let header = block_hex
        .get(..72)
        .ok_or_else(|| anyhow!("serialized block is shorter than its prev-hash field"))?;
    let bytes = hex::decode(header)?;
    let mut parent = [0u8; 32];
    parent.copy_from_slice(&bytes[4..36]);
    Ok(parent)
}

fn block_hash_candidates(block_hex: &str) -> Result<Vec<String>> {
    let bytes = hex::decode(block_hex)?;
    if bytes.len() < 128 {
        return Err(anyhow!(
            "serialized block is shorter than the 128-byte header"
        ));
    }
    let first = Sha256::digest(&bytes[..128]);
    let second = Sha256::digest(first);
    let raw = hex::encode(second);
    let display = second.iter().rev().map(|b| format!("{b:02x}")).collect();
    Ok(if raw == display {
        vec![raw]
    } else {
        vec![display, raw]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::Auth;

    fn candidate(index: usize, work: &str) -> (Arc<RpcClient>, BackendHealth, Value) {
        let client = Arc::new(
            RpcClient::new(
                format!("http://127.0.0.1:{}", 21000 + index),
                Auth::UserPass("u".into(), "p".into()),
            )
            .unwrap(),
        );
        (
            client,
            BackendHealth {
                index,
                endpoint: format!("backend-{index}"),
                best_hash: format!("hash-{index}"),
                blocks: 100,
                headers: 100,
                chainwork: normalize_chainwork(work).unwrap(),
                initial_block_download: false,
            },
            Value::Null,
        )
    }

    #[test]
    fn greatest_chainwork_wins_without_voting() {
        let candidates = vec![candidate(0, "ff"), candidate(1, "0100"), candidate(2, "fe")];
        assert_eq!(choose_best_candidate(&candidates, Some(0)), 1);
    }

    #[test]
    fn equal_work_retains_current_backend() {
        let candidates = vec![candidate(2, "0100"), candidate(1, "100")];
        assert_eq!(choose_best_candidate(&candidates, Some(1)), 1);
        assert_eq!(choose_best_candidate(&candidates, Some(2)), 0);
        assert_eq!(choose_best_candidate(&candidates, None), 1);
    }

    #[test]
    fn chainwork_parser_rejects_malformed_values() {
        assert_eq!(normalize_chainwork("0000AB"), Some("ab".into()));
        assert_eq!(normalize_chainwork("000"), Some("0".into()));
        assert_eq!(normalize_chainwork("xyz"), None);
    }

    #[test]
    fn chainwork_parser_accepts_the_form_dinerod_actually_emits() {
        // dinerod's getblockchaininfo returns chainwork 0x-PREFIXED. Every
        // fixture here used bare hex, so the parser rejected every real
        // backend as "invalid chainwork" and the pool served no templates
        // at all — while the suite stayed green.
        let real = "0x00000000000000000000000000000000000000000000000000003f6855a7bb73";
        assert_eq!(
            normalize_chainwork(real),
            Some("3f6855a7bb73".into()),
            "0x-prefixed chainwork from a live dinerod must parse"
        );
        assert_eq!(normalize_chainwork("0X0000AB"), Some("ab".into()));
        // Bare hex must keep working: both forms are valid input.
        assert_eq!(
            normalize_chainwork("00003f6855a7bb73"),
            Some("3f6855a7bb73".into())
        );
    }

    #[test]
    fn chainwork_parser_rejects_a_bare_prefix() {
        // "0x" with no digits is not zero work, it is malformed.
        assert_eq!(normalize_chainwork("0x"), None);
        assert_eq!(normalize_chainwork("0X"), None);
        // ...but a prefixed zero is legitimately zero.
        assert_eq!(normalize_chainwork("0x0"), Some("0".into()));
    }

    #[test]
    fn prefixed_and_bare_chainwork_compare_equal() {
        // Failing to normalise the prefix away would also corrupt failover:
        // the longer string would look like more work.
        let a = normalize_chainwork("0x0100").unwrap();
        let b = normalize_chainwork("0100").unwrap();
        assert_eq!(compare_chainwork(&a, &b), Ordering::Equal);
    }

    #[test]
    fn block_hash_requires_a_complete_header() {
        assert!(block_hash_candidates("00").is_err());
        assert_eq!(block_hash_candidates(&"00".repeat(128)).unwrap().len(), 2);
    }
}
