import unittest

import mcp_overhead


class SummarizeTest(unittest.TestCase):
    def test_counts_instructions_and_each_tool_schema(self):
        init = {"instructions": "x" * 40, "serverInfo": {"name": "gcx"}}
        tools = {"tools": [{"name": "gcx", "description": "d" * 30},
                           {"name": "search_code", "inputSchema": {"type": "object"}}]}
        report = mcp_overhead.summarize(init, tools)
        self.assertEqual(report["instructions_bytes"], 40)
        self.assertEqual([t["name"] for t in report["tools"]], ["gcx", "search_code"])
        self.assertEqual(report["tools_bytes"], sum(t["bytes"] for t in report["tools"]))
        self.assertEqual(report["approx_tokens"], (report["tools_bytes"] + 40) // 4)

    def test_missing_instructions_count_as_zero(self):
        report = mcp_overhead.summarize({}, {"tools": []})
        self.assertEqual(report["instructions_bytes"], 0)
        self.assertEqual(report["approx_tokens"], 0)


if __name__ == "__main__":
    unittest.main()
