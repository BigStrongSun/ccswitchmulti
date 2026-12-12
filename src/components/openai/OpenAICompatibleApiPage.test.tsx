import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { OpenAICompatibleApiPage } from "./OpenAICompatibleApiPage";
import en from "@/i18n/locales/en.json";
import zh from "@/i18n/locales/zh.json";
import zhTW from "@/i18n/locales/zh-TW.json";
import ja from "@/i18n/locales/ja.json";

vi.mock("@tanstack/react-query", () => ({
  useQuery: () => ({ data: undefined, isLoading: false, refetch: vi.fn() }),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) =>
      key === "externalAgentApi.oauthNotice.title"
        ? en.externalAgentApi.oauthNotice.title
        : en.externalAgentApi.oauthNotice.description,
  }),
}));

describe("third-party Agent API source authorization notice", () => {
  it("shows the conditional notice on the source tab even without a selected backend", () => {
    render(<OpenAICompatibleApiPage />);
    const note = screen.getByRole("note", {
      name: en.externalAgentApi.oauthNotice.title,
    });
    expect(note).toHaveTextContent(en.externalAgentApi.oauthNotice.description);
    expect(note).toHaveTextContent("aggregated source");
    expect(note).toHaveTextContent("Codex Desktop");
  });

  it("supplies nonempty notice translations in every supported locale", () => {
    for (const locale of [en, zh, zhTW, ja]) {
      expect(locale.externalAgentApi.oauthNotice.title.trim()).not.toBe("");
      expect(locale.externalAgentApi.oauthNotice.description.trim()).not.toBe(
        "",
      );
      expect(locale.externalAgentApi.oauthNotice.description).toContain(
        "OpenAI Official",
      );
      expect(locale.externalAgentApi.oauthNotice.description).toContain(
        "OAuth",
      );
      expect(locale.externalAgentApi.oauthNotice.description).toContain(
        "Codex Desktop",
      );
    }
  });
});
