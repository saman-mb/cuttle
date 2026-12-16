"""Generate deterministic synthetic smoke cases and score offline predictions."""
import argparse
import json
from pathlib import Path

# Four distinct task families per tier. Reserve the last family for evaluation.
FAMILIES = {
    "trivial": [
        "Return the third word of 'green small {item} today'.",
        "Uppercase only this word: {item}",
        "Repeat '{item}' twice.",
        "Extract the tag from 'review migration [tag={item}]'.",
    ],
    "normal": [
        "Add a unit test for empty results in the {item} filter.",
        "Implement sorting by date in the {item} report.",
        "Fix a spelling error in the {item} help page and check its links.",
        "Write a CSV reader for the {item} table with a missing-value test.",
    ],
    "heavy": [
        "Diagnose lost updates when two teams edit the same {item} record.",
        "Compare three indexing strategies for skewed {item} queries under load.",
        "Review a {item} schema migration for backwards compatibility and rollback.",
        "Find why retries double-count {item} events and propose invariant tests.",
    ],
    "extreme": [
        "Prove convergence for concurrent offline edits to a replicated {item} log with partial failure.",
        "Design and verify a zero-downtime multi-region migration of the {item} ledger with no data loss.",
        "Build a formal consistency argument for a distributed {item} cache with clock skew and failover.",
        "Reconstruct a cross-region {item} outage with missing traces and competing causal explanations. Design falsification tests.",
    ],
}
ITEMS = """order invoice catalog library parcel inventory shipment reservation calendar ticket
meeting travel product payment receipt translation document purchase delivery service
member booking event message account project report schedule supplier archive course survey""".split()


def cases():
    for tier, families in FAMILIES.items():
        for family, pattern in enumerate(families):
            for item in ITEMS:
                yield dict(id=f"{tier}-{family}-{item}", split="holdout" if family == 3 else "dev",
                           prompt=pattern.format(item=item), tier=tier,
                           profile="speed" if tier in ("trivial", "normal") else "intelligence",
                           speed_role={"trivial": "fast", "normal": "coder"}.get(tier, "review"),
                           intelligence_role="fast" if tier == "trivial" else "review")


def score(rows, predictions):
    by_id = {row["id"]: row for row in predictions}
    if len(by_id) != len(predictions) or by_id.keys() - {r["id"] for r in rows}:
        raise ValueError("duplicate or unknown prediction IDs")
    result = {}
    for split in ("dev", "holdout"):
        group = [r for r in rows if r["split"] == split]
        metrics = {"total": len(group), "missing": sum(r["id"] not in by_id for r in group)}
        for key in ("tier", "profile", "speed_role", "intelligence_role"):
            metrics[key] = sum(by_id.get(r["id"], {}).get(key) == r[key] for r in group)
        result[split] = metrics
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--score", type=Path, help="JSONL predictions keyed by id")
    args = parser.parse_args()
    data = list(cases())
    if args.score:
        print(json.dumps(score(data, [json.loads(line) for line in args.score.read_text().splitlines()])))
    else:
        for row in data:
            print(json.dumps(row))
