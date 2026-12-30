#!/usr/bin/env python3
"""The real pool and real miners across the switch to the Dinero pool of private coins.

Every block from 103 on is mined through the pool, in turn by two sharing
miners and one solo miner, while the kinds of private payment that exist before
and after the switch wait in the node. A second node, connected only to the
first one, has to accept every block.

Needs a Core source tree of v8.3.0 or later and its test build of dinerod with
DINERO_SHIELDED_REGTEST_FORK=ON, which switches at block 120. Never a
production node or data folder.
"""
import argparse
from contextlib import ExitStack
import hashlib
import json
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import time

from orchard_job_ready import wait_for_orchard_job
from orchard_solo_e2e import outputs_from_block, port

FEE_BPS = 200
SCRIPT = {name: bytes.fromhex("5120" + byte * 32) for name, byte in (("A", "a1"), ("B", "b2"), ("S", "c3"))}
MODE = {"A": "shared", "B": "shared", "S": "solo"}


def check(condition, *detail):
    """Like assert, but also with python -O."""
    if not condition:
        raise AssertionError(detail)


class Pool:
    def __init__(self, node, binaries, fee_address):
        self.node, self.binaries, self.fee_address = node, binaries, fee_address
        self.port, self.process, self.turn, self.blocks = port(), None, 0, []
        self.key, self.log = node.root / "pool.key", node.root / "pool.log"
        self.pubkey = subprocess.check_output([binaries["pool"], "--print-pubkey", "--tp-key", self.key],
                                              text=True).strip()

    def start(self):
        root = self.node.root
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(
                [self.binaries["pool"], "--ops-bind=", "--bind", f"127.0.0.1:{self.port}",
                 "--rpc-url", f"http://127.0.0.1:{self.node.ports[0]}", "--cookie", str(self.node.datadir / ".cookie"),
                 "--payout-address", self.fee_address, "--payout-address-file", str(root / "payout-address"),
                 "--shared-fee-bps", str(FEE_BPS), "--shared-fee-bps-file", str(root / "fee-bps"),
                 "--tp-key", str(self.key), "--pplns-journal", str(root / "pplns.jsonl"), "--poll-secs", "1",
                 "--refresh-same-tip-secs", "2", "--vardiff-target-seconds", "0", "--share-leading-bits", "0",
                 "--state-commitment-height", "1", "--utreexo-maturity-leaf-height", "20"],
                stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        self.node.wait(self.listening, "pool listener", 30)

    def listening(self):
        check(self.process.poll() is None, "the pool stopped by itself", self.text()[-2000:])
        try:
            with socket.create_connection(("127.0.0.1", self.port), timeout=.2):
                return True
        except OSError:
            return False

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
        self.process = None

    def text(self):
        return re.sub(r"\x1b\[[0-9;]*m", "", self.log.read_text(errors="replace"))

    def templates(self):
        return self.text().count("new template ")

    def miner(self, who, blocks=1):
        log = (self.node.root / f"miner-{len(self.blocks)}-{who}.log").open("wb")
        return subprocess.Popen(
            [self.binaries["miner"], "--pool", f"127.0.0.1:{self.port}", "--server-pubkey", self.pubkey,
             "--reward-mode", MODE[who], "--payout-script-hex", SCRIPT[who].hex(), "--no-save", "--json",
             "--reconnect-secs", "0", "--max-blocks", str(blocks), "--threads", "1"],
            stdin=subprocess.DEVNULL, stdout=log, stderr=log)

    def mine(self, who=None):
        """The next block, found by one miner through the pool, with everything that waits in the node."""
        node = self.node
        who = who or "ABS"[self.turn % 3]
        self.turn += 1
        height, waiting = node.rpc("getblockcount") + 1, sorted(node.rpc("getrawmempool"))
        seen = self.templates()
        node.wait(lambda: self.templates() > seen, f"pool work for block {height}", 45)
        reward = wait_for_orchard_job(node.rpc, self.fee_address)["coinbase_value_una"]
        miner = self.miner(who)
        try:
            check(miner.wait(timeout=60) == 0, "the miner failed", who, height)
        finally:
            if miner.poll() is None:
                miner.kill()
                miner.wait()
        node.wait(lambda: node.rpc("getblockcount") >= height, f"block {height} from the pool", 30)
        return self.accept(height, who, waiting, reward)

    def accept(self, height, who, waiting=None, reward=None):
        node = self.node
        block = node.rpc("getblockhash", [height])
        if waiting is not None:
            check(node.rpc("getblockcount") == height, "more than one block", height)
            mined = sorted(node.rpc("getblock", [block, 1])["tx"][1:])
            check(mined == waiting, "the pool left a payment out", height, mined, waiting)
        outputs = outputs_from_block(node.rpc("getblock", [block, 0]))
        paid = {}
        for value, script in outputs:
            if not script.startswith(b"\x6a"):
                check(script not in paid, "one receiver was paid twice", height)
                paid[script] = value
        total = sum(paid.values())
        check(reward is None or total == reward, "the reward changed", height, total, reward)
        if MODE[who] == "solo":
            check(paid == {SCRIPT[who]: total}, "a solo reward was redirected", height, paid)
        else:
            fee = paid.pop(self.fee_script, 0)
            check(set(paid) <= {SCRIPT["A"], SCRIPT["B"]}, "an unknown receiver", height, paid)
            if paid:
                check(0 <= fee - total * FEE_BPS // 10000 <= 2, "the pool's fee is wrong", height, fee, total)
        self.blocks.append((height, who, block, {k: v for k, v in paid.items()}))
        return block


def binaries_of(args):
    found = {name: Path(getattr(args, name)).resolve() for name in ("daemon", "pool", "miner")}
    for path in found.values():
        check(path.is_file(), "missing program", path)
    return {name: str(path) for name, path in found.items()}


def run(node, observer, pool_of):
    public, old = wallet.start(node)
    pool = pool_of(node, public)
    pool.fee_script = bytes.fromhex(node.rpc("validateaddress", [public])["scriptPubKey"])
    node.mine = lambda _address=None: pool.mine()  # From here on only the pool makes blocks.
    pool.start()

    def together():
        observer.wait(lambda: observer.tip() == node.tip(), "the second node at the same block", 60)

    # Old private coins, made and paid in blocks of the pool.
    for account in old:
        node.synced(account)
    node.ready("shield", funding.request(node, 3, 1, [(old[3], 900000), (old[17], 400000)]), check_restart=False)
    node.mine()
    node.synced(3)
    node.ready("spend", funding.request(node, 3, 2, [(old[17], 200000)], []), check_restart=False)
    node.mine()
    check(wallet.balance(node, 17)[0] == 600000, "the old private payment did not arrive")
    together()
    print("PASS old private payments were mined by the pool before the switch", flush=True)

    while node.rpc("getblockcount") < FORK - 3:
        node.mine()
    # One sharing miner stays connected and works across the switch by itself.
    runner = pool.miner("B", blocks=0)
    try:
        node.wait(lambda: runner.poll() is not None or node.rpc("getblockcount") >= FORK + 1,
                  "a connected miner past the switch", 120)
        check(runner.poll() is None, "the connected miner stopped at the switch", runner.returncode)
    finally:
        runner.kill()
        runner.wait()
    tip = node.rpc("getblockcount")
    node.wait(lambda: pool.templates() and node.rpc("getblockcount") == tip, "the last block of that miner", 10)
    for height in range(FORK - 2, node.rpc("getblockcount") + 1):
        pool.accept(height, "B")
    together()
    print(f"PASS a connected miner went from block {FORK - 2} to {node.rpc('getblockcount')} without a break", flush=True)

    # New private coins: update, deposit, payment and withdrawal.
    sent, quote = funding.migrate(node, 3)
    other, _ = funding.migrate(node, 17)
    check(sorted(node.rpc("getrawmempool")) == sorted([sent, other]), "both updates wait")
    node.mine()
    new = {a: funding.info(node, a)["address"] for a in old}
    node.synced(3)
    node.ready("shield", funding.request(node, 3, 3, [(new[3], 500000)]), check_restart=False)
    node.mine()

    def pay(method, ask, amount, address):
        node.synced(3)
        review = {"account": 3, "address": address, "amount_una": amount}
        offer = node.rpc("wallet.orchard." + ask, review)
        return node.rpc("wallet.orchard." + method, {**review, "quote": offer["quote"]})["txid"]

    before = wallet.balance(node, 17)[0]
    pay("senddinero", "dineropaymentinfo", 150000, new[17])
    node.mine()
    check(wallet.balance(node, 17)[0] == before + 150000, "the private payment did not arrive")
    pay("withdraw", "withdrawalinfo", 120000, public)
    last = node.mine()
    together()
    print("PASS updates, a deposit, a payment and a withdrawal were mined by the pool after the switch", flush=True)

    # The pool follows when a block is undone, and the payment gets mined again.
    height = node.rpc("getblockcount")
    for each in (observer, node):
        each.rpc("blockchain.invalidateblock", [last])
    node.wait(lambda: len(node.rpc("getrawmempool")) == 1, "the undone withdrawal's return", 60)
    again = node.mine()
    check(again != last and node.rpc("getblockcount") == height, "the replaced block")
    node.mine()
    together()
    print("PASS the pool worked on after an undone block", flush=True)

    # The node restarts under a running pool.
    node.stop()
    pool.node.wait(lambda: "no mining-safe backend" in pool.text(), "the pool notices", 60)
    node.start()
    check(node.rpc("wallet.unlock", [node.password, 3600])["success"], "unlock")
    for _ in range(3):
        node.mine()
    together()
    print("PASS the pool worked on after a restart of the node", flush=True)

    text = pool.text()
    for bad in ("dinerod rejected our block", "submitblock RPC failed", "Invalid Orchard base job", "panicked"):
        check(bad not in text, bad, [line for line in text.splitlines() if bad in line][:3])
    shared = [paid for _, who, _, paid in pool.blocks if MODE[who] == "shared"]
    check(sum(set(paid) == {SCRIPT["A"], SCRIPT["B"]} for paid in shared) >= 10, "both sharing miners get paid")
    heights = [height for height, *_ in pool.blocks]
    check(set(range(103, node.rpc("getblockcount") + 1)) <= set(heights), "a block did not come from the pool")
    return {"blocks_from_pool": len(pool.blocks), "last_height": max(heights),
            "accepted_lines": text.count("block accepted by dinerod")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("core-source", "daemon", "pool", "miner"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--keep", action="store_true", help="keep the folders of a run that passed")
    args = parser.parse_args()
    binaries = binaries_of(args)
    sys.path.insert(0, str(Path(args.core_source).resolve() / "tests/integration"))
    global wallet, funding, FORK
    import test_dinero_private_funding as funding
    import test_dinero_private_wallet as wallet
    from test_dinero_unupgraded_miner import PeerNode
    FORK = funding.FORK
    pools = []

    def pool_of(node, address):
        pools.append(Pool(node, binaries, address))
        return pools[-1]

    node = PeerNode(binaries["daemon"], binaries["daemon"], "node")
    observer = PeerNode(binaries["daemon"], binaries["daemon"], "observer", peers=(node,))
    print("evidence", node.root, observer.root, flush=True)
    began = time.monotonic()
    with ExitStack() as cleanup:
        for each in (node, observer):
            cleanup.callback(lambda each=each: each.process and (each.process.kill(), each.process.wait()))
        cleanup.callback(lambda: [pool.stop() for pool in pools])
        node.start()
        observer.start()
        result = run(node, observer, pool_of)
        for pool in pools:
            pool.stop()
        observer.stop()
        node.stop()
    if not args.keep:
        for each in (node, observer):
            shutil.rmtree(each.root)
    print(json.dumps({"case": "dinero-switch-pool", "result": "PASS", **result,
                      "seconds": round(time.monotonic() - began),
                      "sha256": {k: hashlib.sha256(Path(v).read_bytes()).hexdigest() for k, v in binaries.items()}}),
          flush=True)


if __name__ == "__main__":
    main()
