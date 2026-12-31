#!/usr/bin/env python3
"""Summarize saved learning evidence without opening private traces or references."""
import argparse
import hashlib
import json
import re
import stat
from pathlib import Path

RATE_SOURCE = "https://help.openai.com/en/articles/12642688-chatgpt-rate-card-for-plus-pro-and-business"
DAYS = [f"B{n:02d}" for n in range(1, 6)]
PURPOSES = {"initial-learning", "initial-generation", "learn", "reuse-adaptation",
            "difference-analysis", "scored-day-correction", "pre-seal-analysis", "pre-seal-correction", "pre-seal-confirmation", "confirmed-trial"}


def public_path(path):
    for part in (*path.parents, path):
        metadata = part.lstat()
        attributes = getattr(metadata, "st_file_attributes", 0)
        if (part.name.startswith(".") or part.name == "runtime-store" or
                stat.S_ISLNK(metadata.st_mode) or
                attributes & 0x400 or (part != Path(part.anchor) and attributes & 0x2)):
            raise OSError("private or linked evidence")
    if path.is_file() and path.stat().st_nlink != 1:
        raise OSError("hard-linked evidence")
    return path


def read(path):
    return json.loads(public_path(path).read_text(encoding="utf-8-sig"))


def count(value):
    return value if type(value) is int and value >= 0 else None


def seal_check(folder, saved):
    if not saved:
        return None
    try:
        seal = read(folder / "seal.json")
        data = public_path(folder / "result.csv").read_bytes()
        return (seal == saved["seal"] and seal["version"] == 1 and
                seal["file"] == "result.csv" and len(data) == seal["bytes"] and
                hashlib.sha256(data).hexdigest() == seal["sha256"])
    except (OSError, ValueError, KeyError, TypeError):
        return False


def score(folder, recorded, seal_ok):
    if recorded is None:
        return None
    try:
        from datetime import datetime
        disk = read(folder / "comparison.json")
        sealed = read(folder / "seal.json")
        timestamp = datetime.fromisoformat
        ordered = (timestamp(sealed["sealed_at"]) <=
                   timestamp(disk["reference"]["imported_at"]) <=
                   timestamp(disk["compared_at"]))
        verified = seal_ok is True and disk == recorded and disk["sealed"] == sealed and ordered
        return {"evidence_verified": verified, "equal": disk["equal"] if verified else None,
                "matching_cells": disk["matching_cells"] if verified else None,
                "total_cells": disk["total_cells"] if verified else None}
    except (OSError, ValueError, KeyError, TypeError):
        return {"evidence_verified": False, "equal": None}


def aggregate_scores(days, key):
    scores = [day[key] for day in days if day[key] is not None]
    passed = sum(item["equal"] is True for item in scores)
    failed = sum(item["equal"] is False for item in scores)
    return {"recorded": len(scores), "passed": passed, "failed": failed,
            "unverified": len(scores) - passed - failed,
            "success_rate": passed / (passed + failed) if passed + failed else None}


