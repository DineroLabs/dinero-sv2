#!/usr/bin/env python3
"""Check discovery on macOS CPU and GPU builds with all network I/O denied.

Pass a release binary directory or the Contents/MacOS directory of a Qt bundle.
Requires a working GPU backend. No jobs are received and no shares are submitted.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def check_miner(binary, directory):
    path = directory / "p2p-services-v1.json"
    now = int(time.time())
    primary = dict(kind="pool", node="1" * 40, endpoint="8.8.4.4:4444", key="a" * 64,
                   fee_bps=150, issued=now, expires=now + 900)
    backup = dict(kind="pool", node="2" * 40, endpoint="[2606:4700::1]:4444", key="b" * 64,
                  fee_bps=50, issued=now, expires=now + 900)
    args = [
        "/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)(deny network*)", str(binary),
        "--json", "--no-save", "--payout-script-hex", "5120" + "22" * 32, "--reconnect-secs", "0",
        "--service-directory", str(path), "--pool-node", primary["node"], "--server-pubkey", primary["key"],
        "--max-pool-fee-bps", "150", "--backup-pool-node", backup["node"],
        "--backup-server-pubkey", backup["key"], "--backup-max-pool-fee-bps", "50",
    ]
    if binary.name == "dinero-sv2-miner":
        args.extend(["--threads", "1"])
    for rows, expected in [
        ([], None),
        ([dict(primary, key="e" * 64), dict(backup, fee_bps=51)], None),
        ([dict(primary, issued=now - 901, expires=now - 1), backup], backup),
        ([primary, backup], primary),
    ]:
        path.write_text(json.dumps(dict(version=1, network="mainnet", services=rows)))
        path.chmod(0o600)
        result = subprocess.run(args, cwd=directory, capture_output=True, text=True, timeout=12,
                                env=dict(os.environ, HOME=str(directory), XDG_CONFIG_HOME=str(directory)))
        output = result.stdout + result.stderr
        if not result.returncode or any(item in output for item in ('"connected"', 'hash_sample', 'dinerolabs.org')):
            raise RuntimeError("Unexpected connection, work or static fallback")
        if expected:
            if ("pool_discovered" not in output or expected["endpoint"] not in output
                    or "permitted" not in output.lower()):
                raise RuntimeError(f"Expected approved route followed by sandbox denial. {output[-300:]}")
        elif "no current approved pool" not in output or "pool_discovered" in output:
            raise RuntimeError(f"Expected discovery refusal. {output[-300:]}")
    print(f"PASS {binary.name} refused unknown routes and selected only the approved primary or backup")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin_dir", type=Path)
    root = parser.parse_args().bin_dir.resolve()
    for miner in ("dinero-sv2-miner", "dinero-sv2-gpu-miner"):
        with tempfile.TemporaryDirectory(prefix="dinero-discovery-smoke-") as tmp:
            check_miner(root / miner, Path(tmp))
