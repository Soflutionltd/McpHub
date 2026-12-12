"""Regression checks for the offline benchmark's clipped-result contract."""

from pathlib import Path
import runpy
import unittest
from unittest.mock import Mock


bench = runpy.run_path(str(Path(__file__).with_name("engine-bench.py")))


def clipped(handle, second=None):
    note = (
        "[McpHub] Result cut at 60000 of 262144 chars. To find something in the rest without "
        'reading it all: mcphub_call server "mcphub", tool "search_result", arguments '
        f'{{"handle":"{handle}","query":"words to find"}}. To read on: tool "read_result", '
        f'arguments {{"handle":"{second if second is not None else handle}","offset":60000}}.'
    )
    return {"content": [{"type": "text", "text": bench["PAYLOAD"][:60000]},
                        {"type": "text", "text": note}]}


class ClippedResultTest(unittest.TestCase):
    def test_decimal_boundaries_keep_real_sizes_and_original_digest(self):
        for digits in ("0", "1", "42", str(2**128 - 1)):
            response = clipped("r" + digits)
            original_bytes = len(bench["encode"](response))
            handle, size = bench["normalize_clipped"](response)
            self.assertEqual(handle, "r" + digits)
            self.assertEqual(size, {"bytes": original_bytes, "digits": len(digits)})
            self.assertEqual(bench["fingerprint"](response)["sha256"], bench["REFERENCE"]["client"]["large"])

    def test_reject_invalid_missing_extra_or_mismatched_handles(self):
        for invalid in ("", "r", "x1", "r-1", "r01", "r１", "r1 ", "r" + str(2**128), "r" + "1" * 40):
            with self.assertRaises(ValueError):
                bench["normalize_clipped"](clipped(invalid))
        with self.assertRaises(ValueError):
            bench["normalize_clipped"](clipped("r23", "r24"))
        for edit in ('"absent":"r23"', '"handle":"r23","handle":"r23"'):
            response = clipped("r23")
            note = response["content"][1]
            note["text"] = note["text"].replace('"handle":"r23"', edit, 1)
            with self.assertRaises(ValueError):
                bench["normalize_clipped"](response)

    def test_same_length_changes_outside_handles_still_change_the_digest(self):
        for index, before, after in ((0, "0", "1"), (1, "60000", "60001")):
            response = clipped("r23")
            block = response["content"][index]
            block["text"] = block["text"].replace(before, after, 1)
            bench["normalize_clipped"](response)
            self.assertNotEqual(bench["fingerprint"](response)["sha256"], bench["REFERENCE"]["client"]["large"])

    def test_compare_accounts_for_only_two_decimal_widths(self):
        sizes = [{"bytes": 60436, "digits": 39}, {"bytes": 60434, "digits": 38}]
        original = bench["fingerprint"](clipped("r1"))
        large = {**original, "bytes": 60436, "agent_sizes": sizes}
        report = {"workload": {"agents": 2}, "content": {"client": {"large": large}}}
        self.assertEqual(bench["comparable_content"](report, "client"), {"large": original})
        sizes[1]["bytes"] += 2
        with self.assertRaises(ValueError):
            bench["comparable_content"](report, "client")

    def test_readback_rejects_wrong_slice_or_footer(self):
        expected_footer = "[McpHub] chars 60000 to 120000 of 262144. Next offset: 120000."
        for text, footer in (("wrong", expected_footer), (bench["PAYLOAD"][60000:120000], "wrong")):
            agent = Mock()
            agent.rpc.return_value = {"content": [{"type": "text", "text": text},
                                                   {"type": "text", "text": footer}]}
            with self.assertRaisesRegex(ValueError, "read_result at offset 60000"):
                bench["Agent"].check_continuation(agent, "r23")


if __name__ == "__main__":
    unittest.main()
