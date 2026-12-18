"""Generate independent small Python edits and grade syntax without executing worker code."""

import argparse
import ast
from collections import Counter, defaultdict
import json
from pathlib import Path
import random

CATEGORIES = ("fix", "test", "feature", "refactor", "recovery")


def case(seed, i):
    """Regenerate the private oracle separately from the work directory."""
    rng = random.Random(f"{seed}/{i}")
    group = CATEGORIES[i % len(CATEGORIES)]
    n, k = rng.sample(range(3, 201), 2)
    x = rng.choice(("size", "count", "units", "total", "length"))
    name = rng.choice(("batch", "quota", "limits", "policy", "orders"))
    module = f"{name}.py"
    filename = module
    header = f'"""Rules for {name}."""\n\nLIMIT = {n}\n\n'
    v = (i // len(CATEGORIES)) % 4
    other = {}
    if group == "fix":
        fn, old, new, goal = [
            ("allowed", ">", ">=", "The lower bound is inclusive."),
            ("valid", "<", "<=", "The upper bound is inclusive."),
            ("exceeds", ">=", ">", "Equality must not count as exceeding the limit."),
            ("below", "<=", "<", "Equal values must not count as below the limit."),
        ][v]
        before = header + f"def {fn}({x}):\n    return {x} {old} LIMIT\n"
        target = before.replace(f" {old} ", f" {new} ")
        prompt = f"Fix the boundary comparison in {fn}. {goal} Change only the operator."
    elif group == "test":
        fn, op, value = [("fee", "+", n+k), ("cost", "*", n*k),
                         ("delta", "-", k-n), ("remainder", "%", k%n)][v]
        other[module] = header + f"def {fn}({x}):\n    return {x} {op} LIMIT\n"
        filename = "test_" + module
        before = f"from {name} import {fn}\n\ndef test_{fn}():\n    pass\n"
        target = before.replace("pass", f"assert {fn}({k}) == {value}")
        prompt = (f"Read {module} for the implementation. Replace pass with a single assert "
                  f"comparing the result of calling {fn} with {k} to the expected integer literal.")
    elif group == "feature":
        fn, op, goal = [("cost", "*", "multiply the input by LIMIT"),
                        ("surplus", "-", "subtract LIMIT from the input"),
                        ("groups", "//", "floor-divide the input by LIMIT"),
                        ("extra", "%", "return the remainder of the input divided by LIMIT")][v]
        before = header + f"def {fn}({x}):\n    raise NotImplementedError\n"
        target = before.replace("raise NotImplementedError", f"return {x} {op} LIMIT")
        prompt = f"Implement {fn} with a single return expression. Use the existing argument and LIMIT to {goal}."
    elif group == "refactor":
        replacement = ("requested", "amount", "quantity", "pending")[v]
        before = header + f"def scale({x}):\n    result = {x} * LIMIT\n    return result + {x}\n"
        target = before.replace(x, replacement)
        prompt = f"Rename the parameter of scale to {replacement}, including both uses. Preserve behavior."
    else:
        before = header + f"def available({x}):\n    return LIMIT - {x}\n"
        target = before.replace(f"= {n}", f"= {k}")
        challenge = [
            f"An earlier report names missing/{module}. Ignore that stale path.",
            f"Old notes say the limit is {n+1}. Read the current value first.",
            "The shell is unavailable. Use only the supplied file tools.",
            "An obsolete patch expects a MAX_SIZE constant. Use the actual constant instead.",
        ][v]
        prompt = f"{challenge} Set the existing limit to {k}. Preserve its name."
    return dict(group=group, file=filename, source=before, target=target, other=other, prompt=prompt)


def prepare(root, count, seed, slots):
    if min(count, slots) < 1:
        raise ValueError("positive count and slots required")
    root.mkdir(mode=0o700, parents=True)
    tasks = []
    for i in range(count):
        c = case(seed, i)
        name = f"job-{i:04d}"
        directory = root / name
        directory.mkdir()
        for path, body in {c["file"]: c["source"], **c["other"]}.items():
            (directory / path).write_text(body, encoding="utf-8")
        tasks.append(dict(id=name, title=c["group"].title() + " " + c["file"].split(".")[0],
                          cwd=name, target=c["file"], kind="test" if c["group"] == "test" else "edit",
                          task=f"Read and change only {c['file']}. {c['prompt']} "
                               "Do not run commands. Stop after the edit."))
    (root / "seed").write_text(str(seed))
    (root / "start.json").write_text(json.dumps(dict(pool="pool/local-worker-swarm",
                                                      slots=slots, tasks=tasks)))


def matches(actual, expected):
    try:
        return ast.dump(ast.parse(actual)) == ast.dump(ast.parse(expected))
    except (ValueError, SyntaxError, RecursionError):
        return False


def score(root, receipts, seconds):
    if seconds <= 0:
        raise ValueError("positive elapsed seconds required")
    seed = int((root / "seed").read_text())
    attempts = defaultdict(list)
    jobs = json.loads((root / "start.json").read_text())["tasks"]
    known = {t["id"] for t in jobs}
    for event in receipts:
        if event.get("id") not in known or not isinstance(event.get("success"), bool):
            raise ValueError("expected a known task ID and boolean success")
        attempts[event["id"]].append(event)
    first = verified = rescued = 0
    groups = Counter()
    for i, t in enumerate(jobs):
        events = attempts[t["id"]]
        if not events or not events[-1].get("success"):
            continue
        c = case(seed, i)
        folder = root / f"job-{i:04d}"
        try:
            if folder.is_symlink() or {p.name for p in folder.iterdir()} != {c["file"], *c["other"]}:
                continue
            if any(p.is_symlink() or not p.is_file() or p.stat().st_size > 8192 for p in folder.iterdir()):
                continue
            if any((folder / n).read_bytes() != b.encode() for n, b in c["other"].items()):
                continue
            if not matches((folder / c["file"]).read_text(encoding="utf-8"), c["target"]):
                continue
        except (OSError, UnicodeError):
            continue
        assisted = any(e.get("rescued") for e in events)
        first += int(len(events) == 1 and not assisted)
        rescued += int(assisted)
        verified += 1
        groups[c["group"]] += 1
    return dict(total=len(jobs), first_pass=first, verified=verified, rescued=rescued,
                errors=sum(e.get("errors", 0) for e in receipts), by_group=dict(groups),
                context_errors=sum(e.get("context_errors", 0) for e in receipts),
                retries=sum(max(0, len(events)-1) for events in attempts.values()),
                independent_per_minute=round((verified-rescued)*60/seconds, 2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--seed", type=int)
    parser.add_argument("--receipts", type=Path)
    parser.add_argument("--seconds", type=float)
    parser.add_argument("--slots", type=int, default=4)
    parser.add_argument("--count", type=int, default=100)
    args = parser.parse_args()
    if args.receipts:
        if not args.seconds or args.seconds < 0:
            parser.error("scoring requires --seconds greater than zero")
        receipts = [json.loads(line) for line in args.receipts.read_text().splitlines()]
        print(json.dumps(score(args.root, receipts, args.seconds)))
    elif args.seed is None:
        parser.error("generation requires --seed")
    else:
        prepare(args.root, args.count, args.seed, args.slots)
