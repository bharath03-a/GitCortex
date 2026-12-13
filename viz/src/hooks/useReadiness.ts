import { useEffect, useState } from "react";
import {
  fetchGraphManifest,
  isSameGraph,
  type GraphLoadProgress,
  type GraphReadiness,
} from "../api";

export const READINESS_INTERVAL_MS = 30_000;
export const READINESS_TIMEOUT_MS = 10_000;

const CHECK_FAILED: GraphReadiness = {
  state: "check_failed",
  next_action: "Check that `gcx viz` is still running, then reload the page.",
  only_uncommitted_edits: false,
};

const REPLACED: GraphReadiness = {
  state: "stale",
  next_action: "The index changed after this page loaded. Reload the page.",
  only_uncommitted_edits: false,
};

/** Keep the loaded graph's readiness current without loading the graph again. */
export function useReadiness(
  branch: string | null,
  progress: GraphLoadProgress | null,
): GraphReadiness | undefined {
  const [checked, setChecked] = useState<{ readiness?: GraphReadiness } | null>(null);
  const loaded = progress !== null;
  const snapshot = progress?.snapshot ?? null;
  const epoch = progress?.epoch;

  useEffect(() => {
    if (!branch || !loaded) return;
    let stopped = false;
    let inFlight: AbortController | null = null;

    const check = async () => {
      if (inFlight || document.visibilityState === "hidden") return;
      const controller = new AbortController();
      inFlight = controller;
      const timeout = setTimeout(() => controller.abort(), READINESS_TIMEOUT_MS);
      let readiness: GraphReadiness | undefined = CHECK_FAILED;
      try {
        const manifest = await fetchGraphManifest(branch, controller.signal);
        readiness = isSameGraph(manifest, { snapshot, epoch }) ? manifest.readiness : REPLACED;
      } catch {
        // Reported to the user through CHECK_FAILED.
      } finally {
        clearTimeout(timeout);
        inFlight = null;
      }
      if (!stopped) setChecked({ readiness });
    };

    const interval = setInterval(check, READINESS_INTERVAL_MS);
    window.addEventListener("focus", check);
    document.addEventListener("visibilitychange", check);
    return () => {
      stopped = true;
      setChecked(null);
      inFlight?.abort();
      clearInterval(interval);
      window.removeEventListener("focus", check);
      document.removeEventListener("visibilitychange", check);
    };
  }, [branch, loaded, snapshot, epoch]);

  return checked ? checked.readiness : progress?.readiness;
}
