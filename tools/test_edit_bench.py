import json
from pathlib import Path
import tempfile
import unittest

import edit_bench as bench


class EditTrials(unittest.TestCase):
    def test_balanced_private_answers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "trial"
            bench.prepare(root, 100, 7, 8)
            jobs = json.loads((root / "start.json").read_text())["tasks"]
            self.assertEqual(len(set(t["cwd"] for t in jobs)), 100)
            self.assertEqual(sum(t["kind"] == "test" for t in jobs), 20)
            self.assertTrue(all("check" not in t for t in jobs))
            self.assertEqual(bench.score(root, [], 1)["verified"], 0)
            for i, t in enumerate(jobs):
                c = bench.case(7, i)
                self.assertNotIn(c["target"].strip(), t["task"])
                (root / t["cwd"] / c["file"]).write_text(c["target"])
            receipts = [dict(id=t["id"], success=True) for t in jobs]
            self.assertEqual(bench.score(root, receipts, 60)["verified"], 100)
            (root / jobs[0]["cwd"] / "extra").touch()
            self.assertEqual(bench.score(root, receipts, 60)["verified"], 99)

    def test_syntax_only_or_overwrite_does_not_pass(self):
        self.assertFalse(bench.matches("print('passed')", "assert add(1) == 2"))
        self.assertFalse(bench.matches("if", "x = 1"))
        self.assertTrue(bench.matches("x=1 # note", "x = 1"))

    def test_distinguishes_context_failures_and_unreported_retries(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "trial"
            bench.prepare(root, 1, 6, 1)
            event = {"id": "job-0000", "success": False, "context_errors": 1, "errors": 4}
            self.assertEqual(bench.score(root, [event], 1)["context_errors"], 1)
            self.assertRaises(ValueError, bench.score, root, [dict(event, id="unknown")], 1)
            self.assertRaises(ValueError, bench.score, root, [dict(event, success="yes")], 1)

    def test_recovery_is_separate_from_independent_success(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "trial"
            bench.prepare(root, 1, 4, 1)
            c = bench.case(4, 0)
            t = json.loads((root / "start.json").read_text())["tasks"][0]
            (root / t["cwd"] / c["file"]).write_text(c["target"])
            attempts = [dict(id=t["id"], success=False, errors=4),
                        dict(id=t["id"], success=True, rescued=True)]
            r = bench.score(root, attempts, 2)
            self.assertEqual((r["first_pass"], r["verified"], r["rescued"], r["errors"]), (0,1,1,4))
            self.assertEqual(r["independent_per_minute"], 0)
