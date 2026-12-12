import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  ExternalAgentAuthNotice,
  EXTERNAL_AGENT_AUTH_REQUIRED,
} from "./ExternalAgentAuthNotice";

let receive: (payload: unknown) => void;
vi.mock("@/hooks/useTauriEvent", () => ({
  useTauriEvent: (event: string, handler: (payload: unknown) => void) => {
    if (event === "external-agent-auth-required") receive = handler;
  },
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (_key: string, options: { defaultValue: string }) =>
      options.defaultValue,
  }),
}));

const valid = { provider: "openai-official", reason: "managed_oauth_missing" };
describe("ExternalAgentAuthNotice", () => {
  let focus = true;
  beforeEach(() => {
    vi.useFakeTimers();
    focus = true;
    vi.spyOn(document, "hasFocus").mockImplementation(() => focus);
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });
  it("rejects unrelated payloads without exposing their contents", () => {
    render(<ExternalAgentAuthNotice onOpenAuth={vi.fn()} />);
    expect(EXTERNAL_AGENT_AUTH_REQUIRED).toBe("external-agent-auth-required");
    act(() => {
      receive(null);
      receive({
        provider: "other",
        reason: "managed_oauth_missing",
        secret: "secret-value",
      });
      receive({ provider: "openai-official", reason: "generic_401" });
    });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByText("secret-value")).toBeNull();
  });
  it("defers background events, deduplicates and navigates only on click", () => {
    const navigate = vi.fn();
    focus = false;
    render(<ExternalAgentAuthNotice onOpenAuth={navigate} />);
    act(() => {
      receive(valid);
      receive(valid);
    });
    expect(screen.queryByRole("dialog")).toBeNull();
    focus = true;
    act(() => {
      fireEvent.focus(window);
    });
    expect(screen.getByRole("dialog")).toBeTruthy();
    act(() => receive(valid));
    fireEvent.click(screen.getByRole("button", { name: "前往认证" }));
    expect(navigate).toHaveBeenCalledTimes(1);
    act(() => receive(valid));
    expect(screen.queryByRole("dialog")).toBeNull();
    act(() => {
      vi.advanceTimersByTime(60_000);
      receive(valid);
    });
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});
