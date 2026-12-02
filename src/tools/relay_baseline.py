"""Generate a benchmark summary keyed by the actual load and impairment."""

import argparse
import hashlib
import json
from pathlib import Path


def summarize(raw: bytes) -> dict:
    document = json.loads(raw)
    expected = {(rate, impaired) for rate in (30, 40, 80, None) for impaired in (False, True)}
    indexed = {}
    for case in document["cases"]:
        key = case["link_mbps"], case["impaired"]
        if key not in expected or key in indexed or type(case["impaired"]) is not bool:
            raise ValueError(f"Invalid or duplicate relay scenario: {key}")
        indexed[key] = case["measurement"]
    if indexed.keys() != expected:
        raise ValueError("The relay baseline requires all eight scenarios")
    fields = (
        "media_delivered_wire_mbps", "media_loss_percent", "media_p50_us",
        "media_p95_us", "media_p99_us", "reliable_input_rtt_p95_us",
        "reliable_bulk_received_bytes", "maximum_total_budget_wire_mbps",
        "native_queue_overruns", "native_rejected_packets",
    )
    return {
        # Git/Windows may check out the same source with CRLF.
        "raw_lf_sha256": hashlib.sha256(raw.replace(b"\r\n", b"\n")).hexdigest(),
        "scope": "authenticated relay, synthetic media and reliable bulk through shaped WAN",
        "scenarios": [
            {"link_mbps": rate, "impaired": impaired,
             **{field: indexed[rate, impaired][field] for field in fields}}
            for rate in (30, 40, 80, None) for impaired in (False, True)
        ],
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("raw", type=Path)
    parser.add_argument("summary", type=Path)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    result = json.dumps(summarize(args.raw.read_bytes()), indent=2) + "\n"
    if args.check:
        if json.loads(args.summary.read_text(encoding="utf-8")) != json.loads(result):
            parser.exit(1, "relay baseline summary does not match its raw cases\n")
    else:
        args.summary.write_text(result, encoding="utf-8", newline="\n")
