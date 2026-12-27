import { useEffect, useMemo, useState } from "react";
import { ChevronRight, ExternalLink, X } from "lucide-react";
import type { DeepCallersResult, FileHotspot, GraphData, RawNode } from "../api";
import { fetchDeepCallers } from "../api";
import { KIND_COLOR, KIND_LABEL } from "../theme/colors";

type Tab = "local" | "deep";

interface Props {
  node: RawNode;
  data: GraphData | null;
  onClose: () => void;
  onSelect: (n: RawNode) => void;
  depth: number;
  onDepthChange: (d: number) => void;
  branch: string;
  hotspot: FileHotspot | null;
}

const VISIBILITY_LABEL: Record<string, string> = {
  pub: "Exposed",
  pub_crate: "Package/internal",
  private: "Local/private",
};

const RISK_TONE: Record<string, string> = {
  LOW: "text-(--color-good) bg-[#2F6F5E]/10",
  MEDIUM: "text-(--color-warn) bg-[#8A6D28]/10",
  HIGH: "text-(--color-accent-text) bg-(--color-accent-soft)",
  CRITICAL: "text-(--color-bad) bg-[#B84B42]/10",
};

export function Inspector({
  node,
  data,
  onClose,
  onSelect,
  depth,
  onDepthChange,
  branch,
  hotspot,
}: Props) {
  const [tab, setTab] = useState<Tab>("local");
  const { callers, callees, uses } = useMemo(() => {
    const callers: RawNode[] = [];
    const callees: RawNode[] = [];
    const uses: RawNode[] = [];
    if (!data) return { callers, callees, uses };
    const byId = new Map(data.nodes.map((n) => [n.id, n]));
    for (const e of data.edges) {
      if (e.kind === "calls") {
        if (e.dst === node.id) {
          const n = byId.get(e.src);
          if (n) callers.push(n);
        } else if (e.src === node.id) {
          const n = byId.get(e.dst);
          if (n) callees.push(n);
        }
      } else if (e.kind === "uses" && e.src === node.id) {
        const n = byId.get(e.dst);
        if (n) uses.push(n);
      }
    }
    return { callers, callees, uses };
  }, [node, data]);

  const color = KIND_COLOR[node.kind] ?? "#89b4fa";
  const fileRel = node.file.split("/").slice(-4).join("/");

  return (
    <aside className="animate-fade-in flex w-[376px] max-w-[90vw] shrink-0 flex-col border-l border-(--color-border-subtle) bg-(--color-void-deep)">
      <div className="flex items-start justify-between gap-2 border-b border-(--color-border-subtle) p-4.5">
        <div className="min-w-0 flex-1">
          <div className="mb-1 flex items-center gap-2">
            <span className="size-2.5 shrink-0 rounded-full" style={{ background: color }} />
            <span className="text-ui-xs font-heading tracking-heading text-(--color-text-dim)">
              {KIND_LABEL[node.kind] ?? node.kind}
            </span>
          </div>
          <h2 className="break-words font-mono text-ui-base font-heading">{node.name}</h2>
          {node.qualified_name && node.qualified_name !== node.name && (
            <div className="mt-1 break-all font-mono text-ui-xs text-(--color-text-muted)">
              {node.qualified_name}
            </div>
          )}
        </div>
        <button
          onClick={onClose}
          aria-label="Close inspector"
          className="rounded-md p-1 text-(--color-text-muted) hover:text-(--color-text-primary)"
        >
          <X className="size-4" />
        </button>
      </div>

      <div className="border-b border-(--color-border-subtle) bg-(--color-elevated)/55 px-4 py-3">
        <a
          href={`vscode://file/${encodeURI(node.file)}:${node.start_line}`}
          title="Open in VS Code / Cursor"
          className="mb-2 flex items-start gap-1.5 text-(--color-text-muted) hover:text-(--color-accent-text)"
        >
          <span className="min-w-0 flex-1 break-all font-mono text-ui-xs">
            {`${fileRel}:${node.start_line}–${node.end_line}`}
          </span>
          <ExternalLink className="mt-0.5 size-3.5 shrink-0" />
        </a>
        <div className="flex flex-wrap gap-1.5">
          <Badge>{VISIBILITY_LABEL[node.visibility] ?? node.visibility}</Badge>
          <Badge>{node.loc} LOC</Badge>
          {node.is_async && <Badge tone="accent">async</Badge>}
          {node.is_unsafe && <Badge tone="warn">unsafe</Badge>}
          {hotspot && (
            <Badge tone="hot">
              {hotspot.touches} changes · +{hotspot.additions}/−{hotspot.deletions}
            </Badge>
          )}
        </div>
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <span
            id="neighborhood-label"
            className="text-ui-xs font-heading tracking-heading text-(--color-text-dim)"
          >
            Neighborhood
          </span>
          <div role="radiogroup" aria-labelledby="neighborhood-label" className="flex gap-1.5">
            {[1, 2, 3].map((d) => (
              <button
                key={d}
                role="radio"
                aria-checked={depth === d}
                onClick={() => onDepthChange(d)}
                className={`rounded px-2 py-0.5 text-ui-xs font-label transition-colors ${
                  depth === d
                    ? "bg-(--color-accent-soft) text-(--color-accent-text)"
                    : "text-(--color-text-muted) hover:text-(--color-text-primary)"
                }`}
              >
                {d}-hop
              </button>
            ))}
          </div>
        </div>
      </div>

      <div
        role="tablist"
        aria-label="Inspector tabs"
        className="flex border-b border-(--color-border-subtle) bg-(--color-void-deep) px-2"
      >
        <TabBtn
          id="tab-local"
          panelId="inspector-panel"
          active={tab === "local"}
          onClick={() => setTab("local")}
        >
          Local
        </TabBtn>
        <TabBtn
          id="tab-deep"
          panelId="inspector-panel"
          active={tab === "deep"}
          onClick={() => setTab("deep")}
        >
          Deep Callers
        </TabBtn>
      </div>

      <div
        id="inspector-panel"
        role="tabpanel"
        aria-labelledby={tab === "local" ? "tab-local" : "tab-deep"}
        className="flex-1 overflow-y-auto bg-(--color-void-deep) p-3"
      >
        {tab === "local" && (
          <>
            <NodeList title="Callers" nodes={callers} onSelect={onSelect} />
            <NodeList title="Callees" nodes={callees} onSelect={onSelect} />
            <NodeList title="Uses" nodes={uses} onSelect={onSelect} />
            {callers.length === 0 && callees.length === 0 && uses.length === 0 && <EmptyHint />}
          </>
        )}
        {tab === "deep" && (
          <DeepCallersPanel
            key={`${branch}\u0000${node.id}`}
            node={node}
            branch={branch}
            onSelect={onSelect}
          />
        )}
      </div>
    </aside>
  );
}

