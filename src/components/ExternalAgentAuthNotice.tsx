import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";

export const EXTERNAL_AGENT_AUTH_REQUIRED = "external-agent-auth-required";
const COOLDOWN_MS = 60_000;

function isManagedOAuthMissing(value: unknown): boolean {
  if (!value || typeof value !== "object") return false;
  const payload = value as Record<string, unknown>;
  return (
    payload.provider === "openai-official" &&
    payload.reason === "managed_oauth_missing"
  );
}

/** Never interprets arbitrary errors or raises/focuses the native window. */
export function ExternalAgentAuthNotice({
  onOpenAuth,
}: {
  onOpenAuth: () => void;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const pending = useRef(false);
  const openRef = useRef(false);
  const lastShown = useRef<number | null>(null);

  const showIfVisible = () => {
    if (
      !pending.current ||
      document.visibilityState !== "visible" ||
      !document.hasFocus()
    )
      return;
    const now = Date.now();
    if (
      openRef.current ||
      (lastShown.current !== null && now - lastShown.current < COOLDOWN_MS)
    ) {
      pending.current = false;
      return;
    }
    pending.current = false;
    openRef.current = true;
    lastShown.current = now;
    setOpen(true);
  };

  useTauriEvent<unknown>(EXTERNAL_AGENT_AUTH_REQUIRED, (payload) => {
    if (!isManagedOAuthMissing(payload) || openRef.current) return;
    if (
      lastShown.current !== null &&
      Date.now() - lastShown.current < COOLDOWN_MS
    )
      return;
    pending.current = true;
    showIfVisible();
  });

  useEffect(() => {
    document.addEventListener("visibilitychange", showIfVisible);
    window.addEventListener("focus", showIfVisible);
    return () => {
      document.removeEventListener("visibilitychange", showIfVisible);
      window.removeEventListener("focus", showIfVisible);
    };
  }, []);

  const close = () => {
    openRef.current = false;
    setOpen(false);
  };
  return (
    <Dialog
      open={open}
      onOpenChange={(value) => {
        if (!value) close();
      }}
    >
      <DialogContent className="max-w-lg" zIndex="alert">
        <DialogHeader>
          <DialogTitle>
            {t("externalAgentAuth.title", {
              defaultValue: "需要完成 ChatGPT 授权",
            })}
          </DialogTitle>
          <DialogDescription>
            {t("externalAgentAuth.description", {
              defaultValue:
                "要通过第三方 Agent API 使用 ChatGPT 订阅中的 GPT 模型，请先在 CCSwitchMulti 的认证中心完成一次托管 OAuth 浏览器授权。Codex Desktop 已登录不代表第三方入口已授权，请勿复制桌面令牌。",
            })}
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button variant="outline" onClick={close}>
            {t("externalAgentAuth.later", { defaultValue: "稍后" })}
          </Button>
          <Button
            onClick={() => {
              close();
              onOpenAuth();
            }}
          >
            {t("externalAgentAuth.open", { defaultValue: "前往认证" })}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
