"""Operator CLI for the harness control plane."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from .config import ServerConfig
from .control import serve
from .egress import fetch
from .pki import file_fingerprint
from .runtime import init_runtime
from .sandbox import run_file


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="harness", description="Bielik agent harness control plane")
    sub = parser.add_subparsers(dest="command", required=True)

    init = sub.add_parser("init", help="create keys, operator certificate and configs")
    init.add_argument("--dir", default="harness-runtime")
    init.add_argument("--port", type=int, default=9443)
    init.add_argument("--model-url", default="http://127.0.0.1:8119/v1")
    init.add_argument("--model-id", default="Bielik-11B-v3.2")

    serve_cmd = sub.add_parser("serve", help="run the mTLS control API")
    serve_cmd.add_argument("--config", required=True)

    fingerprint = sub.add_parser("fingerprint", help="print an X.509 certificate fingerprint")
    fingerprint.add_argument("--cert", required=True)

    verify = sub.add_parser("verify", help="verify a session ledger chain")
    verify.add_argument("--config", required=True)
    verify.add_argument("--session", required=True)

    fetch_cmd = sub.add_parser("fetch", help="fetch through the egress allowlist (no session)")
    fetch_cmd.add_argument("--config", required=True)
    fetch_cmd.add_argument("--url", required=True)

    sandbox_cmd = sub.add_parser("sandbox", help="run a script in the sandbox (no session)")
    sandbox_cmd.add_argument("--config", required=True)
    sandbox_cmd.add_argument("--file", required=True)

    filter_cmd = sub.add_parser("filter", help="run the inline HTTP filter deployment mode")
    filter_cmd.add_argument("--config", required=True)
    filter_cmd.add_argument("--host", default="127.0.0.1")
    filter_cmd.add_argument("--port", type=int, default=8787)
    filter_cmd.add_argument("--token")
    filter_cmd.add_argument("--token-file")
    filter_cmd.add_argument("--enforce-block", action="store_true")
    filter_cmd.add_argument("--auto-pass-below", type=float, default=0.35)
    filter_cmd.add_argument("--block-at-or-above", type=float, default=0.85)

    shadow_cmd = sub.add_parser("shadow", help="read-only shadow rollout over a JSONL corpus")
    shadow_cmd.add_argument("--config", required=True)
    shadow_cmd.add_argument("--input", required=True)
    shadow_cmd.add_argument("--output", required=True)
    shadow_cmd.add_argument("--limit", type=int)
    shadow_cmd.add_argument("--enforce-block", action="store_true")
    shadow_cmd.add_argument("--auto-pass-below", type=float, default=0.35)
    shadow_cmd.add_argument("--block-at-or-above", type=float, default=0.85)

    args = parser.parse_args(argv)
    if args.command == "init":
        result = init_runtime(
            Path(args.dir), port=args.port, model_url=args.model_url, model_id=args.model_id
        )
        print(json.dumps(result, indent=2, sort_keys=True))
        return 0
    if args.command == "serve":
        serve(Path(args.config))
        return 0
    if args.command == "fingerprint":
        print(file_fingerprint(Path(args.cert)))
        return 0
    if args.command == "verify":
        from .identity import load_signing_key
        from .ledger import Ledger

        config = ServerConfig.load(Path(args.config))
        ledger = Ledger(config.ledger_path, load_signing_key(config.signing_key))
        try:
            result = ledger.verify_chain(args.session)
        finally:
            ledger.close()
        print(json.dumps(result, indent=2, sort_keys=True))
        return 0 if result["ok"] else 1
    if args.command == "fetch":
        config = ServerConfig.load(Path(args.config))
        print(json.dumps(fetch(args.url, config.egress), indent=2, sort_keys=True))
        return 0
    if args.command == "sandbox":
        config = ServerConfig.load(Path(args.config))
        result = run_file(Path(args.file), config.sandbox)
        print(json.dumps(result, indent=2, sort_keys=True))
        return 0 if result["exit_code"] == 0 and not result["timed_out"] else 1
    if args.command == "filter":
        from .filter import FilterThresholds, serve_filter

        token = args.token
        if args.token_file:
            token = Path(args.token_file).read_text().strip()
        if not token:
            parser.error("filter requires --token or --token-file")
        thresholds = FilterThresholds(
            auto_pass_below=args.auto_pass_below,
            block_at_or_above=args.block_at_or_above,
            enforce_block=args.enforce_block,
        )
        serve_filter(
            Path(args.config),
            token=token,
            host=args.host,
            port=args.port,
            thresholds=thresholds,
        )
        return 0
    if args.command == "shadow":
        from .config import ClientConfig
        from .filter import FilterThresholds
        from .shadow import shadow_file

        thresholds = FilterThresholds(
            auto_pass_below=args.auto_pass_below,
            block_at_or_above=args.block_at_or_above,
            enforce_block=args.enforce_block,
        )
        from .shadow import shadow_app

        result = shadow_file(
            Path(args.input),
            Path(args.output),
            shadow_app(ClientConfig.load(Path(args.config)), thresholds=thresholds),
            limit=args.limit,
        )
        summary = {key: result[key] for key in ("n", "counts", "shadow", "external_effects")}
        summary["output"] = str(Path(args.output))
        print(json.dumps(summary, indent=2, sort_keys=True))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
