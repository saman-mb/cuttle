import unittest
from routing_eval import cases, score


class RoutingTests(unittest.TestCase):
    def test_split_and_grading(self):
        rows = list(cases())
        self.assertEqual(len({r["prompt"] for r in rows}), 512)
        self.assertEqual(len({r["id"] for r in rows}), 512)
        self.assertEqual(score(rows, rows)["holdout"]["profile"], 128)
        self.assertEqual(score(rows, [])["dev"]["missing"], 384)
        self.assertEqual(score(rows, [{"id": rows[0]["id"], "tier": "invalid"}])["dev"]["tier"], 0)
        with self.assertRaises(ValueError):
            score(rows, rows * 2)

    def test_routing_policy(self):
        rows = list(cases())
        self.assertEqual(sum(r["speed_role"] == "coder" for r in rows), 128)
        self.assertEqual(sum(r["intelligence_role"] == "fast" for r in rows), 128)
        self.assertEqual(sum(r["profile"] == "speed" for r in rows), 256)
