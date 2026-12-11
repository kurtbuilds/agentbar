#!/usr/bin/env python3
"""Produce the bundled pricing snapshot from models.dev.

Usage:
    curl -sSo /tmp/models-dev.json https://models.dev/api.json
    python3 -I scripts/trim-models-dev.py /tmp/models-dev.json \
        crates/agentbar-core/data/models-dev.json

The output keeps the models.dev `api.json` shape (provider -> models -> cost)
so the same Rust parser reads both the bundled snapshot and a full refresh,
but only for the providers AgentBar prices (Anthropic, OpenAI, Google) and
only the fields pricing needs.
"""

import json
import sys

PROVIDERS = ("anthropic", "openai", "google")
RATE_KEYS = ("input", "output", "cache_read", "cache_write")


def trim_rates(cost):
    return {k: cost[k] for k in RATE_KEYS if isinstance(cost.get(k), (int, float))}


def trim_cost(cost):
    if not isinstance(cost, dict):
        return None
    out = trim_rates(cost)
    if "input" not in out or "output" not in out:
        return None
    tiers = []
    for t in cost.get("tiers") or []:
        tier = t.get("tier") or {}
        if tier.get("type") != "context" or not isinstance(tier.get("size"), int):
            continue
        rates = trim_rates(t)
        if rates:
            tiers.append({**rates, "tier": {"type": "context", "size": tier["size"]}})
    if tiers:
        out["tiers"] = tiers
    over = cost.get("context_over_200k")
    if isinstance(over, dict) and trim_rates(over):
        out["context_over_200k"] = trim_rates(over)
    return out


def main(src, dst):
    with open(src) as f:
        data = json.load(f)
    out = {}
    for pid in PROVIDERS:
        models = {}
        for key, model in sorted((data.get(pid) or {}).get("models", {}).items()):
            cost = trim_cost(model.get("cost"))
            if cost is not None:
                models[key] = {"id": model.get("id", key), "cost": cost}
        out[pid] = {"id": pid, "models": models}
    with open(dst, "w") as f:
        json.dump(out, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"wrote {sum(len(p['models']) for p in out.values())} models to {dst}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
