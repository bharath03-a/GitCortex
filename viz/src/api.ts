export interface RawNode {
  id: string;
  name: string;
  kind: string;
  file: string;
  start_line: number;
  end_line: number;
  qualified_name: string;
  loc: number;
  visibility: string;
  is_async: boolean;
  is_unsafe: boolean;
}

export interface RawEdge {
  src: string;
  dst: string;
  kind: string;
  line?: number | null;
  confidence?: "extracted" | "resolved" | "inferred";
}

export interface GraphData {
  nodes: RawNode[];
  edges: RawEdge[];
}

export async function fetchGraphData(): Promise<GraphData> {
  const r = await fetch("/data");
  if (!r.ok) throw new Error(`/data returned ${r.status}`);
  return r.json();
}

export interface GraphReadiness {
  state: string;
  next_action: string;
  only_uncommitted_edits: boolean;
  includes_uncommitted_edits?: boolean;
}

export interface GraphManifest {
  branch: string;
  repo_name: string;
  snapshot: string | null;
  /** Changes whenever the graph does, even at the same commit. */
  epoch?: number;
  readiness?: GraphReadiness;
  total_nodes: number;
  total_edges: number;
  nodes_by_kind: [string, number][];
  edges_by_kind: [string, number][];
  recommended_chunk: number;
  max_chunk: number;
}

export interface GraphLoadProgress {
  stage: "nodes" | "edges" | "complete";
  repoName: string;
  snapshot: string | null;
  /** Changes whenever the graph does, even at the same commit. */
  epoch?: number;
  readiness?: GraphReadiness;
  loadedNodes: number;
  loadedEdges: number;
  totalNodes: number;
  totalEdges: number;
}

interface NodePage {
  branch: string;
  snapshot: string | null;
  /** Changes whenever the graph does, even at the same commit. */
  epoch?: number;
  offset: number;
  count: number;
  next_offset: number | null;
  nodes: RawNode[];
}

interface EdgePage {
  branch: string;
  snapshot: string | null;
  /** Changes whenever the graph does, even at the same commit. */
  epoch?: number;
  offset: number;
  count: number;
  next_offset: number | null;
  edges: RawEdge[];
}

async function fetchJson<T>(url: string, signal?: AbortSignal): Promise<T> {
  const response = await fetch(url, { signal });
  if (!response.ok) throw new Error(`${url} returned ${response.status}`);
  const value = (await response.json()) as T & { error?: string };
  if (value.error) throw new Error(value.error);
  return value;
}

type GraphVersion = Pick<GraphManifest, "snapshot" | "epoch">;

export function isSameGraph(a: GraphVersion, b: GraphVersion) {
  return a.snapshot === b.snapshot && a.epoch === b.epoch;
}

function assertSameGraph(expected: GraphVersion, actual: GraphVersion) {
  if (!isSameGraph(expected, actual)) {
    throw new Error(
      "The graph changed while it was loading. Refreshing it from a new snapshot is required.",
    );
  }
}

export async function fetchGraphManifest(
  branch: string,
  signal?: AbortSignal,
): Promise<GraphManifest> {
  return fetchJson(`/api/graph/manifest?${new URLSearchParams({ branch })}`, signal);
}

/** Progressively load a complete branch graph in deterministic bounded pages. */
export async function loadGraphData(
  branch: string,
  onProgress: (data: GraphData, progress: GraphLoadProgress) => void,
  signal?: AbortSignal,
): Promise<GraphData> {
  const manifest = await fetchGraphManifest(branch, signal);
  const chunk = Math.min(manifest.recommended_chunk, manifest.max_chunk);
  const nodes: RawNode[] = [];
  const edges: RawEdge[] = [];

  for (let offset = 0; offset < manifest.total_nodes; offset += chunk) {
    const page = await fetchJson<NodePage>(
      `/api/graph/nodes?${new URLSearchParams({ branch, offset: String(offset), limit: String(chunk) })}`,
      signal,
    );
    assertSameGraph(manifest, page);
    nodes.push(...page.nodes);
    onProgress(
      { nodes: nodes.slice(), edges },
      {
        stage: "nodes",
        repoName: manifest.repo_name,
        snapshot: manifest.snapshot,
        epoch: manifest.epoch,
        readiness: manifest.readiness,
        loadedNodes: nodes.length,
        loadedEdges: 0,
        totalNodes: manifest.total_nodes,
        totalEdges: manifest.total_edges,
      },
    );
  }

  for (let offset = 0; offset < manifest.total_edges; offset += chunk) {
    const page = await fetchJson<EdgePage>(
      `/api/graph/edges?${new URLSearchParams({ branch, offset: String(offset), limit: String(chunk) })}`,
      signal,
    );
    assertSameGraph(manifest, page);
    edges.push(...page.edges);
    onProgress(
      { nodes, edges: edges.slice() },
      {
        stage: "edges",
        repoName: manifest.repo_name,
        snapshot: manifest.snapshot,
        epoch: manifest.epoch,
        readiness: manifest.readiness,
        loadedNodes: nodes.length,
        loadedEdges: edges.length,
        totalNodes: manifest.total_nodes,
        totalEdges: manifest.total_edges,
      },
    );
  }

  const data = { nodes, edges };
  onProgress(data, {
    stage: "complete",
    repoName: manifest.repo_name,
    snapshot: manifest.snapshot,
    epoch: manifest.epoch,
    readiness: manifest.readiness,
    loadedNodes: nodes.length,
    loadedEdges: edges.length,
    totalNodes: manifest.total_nodes,
    totalEdges: manifest.total_edges,
  });
  return data;
}