def compact_usage(root):
    results = []
    skipped = 0
    calls = public_path(root / "calls")
    for folder in sorted(calls.iterdir()):
        if not folder.is_dir() or folder.name.startswith("."):
            continue
        try:
            receipt = read(folder / "usage.json")
        except FileNotFoundError:
            continue
        except (OSError, ValueError, TypeError):
            skipped += 1
            continue
        usage = receipt.get("usage") or {}
        raw = usage.get("raw") or {}
        model = receipt.get("model")
        is_cli = usage.get("source") == "codex exec --json turn.completed.usage"
        input_tokens = count(raw.get("input_tokens") if is_cli else usage.get("raw_input_tokens"))
        cached = count(raw.get("cached_input_tokens") if is_cli else usage.get("cache_read_tokens"))
        output = count(raw.get("output_tokens") if is_cli else usage.get("output_tokens"))
        uncached = input_tokens - cached if input_tokens is not None and cached is not None and cached <= input_tokens else None
        credits = ((uncached * 50 + cached * 2.5 + output * 250) / 1_000_000
                   if is_cli and model == "gpt-6.2-sol" and uncached is not None and output is not None else None)
        # Only the public provider/model identifiers, counters, and statuses are emitted.
        safe_model = model if isinstance(model, str) and re.fullmatch(r"[\w./:-]{1,64}", model) else None
        provider = receipt.get("provider")
        safe_provider = provider if provider in {"codex", "codex-cli", "codex_cli", "openai", "openai-compatible", "openai_compat"} else None
        purpose = receipt.get("purpose")
        status = receipt.get("status")
        results.append({"purpose": purpose if purpose in PURPOSES else "other",
                        "status": status if status in {"started", "completed", "failed"} else None,
                        "model": safe_model, "provider": safe_provider,
                        "dispatches": count(receipt.get("attempts")), "elapsed_ms": count(receipt.get("elapsed_ms")),
                        "input_tokens_including_cache": input_tokens, "cached_input_tokens": cached,
                        "uncached_input_tokens": uncached, "output_tokens": output,
                        "reasoning_output_tokens_included": count(raw.get("reasoning_output_tokens")),
                        "cost_usd": None, "standard_credits_estimate": credits})
    fields = ("input_tokens_including_cache", "cached_input_tokens", "uncached_input_tokens",
              "output_tokens", "standard_credits_estimate")
    totals = {field: (sum(row[field] for row in results) if results and not skipped and
                     all(row[field] is not None for row in results) else None) for field in fields}
    return {"calls": results, "unreadable_receipts": skipped, "totals": totals,
            "calls_with_missing_usage": sum(row["input_tokens_including_cache"] is None or row["output_tokens"] is None for row in results),
            "actual_billed_cost_usd": None, "credits_estimate_source": RATE_SOURCE}


def timing_report(path, run_name):
    records = []
    if path is None:
        return {"entries": [], "elapsed_ms": None}
    try:
        with public_path(path).open(encoding="utf-8-sig") as stream:
            for line in stream:
                try:
                    row = json.loads(line)
                except ValueError:
                    continue
                if row.get("run") not in {run_name, run_name.removeprefix("core-")}:
                    continue
                tag = row.get("tag")
                records.append({"tag": tag if isinstance(tag, str) and re.fullmatch(r"[\w.-]{1,64}", tag) else None,
                                "elapsed_ms": count(row.get("elapsed_ms")),
                                "exit": row.get("exit") if type(row.get("exit")) is int else None})
    except OSError:
        return {"entries": [], "elapsed_ms": None, "unavailable": True}
    return {"entries": records, "elapsed_ms": sum(row["elapsed_ms"] for row in records)
            if records and all(row["elapsed_ms"] is not None for row in records) else None}