function DeepCallersPanel({
  node,
  branch,
  onSelect,
}: {
  node: RawNode;
  branch: string;
  onSelect: (n: RawNode) => void;
}) {
  const [result, setResult] = useState<DeepCallersResult | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const depth = 3;

  useEffect(() => {
    let cancelled = false;
    fetchDeepCallers(node.id, branch, depth)
      .then((nextResult) => {
        if (!cancelled) setResult(nextResult);
      })
      .catch((e: unknown) => {
        if (!cancelled) setError(String(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [node.id, branch, depth]);

  if (loading)
    return (
      <div className="px-2 py-4 text-ui-base text-(--color-text-muted)">
        Tracing callers up to depth {depth}…
      </div>
    );
  if (error) return <div className="px-2 py-4 text-ui-base text-(--color-bad)">{error}</div>;
  if (!result) return null;

  const total = result.hops.reduce((acc, h) => acc + h.nodes.length, 0);
  const omitted = result.inferred_omitted ?? 0;
  const tone = RISK_TONE[result.risk_level] ?? "text-(--color-text-muted)";

  return (
    <div>
      <div className="mb-3 flex items-center justify-between gap-2">
        <div className="text-ui-xs font-heading tracking-heading text-(--color-text-dim)">
          {total} affected · depth {result.depth}
        </div>
        <span className={`rounded px-2 py-0.5 text-ui-xs font-label ${tone}`}>
          {result.risk_level}
        </span>
      </div>
      {result.hops.map((h) => (
        <NodeList key={h.hop} title={`Hop ${h.hop}`} nodes={h.nodes} onSelect={onSelect} />
      ))}
      {result.truncated && (
        <div className="rounded border border-[#8A6D28]/20 bg-[#8A6D28]/8 px-2.5 py-2 text-ui-base text-(--color-warn)">
          Showing the first 500 affected symbols. Other callers are not shown.
        </div>
      )}
      {omitted > 0 && !result.truncated && (
        <div className="rounded border border-[#8A6D28]/20 bg-[#8A6D28]/8 px-2.5 py-2 text-ui-base text-(--color-warn)">
          {omitted} unverified name-only {omitted === 1 ? "caller" : "callers"} not shown.
        </div>
      )}
      {total === 0 && (
        <EmptyHint label={omitted > 0 ? "No verified callers found" : "No callers found"} />
      )}
    </div>
  );
}

function EmptyHint({ label = "No connections in current view" }: { label?: string }) {
  return <div className="px-2 py-6 text-center text-ui-base text-(--color-text-dim)">{label}</div>;
}

function TabBtn({
  children,
  active,
  onClick,
  id,
  panelId,
}: {
  children: React.ReactNode;
  active: boolean;
  onClick: () => void;
  id: string;
  panelId: string;
}) {
  return (
    <button
      role="tab"
      id={id}
      aria-selected={active}
      aria-controls={panelId}
      onClick={onClick}
      className={`px-3 py-2 text-ui-sm font-label transition-colors ${
        active
          ? "border-b-2 border-(--color-accent) text-(--color-text-primary)"
          : "text-(--color-text-muted) hover:text-(--color-text-primary)"
      }`}
    >
      {children}
    </button>
  );
}

function Badge({
  children,
  tone = "default",
}: {
  children: React.ReactNode;
  tone?: "default" | "accent" | "warn" | "hot";
}) {
  const cls =
    tone === "accent"
      ? "bg-(--color-accent-soft) text-(--color-accent-text)"
      : tone === "warn"
        ? "bg-[#8A6D28]/10 text-(--color-warn)"
        : tone === "hot"
          ? "bg-(--color-accent-soft) text-(--color-accent-text)"
          : "bg-(--color-elevated) text-(--color-text-muted)";
  return <span className={`rounded px-1.5 py-0.5 text-ui-xs font-label ${cls}`}>{children}</span>;
}

function NodeList({
  title,
  nodes,
  onSelect,
}: {
  title: string;
  nodes: RawNode[];
  onSelect: (n: RawNode) => void;
}) {
  if (nodes.length === 0) return null;
  return (
    <section className="mb-4">
      <h3 className="mb-1.5 flex items-center justify-between text-ui-xs font-heading tracking-heading text-(--color-text-dim)">
        <span>{title}</span>
        <span className="text-ui-xs text-(--color-text-dim)">{nodes.length}</span>
      </h3>
      <ul className="space-y-0.5">
        {nodes.slice(0, 30).map((n) => (
          <li key={n.id}>
            <button
              onClick={() => onSelect(n)}
              className="flex w-full items-center gap-1.5 rounded px-2 py-1.5 text-left hover:bg-(--color-elevated)"
            >
              <span
                className="size-1.5 shrink-0 rounded-full"
                style={{ background: KIND_COLOR[n.kind] ?? "#888" }}
              />
              <span className="min-w-0 flex-1 truncate font-mono text-ui-sm">{n.name}</span>
              <ChevronRight className="size-3.5 shrink-0 text-(--color-text-dim)" />
            </button>
          </li>
        ))}
        {nodes.length > 30 && (
          <li className="px-2 py-1 text-ui-xs text-(--color-text-dim)">
            +{nodes.length - 30} more
          </li>
        )}
      </ul>
    </section>
  );
}
