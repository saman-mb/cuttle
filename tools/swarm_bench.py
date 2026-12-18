"""Generate isolated jobs and independently score machine-readable worker receipts."""
import argparse
import hashlib
import json
import random
from pathlib import Path


def fixture(rng, scenario):
    key = rng.choice(["BATCH", "TIMEOUT", "LIMIT", "RETRIES", "PORT", "WINDOW"])
    a, b, c = rng.sample(range(101, 999), 3)
    if scenario == 0:
        return "extract", "config.py", f"CURRENT = {a}\n{key} = {b}\nLAST = {c}\n", str(b), (
            f"Read config.py. Return only the integer assigned to {key}. No other text.")
    if scenario == 1:
        old = f"# Service\n\nThe endpoint uses port {a}.\n"
        return "edit", "README.md", old, old.replace(str(a), str(c)), (
            f"Read README.md. Replace only the port number with {c}.")
    if scenario == 2:
        old = f"{key} = {a}\ndef allowed(x):\n    return x < {key}\n"
        return "edit", "limits.py", old, old.replace("< ", "<= "), (
            f"Read limits.py. Fix the boundary error so x equal to {key} is accepted. Change only the comparison operator.")
    if scenario == 3:
        old = "from calc import double\n\ndef test_double():\n    pass\n"
        line = f"assert double({c}) == {2*c}"
        return "test", "test_calc.py", old, old.replace("pass", line), (
            f"Read test_calc.py. Replace only pass with {line}, preserving indentation.")
    old = f"# defaults\n{key} = {c}\nMINIMUM = {a}\n"
    return "edit", "settings.py", old, old.replace(str(c), str(b)), (
        f"Read settings.py. Set {key} to {b}. Preserve all other text and formatting.")


def prepare(root, count, seed, slots):
    if min(count, slots) < 1:
        raise ValueError("positive job count and slot limit required")
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    rng = random.Random(seed)
    tasks = []
    for i in range(count):
        kind, name, old, target, prompt = fixture(rng, i % 5)
        item = f"case-{i:05d}"
        directory = root/item
        directory.mkdir()
        (directory/name).write_text(old, encoding="utf-8")
        if kind == "test":
            (directory/"calc.py").write_text("def double(x):\n    return 2 * x\n")
        read = kind == "extract"
        check = {"equals": target} if read else {
            "file": name, "sha256": hashlib.sha256(target.encode()).hexdigest()}
        tasks.append(dict(id=item, cwd=item, kind=kind, task=prompt, read_only=read, check=check))
    data = dict(pool="pool/local-worker-swarm", slots=slots, tasks=tasks)
    (root/"start.json").write_text(json.dumps(data, indent=2))
    (root/"seed").write_text(str(seed))


def score(root, receipts, seconds):
    if not (0 < seconds < float("inf")):
        raise ValueError("invalid duration")
    data = json.loads((root/"start.json").read_text())
    rng = random.Random(int((root/"seed").read_text()))
    final = {r["id"]: r for r in receipts}
    hits = 0
    failures = []
    for i, spec in enumerate(data["tasks"]):
        kind, name, old, target, _ = fixture(rng, i % 5)
        item = f"case-{i:05d}"
        r = final.get(item, {})
        work = root/item
        expected = {name: old if kind == "extract" else target}
        if kind == "test":
            expected["calc.py"] = "def double(x):\n    return 2 * x\n"
        passed = (spec["id"] == item and r.get("success") is True
                  and (kind != "extract" or str(r.get("output", "")).strip() == target)
                  and not work.is_symlink() and work.is_dir()
                  and {p.name for p in work.iterdir()} == expected.keys()
                  and all(not (work/f).is_symlink() and (work/f).is_file()
                          and (work/f).read_bytes() == text.encode() for f, text in expected.items()))
        if passed:
            hits += 1
        else:
            failures.append(item)
    return dict(jobs=len(data["tasks"]), verified=hits, failures=failures,
                verified_per_minute=round(hits * 60 / seconds, 2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("--count", type=int, default=250)
    cli.add_argument("--seed", type=int, default=1)
    cli.add_argument("--slots", type=int, default=1)
    cli.add_argument("--receipts", type=Path, help="Score JSONL events with id, success and output")
    cli.add_argument("--seconds", type=float)
    args = cli.parse_args()
    if args.receipts:
        if args.seconds is None:
            cli.error("scoring requires --seconds")
        print(json.dumps(score(args.root, map(json.loads, args.receipts.read_text().splitlines()), args.seconds)))
    else:
        prepare(args.root, args.count, args.seed, args.slots)
