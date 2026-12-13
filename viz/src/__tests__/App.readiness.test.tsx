import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../App";
import { READINESS_INTERVAL_MS, READINESS_TIMEOUT_MS } from "../hooks/useReadiness";

const READY = { state: "ready", next_action: "", only_uncommitted_edits: false };
const STALE = { state: "stale", next_action: "Run gcx hook.", only_uncommitted_edits: false };
const EDITED = {
  state: "unverified",
  next_action: "Commit the edits.",
  only_uncommitted_edits: true,
};
const NODE = {
  id: "n1",
  name: "greet",
  kind: "function",
  file: "src/lib.rs",
  start_line: 1,
  end_line: 2,
  qualified_name: "greet",
  loc: 2,
  visibility: "pub",
  is_async: false,
  is_unsafe: false,
};

type Manifest = () => Promise<Response>;
let manifest: Manifest;
let requests: string[];

const respond = (value: unknown) => Promise.resolve(new Response(JSON.stringify(value)));
const manifestWith =
  (readiness: unknown, snapshot = "abc", epoch = 1): Manifest =>
  () =>
    respond({
      branch: "main",
      repo_name: "repo",
      snapshot,
      epoch,
      readiness,
      total_nodes: 1,
      total_edges: 0,
      nodes_by_kind: [],
      edges_by_kind: [],
      recommended_chunk: 100,
      max_chunk: 100,
    });

const countOf = (path: string) => requests.filter((url) => url.startsWith(path)).length;
const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
const notice = () => screen.queryByRole("status")?.textContent ?? null;

async function openCleanViewer() {
  manifest = manifestWith(READY);
  render(<App />);
  await advance(0);
  await advance(0);
  expect(countOf("/api/graph/nodes")).toBe(1);
  expect(countOf("/api/graph/manifest")).toBe(1);
  expect(notice()).toBeNull();
}

beforeEach(() => {
  vi.useFakeTimers();
  requests = [];
  vi.stubGlobal(
    "Worker",
    class {
      postMessage() {}
      terminate() {}
    },
  );
  vi.stubGlobal("localStorage", { getItem: () => null, setItem: () => {} });
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
  vi.stubGlobal(
    "fetch",
    vi.fn((url: string, init?: RequestInit) => {
      requests.push(url);
      if (url.startsWith("/api/graph/manifest")) {
        return new Promise<Response>((resolve, reject) => {
          init?.signal?.addEventListener("abort", () =>
            reject(new DOMException("aborted", "AbortError")),
          );
          manifest().then(resolve, reject);
        });
      }
      if (url.startsWith("/api/graph/nodes")) {
        return respond({
          branch: "main",
          snapshot: "abc",
          epoch: 1,
          offset: 0,
          count: 1,
          next_offset: null,
          nodes: [NODE],
        });
      }
      return respond({ active: "main", last_sha: "abc", branches: ["main"] });
    }),
  );
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("open viewer readiness", () => {
  it("shows a commit made after load at the next interval without refetching the graph", async () => {
    await openCleanViewer();
    manifest = manifestWith(STALE);
    await advance(READINESS_INTERVAL_MS - 1);
    expect(notice()).toBeNull();
    await advance(1);
    expect(notice()).toBe("Graph not current (stale)");
    expect(countOf("/api/graph/nodes")).toBe(1);
  });

  it("checks on window focus and clears the notice once the graph is ready again", async () => {
    await openCleanViewer();
    manifest = manifestWith(EDITED);
    fireEvent.focus(window);
    await advance(0);
    expect(notice()).toBe("Uncommitted edits are not included");
    manifest = manifestWith(READY);
    fireEvent.focus(window);
    await advance(0);
    expect(notice()).toBeNull();
    expect(countOf("/api/graph/nodes")).toBe(1);
  });

  it("does not stay clean when a check fails, and recovers", async () => {
    await openCleanViewer();
    manifest = () => Promise.reject(new TypeError("connection refused"));
    await advance(READINESS_INTERVAL_MS);
    expect(notice()).toBe("Could not check whether the graph is current");
    manifest = manifestWith(READY);
    await advance(READINESS_INTERVAL_MS);
    expect(notice()).toBeNull();
  });

  it("does not stay clean when a check hangs", async () => {
    await openCleanViewer();
    manifest = () => new Promise(() => {});
    await advance(READINESS_INTERVAL_MS + READINESS_TIMEOUT_MS);
    expect(notice()).toBe("Could not check whether the graph is current");
  });

  it("flags a graph replaced behind the open page even if the new one is ready", async () => {
    await openCleanViewer();
    manifest = manifestWith(READY, "def");
    fireEvent.focus(window);
    await advance(0);
    expect(notice()).toBe("Graph not current (stale)");
  });

  it("flags a graph re-indexed at the same commit", async () => {
    await openCleanViewer();
    manifest = manifestWith(READY, "abc", 2);
    fireEvent.focus(window);
    await advance(0);
    expect(notice()).toBe("Graph not current (stale)");
  });

  it("says when the graph includes uncommitted edits", async () => {
    await openCleanViewer();
    manifest = manifestWith({
      ...EDITED,
      only_uncommitted_edits: false,
      includes_uncommitted_edits: true,
    });
    fireEvent.focus(window);
    await advance(0);
    expect(notice()).toBe("Includes uncommitted edits");
  });

  it("shares one request between overlapping triggers and pauses while hidden", async () => {
    await openCleanViewer();
    fireEvent.focus(window);
    fireEvent(document, new Event("visibilitychange"));
    await advance(0);
    expect(countOf("/api/graph/manifest")).toBe(2);
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    await advance(READINESS_INTERVAL_MS * 3);
    expect(countOf("/api/graph/manifest")).toBe(2);
  });

  it("stops checking after unmount", async () => {
    await openCleanViewer();
    cleanup();
    fireEvent.focus(window);
    await advance(READINESS_INTERVAL_MS * 2);
    expect(countOf("/api/graph/manifest")).toBe(1);
  });
});