def report(root, timing):
    root = public_path(root.absolute())
    snapshots = [(int(path.stem[6:]), path) for path in root.glob("state-*.json")
                 if re.fullmatch(r"state-\d+\.json", path.name)]
    generation, state_path = max(snapshots)
    state = read(state_path)
    saved_days = {day["label"]: day for day in state["days"]}
    days = []
    for label in DAYS:
        day = saved_days.get(label, {})
        folder = root / "days" / label
        first_seal = seal_check(folder, day.get("first"))
        repaired_seal = seal_check(folder / "repaired", day.get("repaired"))
        first_score = score(folder, day.get("comparison"), first_seal)
        repaired_score = score(folder / "repaired", day.get("repaired_comparison"), repaired_seal)
        first_evidence = (day.get("first") or {}).get("evidence") or {}
        adaptation = first_evidence.get("adaptation")
        answered_before_seal = bool(day.get("answered_before_seal") or first_evidence.get("after_answer"))
        first_blocked = bool(day.get("initial_block") or adaptation or answered_before_seal)
        if answered_before_seal:
            first_kind = "human-confirmed-before-seal"
        elif adaptation:
            first_kind = "automatically-adapted-before-seal"
        elif first_blocked:
            first_kind = "blocked-before-seal"
        elif first_seal is not None:
            first_kind = "direct-execution"
        else:
            first_kind = None
        direct_equal = (False if first_blocked else
                        first_score.get("equal") if first_score else None)
        final_equal = bool(day.get("validated")) and any(
            item and item.get("equal") is True for item in (first_score, repaired_score))
        days.append({"day": label, "started": bool(day), "first_kind": first_kind,
                     "first_execution_blocked": first_blocked, "answered_before_seal": answered_before_seal,
                     "first_independent_automatic_pass": direct_equal, "final_pass_verified": final_equal,
                     "first_seal_verified": first_seal,
                     "first_score": first_score, "repaired_seal_verified": repaired_seal,
                     "repaired_score": repaired_score, "awaiting_confirmation": bool(day.get("question") and not day.get("confirmation")),
                     "confirmed": bool(day.get("confirmation")), "validated": bool(day.get("validated"))})
    blocks = {"contract-mismatch": 0, "business-validation-rejected": 0, "unknown": 0}
    for path in root.joinpath("calls").glob("reuse-blocked-*.json"):
        try:
            kind = read(path)["cause"]["kind"]
        except (OSError, ValueError, KeyError, TypeError):
            kind = "unknown"
        blocks[kind if kind in blocks else "unknown"] += 1
    adaptations = [day["first"]["evidence"].get("adaptation") for day in saved_days.values() if day.get("first")]
    adaptations.extend(reuse.get("adaptation") for reuse in state["reuses"])
    adaptations = [item for item in adaptations if item]
    original_passes = sum(day["first_independent_automatic_pass"] is True for day in days)
    original_failures = sum(day["first_independent_automatic_pass"] is False for day in days)
    original_measured = original_passes + original_failures
    return {"generation": generation, "approved": state["approved"], "active_version": state["active"],
            "history_count": len(state["history"]), "skill_versions": len(state["versions"]),
            "pending_operation": bool(state.get("pending")), "blocked": bool(state.get("blocked")),
            "validated_days": sum(day["validated"] for day in days), "planned_days": len(DAYS),
            "unstarted_days": sum(not day["started"] for day in days),
            "unscored_days": sum(day["first_score"] is None for day in days),
            "original_first_attempt": {"measured_days": original_measured, "passes": original_passes,
                "failures": original_failures, "unmeasured_days": len(DAYS) - original_measured,
                "independent_automatic_pass_rate": original_passes / original_measured if original_measured else None},
            "direct_first_seals": sum(day["first_kind"] == "direct-execution" and day["first_seal_verified"] is True for day in days),
            "adapted_first_seals": sum(day["first_kind"] == "automatically-adapted-before-seal" and day["first_seal_verified"] is True for day in days),
            "human_confirmed_first_seals": sum(day["answered_before_seal"] and day["first_seal_verified"] is True for day in days),
            "verified_first_seals": sum(day["first_seal_verified"] is True for day in days),
            "verified_final_pass_days": sum(day["final_pass_verified"] for day in days),
            "first_scores": aggregate_scores(days, "first_score"),
            "repaired_scores": aggregate_scores(days, "repaired_score"), "days": days,
            "contract_blocks": blocks, "adaptations_completed": len(adaptations),
            "adaptation_regression_counts": [item.get("validated_regressions") for item in adaptations],
            "reuse_attempts": len(state["reuses"]), "usage": compact_usage(root),
            "timing": timing_report(timing.absolute() if timing else None, root.name)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", type=Path, required=True)
    parser.add_argument("--timing", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(report(args.run, args.timing), ensure_ascii=False, indent=2))
    except (OSError, ValueError, KeyError, TypeError):
        print(json.dumps({"error": "Required evidence is missing or unreadable"}))
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
