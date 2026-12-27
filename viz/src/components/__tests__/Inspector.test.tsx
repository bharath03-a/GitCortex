import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { DeepCallersResult, RawNode } from "../../api";
import { fetchDeepCallers } from "../../api";
import { Inspector } from "../Inspector";

vi.mock("../../api", () => ({ fetchDeepCallers: vi.fn() }));

const node = {
  id: "n1",
  name: "smear",
  qualified_name: "A::smear",
  kind: "method",
  file: "app.py",
  start_line: 1,
  end_line: 2,
} as RawNode;

function openDeepCallers(inferred_omitted: number, truncated = false) {
  const result: DeepCallersResult = {
    id: "n1",
    depth: 3,
    risk_level: "LOW",
    truncated,
    inferred_omitted,
    hops: [{ hop: 1, nodes: [] }],
  };
  vi.mocked(fetchDeepCallers).mockResolvedValue(result);
  render(
    <Inspector
      node={node}
      data={{ nodes: [node], edges: [] }}
      onClose={() => {}}
      onSelect={() => {}}
      depth={1}
      onDepthChange={() => {}}
      branch="main"
      hotspot={null}
    />,
  );
  fireEvent.click(screen.getByRole("tab", { name: /deep/i }));
}

describe("Inspector deep callers", () => {
  afterEach(cleanup);

  it("reports hidden name-only callers instead of claiming there are none", async () => {
    openDeepCallers(1);
    expect(await screen.findByText(/1 unverified name-only caller not shown/)).toBeTruthy();
    expect(screen.getByText("No verified callers found")).toBeTruthy();
  });

  it("says no callers only when nothing was hidden", async () => {
    openDeepCallers(0);
    expect(await screen.findByText("No callers found")).toBeTruthy();
    expect(screen.queryByText(/not shown/)).toBeNull();
  });

  it("does not call hidden callers name-only when the search was cut short", async () => {
    openDeepCallers(1, true);
    expect(await screen.findByText(/Other callers are not shown/)).toBeTruthy();
    expect(screen.queryByText(/name-only/)).toBeNull();
  });
});
