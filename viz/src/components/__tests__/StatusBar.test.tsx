import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { GraphReadiness } from "../../api";
import { StatusBar } from "../StatusBar";

function renderWith(readiness?: GraphReadiness) {
  render(
    <StatusBar
      data={null}
      selected={null}
      activeBranch="main"
      lastSha={null}
      readiness={readiness}
      diffOverlay={null}
    />,
  );
}

afterEach(cleanup);

describe("StatusBar readiness notice", () => {
  it("is absent for a ready graph and when the state was not reported", () => {
    renderWith({ state: "ready", next_action: "", only_uncommitted_edits: false });
    renderWith(undefined);
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("says uncommitted edits are not included when they are the only problem", () => {
    renderWith({ state: "unverified", next_action: "Commit them.", only_uncommitted_edits: true });
    const notice = screen.getByRole("status");
    expect(notice.textContent).toBe("Uncommitted edits are not included");
    expect(notice.title).toBe("Commit them.");
  });

  it("names the state for any other problem", () => {
    renderWith({ state: "stale", next_action: "Run gcx hook.", only_uncommitted_edits: false });
    expect(screen.getByRole("status").textContent).toBe("Graph not current (stale)");
  });
});
