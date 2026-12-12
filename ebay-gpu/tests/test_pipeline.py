"""Offline tests: no eBay keys needed. Run: python -m unittest discover -s tests"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from ebaygpu import catalog, collect, store  # noqa: E402


def item(iid, title, price, ship="0.00", cond="3000", ends=None):
    d = {"itemId": iid, "title": title, "price": {"value": price, "currency": "USD"},
         "conditionId": cond, "shippingOptions": [{"shippingCost": {"value": ship, "currency": "USD"}}],
         "seller": {"username": "s", "feedbackScore": 10}, "itemWebUrl": f"https://ebay.com/itm/{iid}"}
    if ends:
        d["itemEndDate"] = ends
    return d


class FakeBrowse:
    def __init__(self, pages):
        self.pages = pages
        self.calls = 0
        self.truncated = False

    def search(self, q, max_pages=3):
        for page in self.pages[q]:
            self.calls += 1
            yield from page


class Classify(unittest.TestCase):
    def test_specific_before_general(self):
        c = catalog.classify
        self.assertEqual(c("MSI RTX 4070 Ti SUPER 16GB Gaming X"), "rtx4070tis")
        self.assertEqual(c("ASUS TUF RTX 4070 Ti 12GB"), "rtx4070ti")
        self.assertEqual(c("Gigabyte RTX 4070 Super Windforce"), "rtx4070s")
        self.assertEqual(c("NVIDIA GeForce RTX 4070 12GB"), "rtx4070")
        self.assertEqual(c("EVGA RTX 3080 FTW3 12GB LHR"), "rtx3080_12")
        self.assertEqual(c("NVIDIA Tesla P40 24GB GDDR5"), "p40")
        self.assertEqual(c("NVIDIA A100 80GB PCIe"), "a100_80")
        self.assertEqual(c("Sapphire Pulse RX 7900 XTX 24GB"), "rx7900xtx")
        self.assertEqual(c("PNY RTX A4000 16GB"), "rtxa4000")

    def test_junk(self):
        c = catalog.classify
        self.assertIsNone(c("RTX 4090 FOR PARTS no display"))
        self.assertIsNone(c("EKWB water block for RTX 3090 FE"))
        self.assertIsNone(c("RTX 3080 empty box only"))
        self.assertIsNone(c("Gaming PC i7 RTX 4070 32GB RAM"))
        self.assertIsNone(c("Lot of 4 RTX 3060"))
        self.assertIsNone(c("GTX 1080 8GB"))  # not tracked


class Pipeline(unittest.TestCase):
    def setUp(self):
        self.db = store.connect(":memory:")

    def test_pass_sold_and_rollup(self):
        p1 = FakeBrowse({"rtx 3090": [[
            item("1", "RTX 3090 Founders 24GB", "700.00", "20.00"),
            item("2", "EVGA RTX 3090 FTW3", "750.00"),
            item("3", "RTX 3090 Ti 24GB", "900.00"),           # other model, skipped
            item("4", "RTX 3090 for parts", "200.00"),          # junk
            item("5", "Zotac RTX 3090 Trinity", "9999.00"),     # outlier, trimmed in rollup
            item("6", "RTX 3090 auction-ending", "650.00", ends="2000-01-01T00:00:00Z"),
        ]]})
        r = collect.run_pass(self.db, p1, "rtx3090")
        self.assertEqual((r["seen"], r["kept"]), (6, 4))
        self.assertEqual(self.db.execute("SELECT total FROM listing WHERE item_id='1'").fetchone()[0], 720.0)

        # Second pass: #1 cheaper, #2 vanished (GTC -> likely sold), #6 vanished after its end (not sold).
        p2 = FakeBrowse({"rtx 3090": [[
            item("1", "RTX 3090 Founders 24GB", "680.00", "20.00"),
            item("5", "Zotac RTX 3090 Trinity", "9999.00"),
        ]]})
        r = collect.run_pass(self.db, p2, "rtx3090")
        self.assertEqual(r["gone"], 2)
        sold = dict(self.db.execute("SELECT item_id, likely_sold FROM listing WHERE gone_at IS NOT NULL"))
        self.assertEqual(sold, {"2": 1, "6": 0})
        self.assertEqual(self.db.execute("SELECT old_total,new_total FROM price_change").fetchall(),
                         [(720.0, 700.0)])

        day = store.now()[:10]
        store.rollup(self.db, day)
        n, med, sold_n, sold_med = self.db.execute(
            "SELECT n, median, sold_n, sold_median FROM daily WHERE model='rtx3090' AND cond='used'").fetchone()
        self.assertEqual(sold_n, 1)
        self.assertEqual(sold_med, 750.0)
        self.assertGreaterEqual(n, 1)
        self.assertLess(med, 2000)  # 9999 outlier trimmed

    def test_truncated_pass_never_marks_sold(self):
        collect.run_pass(self.db, FakeBrowse({"tesla p40": [[item("9", "Tesla P40 24GB", "180.00")]]}), "p40")
        b = FakeBrowse({"tesla p40": [[]]})
        orig = b.search

        def trunc(q, max_pages=3):
            yield from orig(q, max_pages)
            b.truncated = True
        b.search = trunc
        r = collect.run_pass(self.db, b, "p40")
        self.assertFalse(r["complete"])
        self.assertEqual(r["gone"], 0)


if __name__ == "__main__":
    unittest.main()