export interface DeepCallersHop {
  hop: number;
  nodes: RawNode[];
}

export interface DeepCallersResult {
  id: string;
  depth: number;
  risk_level: string;
  inferred_omitted?: number | null;
  truncated: boolean;
  hops: DeepCallersHop[];
}

export interface NeighborhoodResult extends GraphData {
  seed_id: string;
  branch: string;
  direction: "in" | "out" | "both";
  limit: number;
  limit_reached: boolean;
}

export async function fetchNeighborhood(
  id: string,
  branch: string,
  direction: "in" | "out" | "both" = "both",
  limit = 500,
  signal?: AbortSignal,
): Promise<NeighborhoodResult> {
  const params = new URLSearchParams({ branch, direction, limit: String(limit) });
  return fetchJson(`/api/neighborhood/${encodeURIComponent(id)}?${params}`, signal);
}

export async function fetchDeepCallers(
  id: string,
  branch: string,
  depth = 3,
): Promise<DeepCallersResult> {
  const params = new URLSearchParams({ branch, depth: String(depth) });
  return fetchJson(`/api/callers-by-id/${encodeURIComponent(id)}?${params}`);
}

export interface BranchListResult {
  active: string;
  branches: string[];
  last_sha: string | null;
}

export interface UnusedResult {
  count: number;
  nodes: RawNode[];
}

export async function fetchUnused(branch: string, kind?: string): Promise<UnusedResult> {
  const params = new URLSearchParams({ branch });
  if (kind) params.set("kind", kind);
  const url = `/api/unused${params.toString() ? "?" + params.toString() : ""}`;
  const r = await fetch(url);
  if (!r.ok) throw new Error(`/api/unused returned ${r.status}`);
  return r.json();
}

export async function fetchBranches(signal?: AbortSignal): Promise<BranchListResult> {
  const r = await fetch("/api/branches", { signal });
  if (!r.ok) throw new Error(`/api/branches returned ${r.status}`);
  return r.json();
}

export interface BranchDiffResult {
  base: string;
  head: string;
  added_nodes: RawNode[];
  removed_node_ids: string[];
  added_edges: RawEdge[];
  removed_edges: Pick<RawEdge, "src" | "dst" | "kind">[];
}

export async function fetchBranchDiff(base: string, head: string): Promise<BranchDiffResult> {
  const params = new URLSearchParams({ base, head });
  const r = await fetch(`/api/branch-diff?${params.toString()}`);
  if (!r.ok) throw new Error(`/api/branch-diff returned ${r.status}`);
  return r.json();
}

export interface FileHotspot {
  path: string;
  touches: number;
  additions: number;
  deletions: number;
  last_changed: number;
}

export interface HotFilesResult {
  branch: string;
  scanned_commits: number;
  commit_limit: number;
  files: FileHotspot[];
}

export async function fetchHotFiles(
  branch: string,
  commits = 500,
  limit = 25,
): Promise<HotFilesResult> {
  const params = new URLSearchParams({ branch, commits: String(commits), limit: String(limit) });
  return fetchJson(`/api/history/hot-files?${params}`);
}

export interface GodNodesResult {
  count: number;
  nodes: (RawNode & { in_degree: number })[];
  min_in_degree: number;
}

export async function fetchGodNodes(branch: string, minInDegree?: number): Promise<GodNodesResult> {
  const params = new URLSearchParams({ branch });
  if (minInDegree !== undefined) params.set("min_in_degree", String(minInDegree));
  const url = `/api/god_nodes${params.toString() ? "?" + params.toString() : ""}`;
  const r = await fetch(url);
  if (!r.ok) throw new Error(`/api/god_nodes returned ${r.status}`);
  return r.json();
}
