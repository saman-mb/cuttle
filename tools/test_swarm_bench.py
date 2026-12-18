import json
import tempfile
import unittest
from pathlib import Path

import swarm_bench as bench


class SwarmFixtures(unittest.TestCase):
    def test_disjoint_and_reproducible(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b = Path(tmp)/"a", Path(tmp)/"b"
            for root in (a,b):
                bench.prepare(root, 240, 98, 24)
            data = json.loads((a/"start.json").read_text())
            self.assertEqual(data,json.loads((b/"start.json").read_text()))
            self.assertEqual(len({t["cwd"] for t in data["tasks"]}),240)
            self.assertEqual(bench.score(a,[],10)["verified"],0)
            with self.assertRaises(FileExistsError):
                bench.prepare(a,1,1,1)

    def test_strict_score_and_duplicate_handling(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)/"cases"
            bench.prepare(root,10,43,10)
            spec=json.loads((root/"start.json").read_text())["tasks"]
            t=next(t for t in spec if t["kind"]=="extract")
            attempt={"id":t["id"],"output":t["check"]["equals"],"success":True}
            s=bench.score(root,[attempt,attempt],30)
            self.assertEqual(s["verified"],1)
            self.assertEqual(s["verified_per_minute"],2)
            self.assertEqual(bench.score(root,[dict(attempt,output="Done")],30)["verified"],0)
