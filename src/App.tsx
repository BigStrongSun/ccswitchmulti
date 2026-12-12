import { useEffect, useMemo, useState, useRef } from "react";
import { useTranslation } from "react-i18next";
import { motion, AnimatePresence } from "framer-motion";
import { toast } from "sonner";
import { invoke } from "@tauri-apps/api/core";
import { useQueryClient } from "@tanstack/react-query";
import {
  Plus,
  Settings,
  ArrowLeft,
  Minus,
  Maximize2,
  Minimize2,
  X,
  Book,
  Brain,
  Wrench,
  History,
  BarChart2,
  Download,
  FolderArchive,
  Search,
  FolderOpen,
  KeyRound,
  Shield,
  Cpu,
  LayoutDashboard,
  Network,
  Route as RouteIcon,
  Loader2,
  RefreshCw,
} from "lucide-react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { Provider, VisibleApps } from "@/types";
import type { EnvConflict } from "@/types/env";
import { proxyKeys, useProvidersQuery, useSettingsQuery } from "@/lib/query";
import {
  piApi,
  providersApi,
  proxyApi,
  settingsApi,
  type AppId,
  type ProviderSwitchEvent,
  type RecoveryOutcome,
} from "@/lib/api";
import { checkAllEnvConflicts, checkEnvConflicts } from "@/lib/api/env";
import { useProviderActions } from "@/hooks/useProviderActions";
import { usageKeys } from "@/lib/query/usage";
import { openclawKeys, useOpenClawHealth } from "@/hooks/useOpenClaw";
import { hermesKeys, useOpenHermesWebUI } from "@/hooks/useHermes";
import { hermesApi } from "@/lib/api/hermes";
import { useProxyStatus } from "@/hooks/useProxyStatus";
import { useUsageCacheBridge } from "@/hooks/useUsageCacheBridge";
import { useUsageEventBridge } from "@/hooks/useUsageEventBridge";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { useLastValidValue } from "@/hooks/useLastValidValue";
import { useCodexLocalRoutingNotice } from "@/hooks/useCodexLocalRoutingNotice";
import { useAdaptiveUiZoom } from "@/hooks/useAdaptiveUiZoom";
import { useScanUnmanagedSkills } from "@/hooks/useSkills";
import { extractErrorMessage } from "@/utils/errorUtils";
import { isTextEditableTarget } from "@/utils/domUtils";
import { deepClone } from "@/utils/deepClone";
import { cn } from "@/lib/utils";
import {
  APP_IDS,
  DEFAULT_VISIBLE_APPS,
  isProxyAppId,
} from "@/config/appConfig";
import { enableCodexMultiRouterPlan } from "@/lib/codexMultiRouterEnable";
import { loadPresetCatalog } from "@/lib/presetCatalog";
import {
  isWindows,
  isLinux,
  DRAG_REGION_ATTR,
  DRAG_REGION_STYLE,
} from "@/lib/platform";
import { AppSwitcher } from "@/components/AppSwitcher";
import { ProfileSwitcher } from "@/components/profiles/ProfileSwitcher";
import { ProviderList } from "@/components/providers/ProviderList";
import { AddProviderDialog } from "@/components/providers/AddProviderDialog";
import { EditProviderDialog } from "@/components/providers/EditProviderDialog";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { SettingsPage } from "@/components/settings/SettingsPage";
import { ExternalAgentAuthNotice } from "@/components/ExternalAgentAuthNotice";
import { OPEN_SETTINGS_TAB_EVENT } from "@/lib/settingsNavigation";
import { UpdateBadge } from "@/components/UpdateBadge";
import { CCSWITCHMULTI_REPOSITORY_URL } from "@/config/productLinks";
import { EnvWarningBanner } from "@/components/env/EnvWarningBanner";
import { ProxyToggle } from "@/components/proxy/ProxyToggle";
import { ClaudeDesktopRouteToggle } from "@/components/proxy/ClaudeDesktopRouteToggle";
import { FailoverToggle } from "@/components/proxy/FailoverToggle";
import UsageScriptModal from "@/components/UsageScriptModal";
import UnifiedMcpPanel from "@/components/mcp/UnifiedMcpPanel";
import PromptPanel, {
  type PromptPanelHandle,
  type PromptPrimaryAction,
} from "@/components/prompts/PromptPanel";
import {
  SkillsPage,
  getSkillsPageHeaderActions,
  type SkillsPageSource,
} from "@/components/skills/SkillsPage";
import UnifiedSkillsPanel, {
  type SkillsCheckUpdatesState,
} from "@/components/skills/UnifiedSkillsPanel";
import { DeepLinkImportDialog } from "@/components/DeepLinkImportDialog";
import { FirstRunNoticeDialog } from "@/components/FirstRunNoticeDialog";
import { AgentsPanel } from "@/components/agents/AgentsPanel";
import { UniversalProviderPanel } from "@/components/universal";
import { McpIcon } from "@/components/BrandIcons";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { SessionManagerPage } from "@/components/sessions/SessionManagerPage";
import {
  useDisableCurrentOmo,
  useDisableCurrentOmoSlim,
} from "@/lib/query/omo";
import { invalidatePiProviderCaches } from "@/lib/query/pi";
import WorkspaceFilesPanel from "@/components/workspace/WorkspaceFilesPanel";
import EnvPanel from "@/components/openclaw/EnvPanel";
import ToolsPanel from "@/components/openclaw/ToolsPanel";
import AgentsDefaultsPanel from "@/components/openclaw/AgentsDefaultsPanel";
import OpenClawHealthBanner from "@/components/openclaw/OpenClawHealthBanner";
import HermesMemoryPanel from "@/components/hermes/HermesMemoryPanel";
import { OpenAICompatibleApiPage } from "@/components/openai/OpenAICompatibleApiPage";
import {
  CodexRouterWorkspacePage,
  isRoutingPlan,
  type WorkspaceTab,
} from "@/components/codex/CodexRouterWorkspacePage";
import { CodexUsagePage } from "@/components/codex/CodexUsagePage";
import { CodexMultiRouterWizard } from "@/components/codex/CodexMultiRouterWizard";
import { CodexConfigConsistencyDialog } from "@/components/codex/CodexConfigConsistencyDialog";
import { useCodexConfigConsistency } from "@/hooks/useCodexConfigConsistency";

type View =
  | "providers"
  | "settings"
  | "prompts"
  | "skills"
  | "skillsDiscovery"
  | "mcp"
  | "agents"
  | "universal"
  | "sessions"
  | "workspace"
  | "openclawEnv"
  | "openclawTools"
  | "openclawAgents"
  | "hermesMemory"
  | "codexRouter"
  | "codexUsage"
  | "openaiApi";

interface SyncStatusUpdatedPayload {
  source?: string;
  status?: string;
  error?: string;
}

const DEFAULT_DRAG_BAR_HEIGHT = isWindows() || isLinux() ? 0 : 28; // px
const HEADER_HEIGHT = 64; // px
const WIZARD_CHILD_PANEL_Z_INDEX_CLASS = "z-[140]";

const STORAGE_KEY = "cc-switch-last-app";
const getInitialApp = (): AppId => {
  const saved = localStorage.getItem(STORAGE_KEY) as AppId | null;
  if (saved && APP_IDS.includes(saved)) {
    return saved;
  }
  return "claude";
};

const VIEW_STORAGE_KEY = "cc-switch-last-view";
const VALID_VIEWS: View[] = [
  "providers",
  "settings",
  "prompts",
  "skills",
  "skillsDiscovery",
  "mcp",
  "agents",
  "universal",
  "sessions",
  "workspace",
  "openclawEnv",
  "openclawTools",
  "openclawAgents",
  "hermesMemory",
  "codexRouter",
  "codexUsage",
  "openaiApi",
];

const getInitialView = (): View => {
  const saved = localStorage.getItem(VIEW_STORAGE_KEY) as View | null;
  if (saved && VALID_VIEWS.includes(saved)) {
    return saved;
  }
  return "providers";
};

function App() {
  useAdaptiveUiZoom();
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const shownRecoveryOutcomeIds = useRef(new Set<string>());
  const [pendingRecoveryOutcomeIds, setPendingRecoveryOutcomeIds] = useState(
    () => new Set<string>(),
  );
  const [recoveryOutcomesLoaded, setRecoveryOutcomesLoaded] = useState(false);
  const codexConfigConsistency = useCodexConfigConsistency();

  const acknowledgeRecoveryOutcome = (outcome: RecoveryOutcome) => {
    void settingsApi
      .acknowledgeRecoveryOutcomes(outcome.generation, [outcome.id])
      .catch((error) => {
        console.debug("[App] Failed to acknowledge recovery outcome", error);
      });
  };

  const completeRecoveryOutcome = (outcome: RecoveryOutcome) => {
    setPendingRecoveryOutcomeIds((current) => {
      if (!current.has(outcome.id)) return current;
      const next = new Set(current);
      next.delete(outcome.id);
      return next;
    });
    acknowledgeRecoveryOutcome(outcome);
  };

  const showRecoveryOutcome = (outcome: RecoveryOutcome) => {
    if (
      outcome.severity === "info" ||
      shownRecoveryOutcomeIds.current.has(outcome.id)
    ) {
      return;
    }
    shownRecoveryOutcomeIds.current.add(outcome.id);
    setPendingRecoveryOutcomeIds((current) => {
      if (current.has(outcome.id)) return current;
      return new Set(current).add(outcome.id);
    });
    const title = t(`notifications.recovery.kind.${outcome.kind}`, {
      defaultValue: t("notifications.recovery.unknown"),
    });
    const nextStep = outcome.nextStep
      ? t(`notifications.recovery.nextStep.${outcome.nextStep}`, {
          defaultValue: t(
            "notifications.recovery.nextStep.reviewRecoveryResults",
          ),
        })
      : undefined;
    const description = [
      outcome.appType
        ? t("notifications.recovery.app", { app: outcome.appType })
        : undefined,
      nextStep,
    ]
      .filter(Boolean)
      .join(" ");
    const forceRestorePort = async () => {
      if (!outcome.appType) {
        toast.error(
          t("notifications.recovery.forceRestoreFailed", {
            error: t("common.unknown"),
          }),
        );
        return;
      }
      try {
        await proxyApi.forceReleaseProxyPortAndRestoreTakeover(outcome.appType);
        completeRecoveryOutcome(outcome);
        await Promise.all([
          queryClient.invalidateQueries({ queryKey: proxyKeys.status }),
          queryClient.invalidateQueries({
            queryKey: proxyKeys.takeoverStatus,
          }),
        ]);
        toast.success(t("notifications.recovery.forceRestoreSucceeded"));
      } catch (cause) {
        toast.error(
          t("notifications.recovery.forceRestoreFailed", {
            error: extractErrorMessage(cause),
          }),
        );
      }
    };
    const canForceRestorePort = outcome.kind === "portOwnedByUnknownOwner";
    const options = {
      id: `recovery-${outcome.id}`,
      description,
      duration: Infinity,
      closeButton: true,
      action: {
        label: canForceRestorePort
          ? t("notifications.recovery.forceRestoreTakeover")
          : t("notifications.recovery.openLogs"),
        onClick: () => {
          if (canForceRestorePort) {
            void forceRestorePort();
          } else {
            completeRecoveryOutcome(outcome);
            void settingsApi.openLogDir();
          }
        },
      },
      onDismiss: () => completeRecoveryOutcome(outcome),
    };
    if (outcome.severity === "error") {
      toast.error(title, options);
    } else {
      toast.warning(title, options);
    }
  };

  useTauriEvent<RecoveryOutcome>(
    "recovery-outcome-recorded",
    showRecoveryOutcome,
  );

  // 端口释放后接管已自动恢复：收起之前那条「端口被占用 / 启动接管失败」提示。
  useTauriEvent<{ appType?: string; ids?: string[] }>(
    "recovery-outcome-resolved",
    (payload) => {
      const ids = payload?.ids ?? [];
      if (ids.length === 0) return;
      setPendingRecoveryOutcomeIds((current) => {
        const next = new Set(current);
        for (const id of ids) {
          next.delete(id);
        }
        return next;
      });
      for (const id of ids) {
        toast.dismiss(`recovery-${id}`);
      }
    },
  );

  useEffect(() => {
    void settingsApi
      .getPendingRecoveryOutcomes()
      .then((outcomes) => outcomes.forEach(showRecoveryOutcome))
      .catch((error) => {
        console.debug("[App] Failed to read recovery outcomes", error);
      })
      .finally(() => setRecoveryOutcomesLoaded(true));
  }, [t]);

  const [activeApp, setActiveApp] = useState<AppId>(getInitialApp);
  const sharedFeatureApp: AppId =
    activeApp === "claude-desktop" ? "claude" : activeApp;
  const [currentView, setCurrentView] = useState<View>(getInitialView);
  const [skillsDiscoverySource, setSkillsDiscoverySource] =
    useState<SkillsPageSource>("repos");
  const [settingsDefaultTab, setSettingsDefaultTab] = useState("general");
  const [codexRouterWorkspaceTarget, setCodexRouterWorkspaceTarget] = useState<{
    providerId?: string | null;
    tab: WorkspaceTab;
  }>({ tab: "status" });
  const [isAddOpen, setIsAddOpen] = useState(false);
  const [
    isCodexMultiRouterEntryChoiceOpen,
    setIsCodexMultiRouterEntryChoiceOpen,
  ] = useState(false);
  const [isCodexMultiRouterWizardOpen, setIsCodexMultiRouterWizardOpen] =
    useState(false);
  const [newlyCreatedCodexProviderIds, setNewlyCreatedCodexProviderIds] =
    useState<string[]>([]);
  const codexProviderIdsBeforeWizardAddRef = useRef<Set<string> | null>(null);
  const [openCodexHistoryRepair, setOpenCodexHistoryRepair] = useState(false);
  const [codexMultiRouterWizardMode, setCodexMultiRouterWizardMode] = useState<
    "create" | "edit"
  >("create");
  const [codexMultiRouterWizardPlanId, setCodexMultiRouterWizardPlanId] =
    useState<string>();
  const [isWindowMaximized, setIsWindowMaximized] = useState(false);
  const [mcpManagementBusy, setMcpManagementBusy] = useState(false);
  const [skillsManagementBusy, setSkillsManagementBusy] = useState(false);
  const [skillsNavigationBusy, setSkillsNavigationBusy] = useState(false);
  const [promptManagementBusy, setPromptManagementBusy] = useState(false);
  const [promptNavigationBusy, setPromptNavigationBusy] = useState(false);
  const [skillsCheckUpdatesState, setSkillsCheckUpdatesState] =
    useState<SkillsCheckUpdatesState>({
      isChecking: false,
      hasSkills: false,
    });

  useEffect(() => {
    localStorage.setItem(VIEW_STORAGE_KEY, currentView);
  }, [currentView]);

  // 启动时预加载本地预设表（WebDAV 同步的模型能力目录），供上下文推断同步查询。
  // 失败静默：调用方回退内置硬编码预设。
  useEffect(() => {
    void loadPresetCatalog();
  }, []);

  // Codex 专属工具页只在 Codex 应用语境下保留，避免切到其他应用后还停留在 Codex 工具。
  useEffect(() => {
    if (currentView === "mcp" && sharedFeatureApp === "pi") {
      setCurrentView("providers");
      return;
    }
    if (
      activeApp !== "codex" &&
      (currentView === "codexRouter" || currentView === "codexUsage")
    ) {
      setCurrentView("providers");
    }
  }, [activeApp, currentView]);

  const { data: settingsData, isFetched: settingsFetched } = useSettingsQuery();
  const useAppWindowControls =
    isLinux() && (settingsData?.useAppWindowControls ?? false);
  const dragBarHeight = useAppWindowControls ? 32 : DEFAULT_DRAG_BAR_HEIGHT;
  const contentTopOffset = dragBarHeight + HEADER_HEIGHT;
  const visibleApps: VisibleApps = {
    ...DEFAULT_VISIBLE_APPS,
    ...settingsData?.visibleApps,
  };

  const getFirstVisibleApp = (): AppId => {
    if (visibleApps.claude) return "claude";
    if (visibleApps["claude-desktop"]) return "claude-desktop";
    if (visibleApps.codex) return "codex";
    if (visibleApps.gemini) return "gemini";
    if (visibleApps.grokbuild) return "grokbuild";
    if (visibleApps.opencode) return "opencode";
    if (visibleApps.openclaw) return "openclaw";
    if (visibleApps.hermes) return "hermes";
    return "claude"; // fallback
  };

  useEffect(() => {
    if (!visibleApps[activeApp]) {
      setActiveApp(getFirstVisibleApp());
    }
  }, [visibleApps, activeApp]);

  // Fallback from sessions view when switching to an app without session support
  useEffect(() => {
    if (
      currentView === "sessions" &&
      sharedFeatureApp !== "claude" &&
      sharedFeatureApp !== "codex" &&
      sharedFeatureApp !== "grokbuild" &&
      sharedFeatureApp !== "opencode" &&
      sharedFeatureApp !== "openclaw" &&
      sharedFeatureApp !== "gemini" &&
      sharedFeatureApp !== "hermes" &&
      sharedFeatureApp !== "pi"
    ) {
      setCurrentView("providers");
    }
  }, [sharedFeatureApp, currentView]);

  const [editingProvider, setEditingProvider] = useState<Provider | null>(null);
  const [usageProvider, setUsageProvider] = useState<Provider | null>(null);
  const [confirmAction, setConfirmAction] = useState<{
    provider: Provider;
    action: "remove" | "delete";
  } | null>(null);
  const [envConflicts, setEnvConflicts] = useState<EnvConflict[]>([]);
  const [showEnvBanner, setShowEnvBanner] = useState(false);

  const effectiveEditingProvider = useLastValidValue(editingProvider);
  const effectiveUsageProvider = useLastValidValue(usageProvider);

  useUsageCacheBridge();
  useUsageEventBridge();

  const promptPanelRef = useRef<PromptPanelHandle>(null);
  const [promptPrimaryAction, setPromptPrimaryAction] =
    useState<PromptPrimaryAction>("prompt");
  const mcpPanelRef = useRef<any>(null);
  const skillsPageRef = useRef<any>(null);
  const unifiedSkillsPanelRef = useRef<any>(null);
  // 订阅未管理 Skill 的共享缓存（实际扫描由 UnifiedSkillsPanel 进入页面时触发）。
  // 这里 enabled 默认 false，仅用于「导入」按钮的绿点提示，不主动发起扫描。
  const { data: unmanagedSkills } = useScanUnmanagedSkills();
  const hasUnmanagedSkills = (unmanagedSkills?.length ?? 0) > 0;
  const addActionButtonClass =
    "bg-orange-500 hover:bg-orange-600 dark:bg-orange-500 dark:hover:bg-orange-600 text-white shadow-lg shadow-orange-500/30 dark:shadow-orange-500/40 rounded-full w-8 h-8";

  const {
    isRunning: isProxyRunning,
    takeoverStatus,
    status: proxyStatus,
  } = useProxyStatus();
  const proxyAppId = isProxyAppId(activeApp) ? activeApp : null;
  const currentAppUsesProxy =
    proxyAppId !== null || activeApp === "claude-desktop";
  const isCurrentAppTakeoverActive = proxyAppId
    ? takeoverStatus?.[proxyAppId] || false
    : false;
  const activeProviderId = useMemo(() => {
    if (!proxyAppId) return undefined;
    const target = proxyStatus?.active_targets?.find(
      (t) => t.app_type === proxyAppId,
    );
    return target?.provider_id;
  }, [proxyStatus?.active_targets, proxyAppId]);
  const codexActiveProviderId = useMemo(() => {
    const target = proxyStatus?.active_targets?.find(
      (t) => t.app_type === "codex",
    );
    return target?.provider_id;
  }, [proxyStatus?.active_targets]);
  const codexLocalRoutingNotice = useCodexLocalRoutingNotice(
    Boolean(isProxyRunning && takeoverStatus?.codex),
  );
  const hasCodexConfigConsistencyAttention =
    codexConfigConsistency.report?.state === "external_drift" ||
    codexConfigConsistency.report?.runtimeActivation?.state ===
      "restart_required";
  const hasFirstRunAttention =
    settingsData != null && settingsData.firstRunNoticeConfirmed !== true;
  const activeStartupAttention =
    !recoveryOutcomesLoaded || !settingsFetched
      ? null
      : pendingRecoveryOutcomeIds.size > 0
        ? "recovery"
        : hasCodexConfigConsistencyAttention
          ? "codex-config-consistency"
          : hasFirstRunAttention
            ? "first-run"
            : codexLocalRoutingNotice.isOpen
              ? "codex-local-routing"
              : null;

  const { data, isLoading, refetch } = useProvidersQuery(activeApp, {
    isProxyRunning: currentAppUsesProxy && isProxyRunning,
  });
  const providers = useMemo(() => data?.providers ?? {}, [data]);
  const codexWizardProviders = useMemo(
    () =>
      activeApp === "codex"
        ? Object.values(data?.codexEditorProviders ?? providers)
        : [],
    [activeApp, providers, data?.codexEditorProviders],
  );
  const codexRoutingPlans = useMemo(
    () => codexWizardProviders.filter(isRoutingPlan),
    [codexWizardProviders],
  );
  const currentProviderId = data?.currentProviderId ?? "";
  const isOpenClawView =
    activeApp === "openclaw" &&
    (currentView === "providers" ||
      currentView === "workspace" ||
      currentView === "sessions" ||
      currentView === "openclawEnv" ||
      currentView === "openclawTools" ||
      currentView === "openclawAgents");
  const { data: openclawHealthWarnings = [] } =
    useOpenClawHealth(isOpenClawView);
  const hasSkillsSupport = sharedFeatureApp !== "openclaw";
  const hasMcpSupport = sharedFeatureApp !== "pi";
  const hasSessionSupport =
    sharedFeatureApp === "claude" ||
    sharedFeatureApp === "codex" ||
    sharedFeatureApp === "grokbuild" ||
    sharedFeatureApp === "opencode" ||
    sharedFeatureApp === "openclaw" ||
    sharedFeatureApp === "gemini" ||
    sharedFeatureApp === "hermes" ||
    sharedFeatureApp === "pi";

  const {
    addProvider,
    updateProvider,
    switchProvider,
    deleteProvider,
    saveUsageScript,
    setAsDefaultModel,
  } = useProviderActions(
    activeApp,
    currentAppUsesProxy && isProxyRunning,
    isProxyRunning && isCurrentAppTakeoverActive,
  );

  const disableOmoMutation = useDisableCurrentOmo();
  const handleDisableOmo = () => {
    disableOmoMutation.mutate(undefined, {
      onSuccess: () => {
        toast.success(t("omo.disabled", { defaultValue: "OMO 已停用" }));
      },
      onError: (error: Error) => {
        toast.error(
          t("omo.disableFailed", {
            defaultValue: "停用 OMO 失败: {{error}}",
            error: extractErrorMessage(error),
          }),
        );
      },
    });
  };

  const disableOmoSlimMutation = useDisableCurrentOmoSlim();
  const handleDisableOmoSlim = () => {
    disableOmoSlimMutation.mutate(undefined, {
      onSuccess: () => {
        toast.success(t("omo.disabled", { defaultValue: "OMO 已停用" }));
      },
      onError: (error: Error) => {
        toast.error(
          t("omo.disableFailed", {
            defaultValue: "停用 OMO 失败: {{error}}",
            error: extractErrorMessage(error),
          }),
        );
      },
    });
  };

  useEffect(() => {
    let unsubscribe: (() => void) | undefined;
    let active = true;

    const setupListener = async () => {
      try {
        const off = await providersApi.onSwitched(
          async (event: ProviderSwitchEvent) => {
            if (event.appType === activeApp) {
              await refetch();
            }
            if (event.appType === "pi") {
              await invalidatePiProviderCaches(queryClient);
            }
          },
        );
        if (!active) {
          off();
          return;
        }
        unsubscribe = off;
      } catch (error) {
        console.error("[App] Failed to subscribe provider switch event", error);
      }
    };

    void setupListener();
    return () => {
      active = false;
      unsubscribe?.();
    };
  }, [activeApp, queryClient, refetch]);

  useTauriEvent("universal-provider-synced", async () => {
    await queryClient.invalidateQueries({ queryKey: ["providers"] });
    try {
      await providersApi.updateTrayMenu();
    } catch (error) {
      console.error("[App] Failed to update tray menu", error);
    }
  });

  // 应用项目后刷新相关缓存（providers 由既有 provider-switched 监听承接；
  // proxy 状态由后端直接改 DB，不走 mutation，必须显式刷新）
  useTauriEvent("profile-applied", async () => {
    await queryClient.invalidateQueries({ queryKey: ["profiles"] });
    await queryClient.invalidateQueries({ queryKey: ["mcp", "all"] });
    await queryClient.invalidateQueries({ queryKey: ["skills"] });
    await queryClient.invalidateQueries({
      queryKey: proxyKeys.takeoverStatus,
    });
    await queryClient.invalidateQueries({ queryKey: proxyKeys.status });
    await queryClient.invalidateQueries({
      queryKey: ["providers", "claude-desktop"],
    });
  });

  useTauriEvent<SyncStatusUpdatedPayload | null | undefined>(
    "webdav-sync-status-updated",
    async (payload) => {
      const statusPayload = payload ?? {};
      await queryClient.invalidateQueries({ queryKey: ["settings"] });
      if (statusPayload.source !== "auto" || statusPayload.status !== "error") {
        return;
      }
      toast.error(
        t("settings.webdavSync.autoSyncFailedToast", {
          error: statusPayload.error || t("common.unknown"),
        }),
      );
    },
  );

  useTauriEvent<SyncStatusUpdatedPayload | null | undefined>(
    "s3-sync-status-updated",
    async (payload) => {
      const statusPayload = payload ?? {};
      await queryClient.invalidateQueries({ queryKey: ["settings"] });
      if (statusPayload.source !== "auto" || statusPayload.status !== "error") {
        return;
      }
      toast.error(
        t("settings.s3Sync.autoSyncFailedToast", {
          error: statusPayload.error || t("common.unknown"),
        }),
      );
    },
  );

  useEffect(() => {
    let active = true;
    void settingsApi
      .detectCodexPluginRegistration()
      .then((plugins) => {
        if (!active || plugins.length === 0) return;
        const plugin = plugins[0];
        toast.warning(
          `检测到 Codex 插件 ${plugin.name}@${plugin.version} 尚未登记到个人 marketplace。`,
          {
            duration: Infinity,
            closeButton: true,
            action: {
              label: "修复登记",
              onClick: () => {
                void settingsApi
                  .repairCodexPluginRegistration(plugin.id)
                  .then(() => {
                    toast.success(`Codex 插件 ${plugin.name} 登记已修复。`, {
                      closeButton: true,
                    });
                  })
                  .catch((error) => {
                    toast.error(
                      `Codex 插件 ${plugin.name} 登记修复失败：${extractErrorMessage(error)}`,
                      { closeButton: true },
                    );
                  });
              },
            },
          },
        );
      })
      .catch((error) => {
        console.debug(
          "[App] Failed to inspect Codex plugin registration",
          error,
        );
      });

    return () => {
      active = false;
    };
  }, []);

  useTauriEvent<{ appType: string; providerName: string }>(
    "proxy-official-warning",
    (payload) => {
      toast.warning(
        t("notifications.proxyOfficialWarning", {
          name: payload.providerName,
          defaultValue: `当前供应商 ${payload.providerName} 是官方供应商，建议切换到第三方供应商后再使用代理接管`,
        }),
        { duration: 8000 },
      );
    },
  );

  useEffect(() => {
    let active = true;
    let unlistenResize: (() => void) | undefined;

    const setupWindowStateSync = async () => {
      try {
        const currentWindow = getCurrentWindow();
        const syncWindowMaximizedState = async () => {
          const maximized = await currentWindow.isMaximized();
          if (active) {
            setIsWindowMaximized(maximized);
          }
        };

        await syncWindowMaximizedState();
        unlistenResize = await currentWindow.onResized(() => {
          void syncWindowMaximizedState();
        });
      } catch (error) {
        console.error("[App] Failed to sync window maximized state", error);
      }
    };

    void setupWindowStateSync();
    return () => {
      active = false;
      unlistenResize?.();
    };
  }, []);

  useEffect(() => {
    // settingsData 未加载时跳过，避免用 fallback false 覆盖 Rust 侧已设好的装饰状态
    if (!settingsData) return;

    const syncWindowDecorations = async () => {
      try {
        await getCurrentWindow().setDecorations(!useAppWindowControls);
      } catch (error) {
        console.error("[App] Failed to update window decorations", error);
      }
    };

    void syncWindowDecorations();
  }, [useAppWindowControls, settingsData]);

  useEffect(() => {
    const checkEnvOnStartup = async () => {
      try {
        const allConflicts = await checkAllEnvConflicts();
        const flatConflicts = Object.values(allConflicts).flat();

        if (flatConflicts.length > 0) {
          setEnvConflicts(flatConflicts);
          const dismissed = sessionStorage.getItem("env_banner_dismissed");
          if (!dismissed) {
            setShowEnvBanner(true);
          }
        }
      } catch (error) {
        console.error(
          "[App] Failed to check environment conflicts on startup:",
          error,
        );
      }
    };

    checkEnvOnStartup();
  }, []);

  useEffect(() => {
    const checkMigration = async () => {
      try {
        const migrated = await invoke<boolean>("get_migration_result");
        if (migrated) {
          toast.success(
            t("migration.success", { defaultValue: "配置迁移成功" }),
            { closeButton: true },
          );
        }
      } catch (error) {
        console.error("[App] Failed to check migration result:", error);
      }
    };

    checkMigration();
  }, [t]);

  useEffect(() => {
    const checkSkillsMigration = async () => {
      try {
        const result = await invoke<{ count: number; error?: string } | null>(
          "get_skills_migration_result",
        );
        if (result?.error) {
          toast.error(t("migration.skillsFailed"), {
            description: t("migration.skillsFailedDescription"),
            closeButton: true,
          });
          console.error("[App] Skills SSOT migration failed:", result.error);
          return;
        }
        if (result && result.count > 0) {
          toast.success(t("migration.skillsSuccess", { count: result.count }), {
            closeButton: true,
          });
          await queryClient.invalidateQueries({ queryKey: ["skills"] });
        }
      } catch (error) {
        console.error("[App] Failed to check skills migration result:", error);
      }
    };

    checkSkillsMigration();
  }, [t, queryClient]);

  useEffect(() => {
    const checkEnvOnSwitch = async () => {
      try {
        const conflicts = await checkEnvConflicts(activeApp);

        if (conflicts.length > 0) {
          setEnvConflicts((prev) => {
            const existingKeys = new Set(
              prev.map((c) => `${c.varName}:${c.sourcePath}`),
            );
            const newConflicts = conflicts.filter(
              (c) => !existingKeys.has(`${c.varName}:${c.sourcePath}`),
            );
            return [...prev, ...newConflicts];
          });
          const dismissed = sessionStorage.getItem("env_banner_dismissed");
          if (!dismissed) {
            setShowEnvBanner(true);
          }
        }
      } catch (error) {
        console.error(
          "[App] Failed to check environment conflicts on app switch:",
          error,
        );
      }
    };

    checkEnvOnSwitch();
  }, [activeApp]);

  const currentViewRef = useRef(currentView);
  const managementBusy =
    mcpManagementBusy || skillsNavigationBusy || promptNavigationBusy;
  const managementBusyRef = useRef(false);
  managementBusyRef.current = managementBusy;

  useEffect(() => {
    currentViewRef.current = currentView;
  }, [currentView]);

  useEffect(() => {
    const openSettingsTab = (event: Event) => {
      const tab = (event as CustomEvent<{ tab?: string }>).detail?.tab;
      setEditingProvider(null);
      setSettingsDefaultTab(tab || "general");
      setCurrentView("settings");
    };
    window.addEventListener(OPEN_SETTINGS_TAB_EVENT, openSettingsTab);
    return () =>
      window.removeEventListener(OPEN_SETTINGS_TAB_EVENT, openSettingsTab);
  }, []);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "," && (event.metaKey || event.ctrlKey)) {
        if (managementBusyRef.current) {
          event.preventDefault();
          return;
        }
        event.preventDefault();
        setCurrentView("settings");
        return;
      }

      if (event.key !== "Escape" || event.defaultPrevented) return;

      if (document.body.style.overflow === "hidden") return;

      const view = currentViewRef.current;
      if (view === "providers") return;
      if (managementBusyRef.current) return;

      if (isTextEditableTarget(event.target)) return;

      event.preventDefault();
      setCurrentView(view === "skillsDiscovery" ? "skills" : "providers");
    };

    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, []);

  const [launchDashboardOpen, setLaunchDashboardOpen] = useState(false);
  const openHermesWebUI = useOpenHermesWebUI(() =>
    setLaunchDashboardOpen(true),
  );

  const handleOpenWebsite = async (url: string) => {
    try {
      await settingsApi.openExternal(url);
    } catch (error) {
      const detail =
        extractErrorMessage(error) ||
        t("notifications.openLinkFailed", {
          defaultValue: "链接打开失败",
        });
      toast.error(detail);
    }
  };

  const handleEditProvider = async ({
    provider,
    originalId,
    teDescriptor,
  }: {
    provider: Provider;
    originalId?: string;
    teDescriptor?: import("@/lib/api/providers").TeStaticProviderDescriptor;
  }) => {
    await updateProvider(provider, originalId, teDescriptor);
    setEditingProvider(null);
  };

  /**
   * 删除当前 Codex MultiRouter 前先切到一个普通 Codex provider。
   *
   * 后端会保护当前 provider 不能被删除；MultiRouter 又经常正是当前 provider。
   * 这里在用户确认删除后做一次最小 fallback 切换，释放 current provider 绑定，
   * 再复用原有 delete_provider 路径，避免绕过后端保护。
   */
  const switchAwayFromCurrentCodexRouterBeforeDelete = async (
    provider: Provider,
  ) => {
    if (activeApp !== "codex" || !isRoutingPlan(provider)) return;
    if (provider.id !== currentProviderId) return;

    const fallbackProvider = Object.values(providers)
      .filter((candidate) => candidate.id !== provider.id)
      .filter((candidate) => !isRoutingPlan(candidate))
      .sort((a, b) => {
        const officialA = a.category === "official" ? 0 : 1;
        const officialB = b.category === "official" ? 0 : 1;
        return officialA - officialB || a.name.localeCompare(b.name);
      })[0];

    if (!fallbackProvider) {
      throw new Error(
        "删除当前 MultiRouter 前需要至少保留一个普通 Codex provider 作为 fallback。",
      );
    }

    await providersApi.switch(fallbackProvider.id, "codex");
    await queryClient.invalidateQueries({ queryKey: ["providers", "codex"] });
    await queryClient.invalidateQueries({ queryKey: ["proxyStatus"] });
    toast.info(
      `已先切换到 ${fallbackProvider.name}，正在删除当前 MultiRouter。`,
      { closeButton: true },
    );
  };

  const handleConfirmAction = async () => {
    if (!confirmAction) return;
    const { provider, action } = confirmAction;

    if (action === "remove") {
      // Remove from live config only (for additive mode apps like OpenCode/OpenClaw)
      // Does NOT delete from database - provider remains in the list
      try {
        await providersApi.removeFromLiveConfig(provider.id, activeApp);
      } catch (error) {
        if (activeApp === "pi") {
          void invalidatePiProviderCaches(queryClient).catch(() => undefined);
        }
        toast.error(t("notifications.removeFromConfigFailed"), {
          description: extractErrorMessage(error) || t("common.unknown"),
          closeButton: true,
        });
        return;
      }
      if (activeApp === "pi") {
        await invalidatePiProviderCaches(queryClient);
      }
      // Invalidate queries to refresh the isInConfig state
      if (activeApp === "opencode") {
        await queryClient.invalidateQueries({
          queryKey: ["opencodeLiveProviderIds"],
        });
      } else if (activeApp === "openclaw") {
        await queryClient.invalidateQueries({
          queryKey: openclawKeys.liveProviderIds,
        });
        await queryClient.invalidateQueries({
          queryKey: openclawKeys.health,
        });
      } else if (activeApp === "hermes") {
        await queryClient.invalidateQueries({
          queryKey: hermesKeys.liveProviderIds,
        });
      }
      toast.success(
        activeApp === "pi"
          ? t("pi.provider.removed", { defaultValue: "已从 Pi 移除" })
          : t("notifications.removeFromConfigSuccess", {
              defaultValue: "已从配置移除",
            }),
        { closeButton: true },
      );
    } else {
      await switchAwayFromCurrentCodexRouterBeforeDelete(provider);
      await deleteProvider(provider.id);
    }
    setConfirmAction(null);
  };

  const generateUniqueProviderCopyKey = (
    originalKey: string,
    existingKeys: string[],
  ): string => {
    const baseKey = `${originalKey}-copy`;

    if (!existingKeys.includes(baseKey)) {
      return baseKey;
    }

    let counter = 2;
    while (existingKeys.includes(`${baseKey}-${counter}`)) {
      counter++;
    }
    return `${baseKey}-${counter}`;
  };

  const handleDuplicateProvider = async (provider: Provider) => {
    const newSortIndex =
      provider.sortIndex !== undefined ? provider.sortIndex + 1 : undefined;

    const duplicatedProvider: Omit<Provider, "id" | "createdAt"> & {
      providerKey?: string;
      addToLive?: boolean;
    } = {
      name: `${provider.name} copy`,
      settingsConfig: deepClone(provider.settingsConfig),
      websiteUrl: provider.websiteUrl,
      category: provider.category,
      sortIndex: newSortIndex, // 复制原 sortIndex + 1
      meta: provider.meta ? deepClone(provider.meta) : undefined,
      icon: provider.icon,
      iconColor: provider.iconColor,
    };

    if (
      activeApp === "opencode" ||
      activeApp === "openclaw" ||
      activeApp === "hermes" ||
      activeApp === "pi"
    ) {
      let liveProviderIds: string[] = [];
      try {
        liveProviderIds =
          activeApp === "opencode"
            ? await queryClient.ensureQueryData({
                queryKey: ["opencodeLiveProviderIds"],
                queryFn: () => providersApi.getOpenCodeLiveProviderIds(),
              })
            : activeApp === "openclaw"
              ? await queryClient.ensureQueryData({
                  queryKey: openclawKeys.liveProviderIds,
                  queryFn: () => providersApi.getOpenClawLiveProviderIds(),
                })
              : activeApp === "hermes"
                ? await queryClient.ensureQueryData({
                    queryKey: hermesKeys.liveProviderIds,
                    queryFn: () => providersApi.getHermesLiveProviderIds(),
                  })
                : (
                    await queryClient.ensureQueryData({
                      queryKey: ["pi", "currentState"],
                      queryFn: () => piApi.getCurrentState(),
                    })
                  ).enabledProviderIds;
      } catch (error) {
        console.error(
          "[App] Failed to load live provider IDs for duplication",
          error,
        );
        const errorMessage = extractErrorMessage(error);
        toast.error(
          t("provider.duplicateLiveIdsLoadFailed", {
            defaultValue: "读取配置中的供应商标识失败，请先修复配置后再试",
          }) + (errorMessage ? `: ${errorMessage}` : ""),
        );
        return;
      }
      const existingKeys = Array.from(
        new Set([...Object.keys(providers), ...liveProviderIds]),
      );
      duplicatedProvider.providerKey = generateUniqueProviderCopyKey(
        provider.id,
        existingKeys,
      );
      duplicatedProvider.addToLive = false;
    }

    if (provider.sortIndex !== undefined) {
      const updates = Object.values(providers)
        .filter(
          (p) =>
            p.sortIndex !== undefined &&
            p.sortIndex >= newSortIndex! &&
            p.id !== provider.id,
        )
        .map((p) => ({
          id: p.id,
          sortIndex: p.sortIndex! + 1,
        }));

      if (updates.length > 0) {
        try {
          await providersApi.updateSortOrder(updates, activeApp);
        } catch (error) {
          console.error("[App] Failed to update sort order", error);
          toast.error(
            t("provider.sortUpdateFailed", {
              defaultValue: "排序更新失败",
            }),
          );
          return; // 如果排序更新失败，不继续添加
        }
      }
    }

    await addProvider(duplicatedProvider);
  };

  const handleOpenTerminal = async (provider: Provider) => {
    try {
      const selectedDir = await settingsApi.pickDirectory();
      if (!selectedDir) {
        return;
      }

      await providersApi.openTerminal(provider.id, activeApp, {
        cwd: selectedDir,
      });
      toast.success(
        t("provider.terminalOpened", {
          defaultValue: "终端已打开",
        }),
      );
    } catch (error) {
      console.error("[App] Failed to open terminal", error);
      const errorMessage = extractErrorMessage(error);
      toast.error(
        t("provider.terminalOpenFailed", {
          defaultValue: "打开终端失败",
        }) + (errorMessage ? `: ${errorMessage}` : ""),
      );
    }
  };

  const handleImportSuccess = async () => {
    try {
      await queryClient.invalidateQueries({
        queryKey: ["providers"],
        refetchType: "all",
      });
      await queryClient.refetchQueries({
        queryKey: ["providers"],
        type: "all",
      });
    } catch (error) {
      console.error("[App] Failed to refresh providers after import", error);
      await refetch();
    }
    try {
      await providersApi.updateTrayMenu();
    } catch (error) {
      console.error("[App] Failed to refresh tray menu", error);
    }
  };

  // MultiRouter provider 只能在专用工作台里编辑，避免落入通用 Provider 表单后走到旧 route 编辑器。
  const openCodexRouterWorkspace = (
    provider?: Provider | null,
    tab: WorkspaceTab = "routes",
  ) => {
    setActiveApp("codex");
    setCodexRouterWorkspaceTarget({
      providerId: provider?.id ?? null,
      tab,
    });
    setEditingProvider(null);
    setCurrentView("codexRouter");
  };

  // 从首页 CTA 进入入口选择面板；用户可以随时退出，也可以选择引导或直接进入工作台。
  const handleStartCodexMultiRouterWizard = async () => {
    setActiveApp("codex");
    setCurrentView("providers");
    await queryClient.invalidateQueries({ queryKey: ["providers", "codex"] });
    await refetch();
    setIsCodexMultiRouterEntryChoiceOpen(true);
  };

  const handleCreateCodexMultiRouter = () => {
    if (data?.codexEditorError) {
      toast.error(data.codexEditorError);
      return;
    }
    setActiveApp("codex");
    setCodexMultiRouterWizardMode("create");
    setCodexMultiRouterWizardPlanId(undefined);
    setNewlyCreatedCodexProviderIds([]);
    setIsCodexMultiRouterEntryChoiceOpen(false);
    setIsCodexMultiRouterWizardOpen(true);
  };

  const handleEditCodexMultiRouter = (provider: Provider) => {
    if (data?.codexEditorError) {
      toast.error(data.codexEditorError);
      return;
    }
    setActiveApp("codex");
    setCodexMultiRouterWizardMode("edit");
    setCodexMultiRouterWizardPlanId(provider.id);
    setNewlyCreatedCodexProviderIds([]);
    setIsCodexMultiRouterEntryChoiceOpen(false);
    setIsCodexMultiRouterWizardOpen(true);
  };

  // 用户选择跳过引导时直接进入 MultiRouter 状态页；没有已保存方案时打开工作台空状态。
  const handleOpenCodexMultiRouterWorkspaceDirectly = () => {
    const existingPlan = Object.values(providers).find((provider) =>
      isRoutingPlan(provider),
    );
    setIsCodexMultiRouterEntryChoiceOpen(false);
    openCodexRouterWorkspace(existingPlan ?? null, "status");
  };

  // 目标 Provider 的 switch 路径会在同一个后端切换锁内启动代理并完成接管；
  // 这里不能先接管当前 Provider，否则会短暂写入错误的模型目录与 managed roles。
  const handleEnableCodexMultiRouterPlan = async (provider: Provider) => {
    setActiveApp("codex");
    await enableCodexMultiRouterPlan(provider, switchProvider);
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ["proxyStatus"] }),
      queryClient.invalidateQueries({ queryKey: ["proxyTakeoverStatus"] }),
      queryClient.invalidateQueries({ queryKey: ["providers", "codex"] }),
      queryClient.invalidateQueries({ queryKey: usageKeys.all }),
    ]);
    await Promise.all([
      queryClient.refetchQueries({ queryKey: ["proxyStatus"], type: "active" }),
      queryClient.refetchQueries({
        queryKey: ["proxyTakeoverStatus"],
        type: "active",
      }),
      queryClient.refetchQueries({
        queryKey: ["providers", "codex"],
        type: "active",
      }),
      queryClient.refetchQueries({ queryKey: usageKeys.all, type: "active" }),
    ]);
    openCodexRouterWorkspace(provider, "status");
  };

  // Provider 列表也是启用入口。schema v1 必须先进入带 preview/token/revision
  // 的编辑向导，不能绕过显式迁移直接 switch；schema v2 才允许原子启用。
  const handleSwitchProviderFromList = (provider: Provider) => {
    if (activeApp === "codex" && isRoutingPlan(provider)) {
      const routing = provider.settingsConfig?.codexRouting as
        | { schemaVersion?: number }
        | undefined;
      if (routing?.schemaVersion !== 2) {
        handleEditCodexMultiRouter(provider);
        return;
      }
      return handleEnableCodexMultiRouterPlan(provider);
    }
    return switchProvider(provider);
  };

  // 历史修复写入完成后，先提示重启 Codex，再征求点赞并用默认浏览器打开 CCSwitchMulti 仓库。
  const handleCodexHistoryRepairCompleted = async () => {
    toast.success("历史记录修复已完成。请完整重启 Codex 后再继续使用。", {
      closeButton: true,
      duration: 10000,
    });
    const shouldOpenHome = window.confirm(
      [
        "历史记录修复已完成，请完整重启 Codex，让侧边栏和模型状态重新加载。",
        "",
        "如果 CCSwitchMulti 这套 MultiRouter 配置帮到了你，可以帮我在 GitHub 仓库点个 Star 吗？",
        "点击“确定”会用默认浏览器打开 CCSwitchMulti 的 GitHub 仓库页面。",
      ].join("\n"),
    );
    if (shouldOpenHome) {
      await settingsApi.openExternal(
        "https://github.com/BigStrongSun/ccswitchmulti",
      );
    }
  };

  const notifyWindowControlError = (error: unknown) => {
    toast.error(
      t("notifications.windowControlFailed", {
        defaultValue: "窗口控制失败：{{error}}",
        error: extractErrorMessage(error),
      }),
    );
  };

  const handleWindowMinimize = async () => {
    try {
      await getCurrentWindow().minimize();
    } catch (error) {
      console.error("[App] Failed to minimize window", error);
      notifyWindowControlError(error);
    }
  };

  const handleWindowToggleMaximize = async () => {
    try {
      const currentWindow = getCurrentWindow();
      await currentWindow.toggleMaximize();
      setIsWindowMaximized(await currentWindow.isMaximized());
    } catch (error) {
      console.error("[App] Failed to toggle maximize", error);
      notifyWindowControlError(error);
    }
  };

  const handleWindowClose = async () => {
    try {
      await getCurrentWindow().close();
    } catch (error) {
      console.error("[App] Failed to close window", error);
      notifyWindowControlError(error);
    }
  };

  const handleOpenSkillsDiscovery = () => {
    setSkillsDiscoverySource("repos");
    setCurrentView("skillsDiscovery");
  };

  const renderContent = () => {
    const content = (() => {
      switch (currentView) {
        case "settings":
          return (
            <SettingsPage
              open={true}
              onOpenChange={() => setCurrentView("providers")}
              onImportSuccess={handleImportSuccess}
              defaultTab={settingsDefaultTab}
            />
          );
        case "prompts":
          return (
            <PromptPanel
              ref={promptPanelRef}
              open={true}
              onOpenChange={() => setCurrentView("providers")}
              appId={sharedFeatureApp}
              onInteractionBlockedChange={setPromptManagementBusy}
              onNavigationBlockedChange={setPromptNavigationBusy}
              onPrimaryActionChange={setPromptPrimaryAction}
            />
          );
        case "hermesMemory":
          return <HermesMemoryPanel />;
        case "openaiApi":
          return <OpenAICompatibleApiPage />;
        case "codexRouter":
          if (data?.codexEditorError)
            return (
              <div role="alert" className="p-6">
                {data.codexEditorError}
              </div>
            );
          return (
            <CodexRouterWorkspacePage
              providers={codexWizardProviders}
              proxyStatus={proxyStatus}
              isProxyRunning={isProxyRunning}
              isCodexTakeoverActive={Boolean(takeoverStatus?.codex)}
              activeProviderId={codexActiveProviderId}
              initialProviderId={codexRouterWorkspaceTarget.providerId}
              initialTab={codexRouterWorkspaceTarget.tab}
              onEditProvider={(provider) => {
                if (isRoutingPlan(provider)) {
                  openCodexRouterWorkspace(provider, "routes");
                  return;
                }
                setEditingProvider(provider);
              }}
              onCreateProvider={() => {
                setActiveApp("codex");
                setIsAddOpen(true);
              }}
              onDeletePlan={(provider) =>
                setConfirmAction({ provider, action: "delete" })
              }
            />
          );
        case "codexUsage":
          return <CodexUsagePage />;
        case "skills":
          return (
            <UnifiedSkillsPanel
              ref={unifiedSkillsPanelRef}
              onOpenDiscovery={handleOpenSkillsDiscovery}
              onInteractionBlockedChange={setSkillsManagementBusy}
              onNavigationBlockedChange={setSkillsNavigationBusy}
              onCheckUpdatesStateChange={setSkillsCheckUpdatesState}
              currentApp={
                sharedFeatureApp === "openclaw" ? "claude" : sharedFeatureApp
              }
            />
          );
        case "skillsDiscovery":
          return (
            <SkillsPage
              ref={skillsPageRef}
              initialApp={
                sharedFeatureApp === "openclaw" ? "claude" : sharedFeatureApp
              }
              onSourceChange={setSkillsDiscoverySource}
            />
          );
        case "mcp":
          return (
            <UnifiedMcpPanel
              ref={mcpPanelRef}
              onOpenChange={() => setCurrentView("providers")}
              onInteractionBlockedChange={setMcpManagementBusy}
            />
          );
        case "agents":
          return (
            <AgentsPanel onOpenChange={() => setCurrentView("providers")} />
          );
        case "universal":
          return (
            <div className="px-6 pt-4">
              <UniversalProviderPanel />
            </div>
          );

        case "sessions":
          return (
            <SessionManagerPage
              key={sharedFeatureApp}
              appId={sharedFeatureApp}
              initialCodexHistoryRepair={
                sharedFeatureApp === "codex" && openCodexHistoryRepair
              }
              onInitialCodexHistoryRepairConsumed={() =>
                setOpenCodexHistoryRepair(false)
              }
              onCodexHistoryRepairCompleted={
                sharedFeatureApp === "codex"
                  ? handleCodexHistoryRepairCompleted
                  : undefined
              }
            />
          );
        case "workspace":
          return <WorkspaceFilesPanel />;
        case "openclawEnv":
          return <EnvPanel />;
        case "openclawTools":
          return <ToolsPanel />;
        case "openclawAgents":
          return <AgentsDefaultsPanel />;
        default:
          return (
            <div className="px-6 flex flex-col flex-1 min-h-0 overflow-hidden">
              <div className="flex-1 overflow-y-auto overflow-x-hidden pb-12 px-1">
                <AnimatePresence mode="wait">
                  <motion.div
                    key={activeApp}
                    initial={{ opacity: 0 }}
                    animate={{ opacity: 1 }}
                    exit={{ opacity: 0 }}
                    transition={{ duration: 0.15 }}
                    className="space-y-4"
                  >
                    <ProviderList
                      providers={providers}
                      currentProviderId={currentProviderId}
                      appId={activeApp}
                      isLoading={isLoading}
                      isProxyRunning={currentAppUsesProxy && isProxyRunning}
                      isProxyTakeover={
                        isProxyRunning && isCurrentAppTakeoverActive
                      }
                      activeProviderId={activeProviderId}
                      onSwitch={handleSwitchProviderFromList}
                      onEdit={(provider) => {
                        if (activeApp === "codex" && isRoutingPlan(provider)) {
                          openCodexRouterWorkspace(provider, "routes");
                          return;
                        }
                        setEditingProvider(provider);
                      }}
                      onDelete={(provider) =>
                        setConfirmAction({ provider, action: "delete" })
                      }
                      onRemoveFromConfig={
                        activeApp === "opencode" ||
                        activeApp === "openclaw" ||
                        activeApp === "hermes" ||
                        activeApp === "pi"
                          ? (provider) =>
                              setConfirmAction({ provider, action: "remove" })
                          : undefined
                      }
                      onDisableOmo={
                        activeApp === "opencode" ? handleDisableOmo : undefined
                      }
                      onDisableOmoSlim={
                        activeApp === "opencode"
                          ? handleDisableOmoSlim
                          : undefined
                      }
                      onDuplicate={handleDuplicateProvider}
                      onConfigureUsage={setUsageProvider}
                      onOpenWebsite={handleOpenWebsite}
                      onOpenTerminal={
                        activeApp === "claude" ? handleOpenTerminal : undefined
                      }
                      onCreate={() => setIsAddOpen(true)}
                      onStartCodexMultiRouterWizard={
                        activeApp === "codex"
                          ? handleStartCodexMultiRouterWizard
                          : undefined
                      }
                      onSetAsDefault={
                        activeApp === "openclaw"
                          ? setAsDefaultModel
                          : activeApp === "hermes"
                            ? switchProvider
                            : undefined
                      }
                    />
                  </motion.div>
                </AnimatePresence>
              </div>
            </div>
          );
      }
    })();

    return (
      <AnimatePresence mode="wait">
        <motion.div
          key={currentView}
          className="flex-1 min-h-0"
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          transition={{ duration: 0.2 }}
        >
          {content}
        </motion.div>
      </AnimatePresence>
    );
  };

  return (
    <div
      className="flex flex-col h-screen overflow-hidden bg-background text-foreground selection:bg-primary/30 pb-4"
      style={{ overflowX: "hidden", paddingTop: contentTopOffset }}
    >
      {(dragBarHeight > 0 || useAppWindowControls) && (
        <div
          className="fixed top-0 left-0 right-0 z-[70] flex items-center justify-end px-2"
          data-tauri-drag-region
          style={{ WebkitAppRegion: "drag", height: dragBarHeight } as any}
        >
          {useAppWindowControls && (
            <div
              className="flex items-center gap-1"
              style={{ WebkitAppRegion: "no-drag" } as any}
            >
              <Button
                variant="ghost"
                size="icon"
                onClick={() => void handleWindowMinimize()}
                title={t("header.windowMinimize")}
                className="h-7 w-7"
              >
                <Minus className="w-4 h-4" />
              </Button>
              <Button
                variant="ghost"
                size="icon"
                onClick={() => void handleWindowToggleMaximize()}
                title={
                  isWindowMaximized
                    ? t("header.windowRestore")
                    : t("header.windowMaximize")
                }
                className="h-7 w-7"
              >
                {isWindowMaximized ? (
                  <Minimize2 className="w-4 h-4" />
                ) : (
                  <Maximize2 className="w-4 h-4" />
                )}
              </Button>
              <Button
                variant="ghost"
                size="icon"
                onClick={() => void handleWindowClose()}
                title={t("header.windowClose")}
                className="h-7 w-7 hover:bg-red-500/15 hover:text-red-500"
              >
                <X className="w-4 h-4" />
              </Button>
            </div>
          )}
        </div>
      )}
      {showEnvBanner && envConflicts.length > 0 && (
        <EnvWarningBanner
          conflicts={envConflicts}
          onDismiss={() => {
            setShowEnvBanner(false);
            sessionStorage.setItem("env_banner_dismissed", "true");
          }}
          onDeleted={async () => {
            try {
              const allConflicts = await checkAllEnvConflicts();
              const flatConflicts = Object.values(allConflicts).flat();
              setEnvConflicts(flatConflicts);
              if (flatConflicts.length === 0) {
                setShowEnvBanner(false);
              }
            } catch (error) {
              console.error(
                "[App] Failed to re-check conflicts after deletion:",
                error,
              );
            }
          }}
        />
      )}

      <header
        className="fixed z-50 w-full transition-all duration-300 bg-background/80 backdrop-blur-md"
        {...DRAG_REGION_ATTR}
        style={
          {
            ...DRAG_REGION_STYLE,
            top: dragBarHeight,
            height: HEADER_HEIGHT,
          } as any
        }
      >
        <div
          className="flex h-full items-center justify-between gap-2 px-6"
          {...DRAG_REGION_ATTR}
          style={{ ...DRAG_REGION_STYLE } as any}
        >
          <div
            className="flex items-center gap-1"
            style={{ WebkitAppRegion: "no-drag" } as any}
          >
            {currentView !== "providers" ? (
              <div className="flex items-center gap-2">
                <Button
                  variant="outline"
                  size="icon"
                  disabled={managementBusy}
                  onClick={() =>
                    setCurrentView(
                      currentView === "skillsDiscovery"
                        ? "skills"
                        : "providers",
                    )
                  }
                  className={cn(
                    "mr-2 rounded-lg",
                    managementBusy && "disabled:opacity-100",
                  )}
                >
                  <ArrowLeft className="w-4 h-4" />
                </Button>
                <h1 className="text-lg font-semibold">
                  {currentView === "settings" && t("settings.title")}
                  {currentView === "prompts" &&
                    t("prompts.title", {
                      appName: t(`apps.${sharedFeatureApp}`),
                    })}
                  {currentView === "skills" && t("skills.title")}
                  {currentView === "skillsDiscovery" && t("skills.title")}
                  {currentView === "mcp" && t("mcp.unifiedPanel.title")}
                  {currentView === "agents" && t("agents.title")}
                  {currentView === "universal" &&
                    t("universalProvider.title", {
                      defaultValue: "统一供应商",
                    })}
                  {currentView === "sessions" && t("sessionManager.title")}
                  {currentView === "workspace" && t("workspace.title")}
                  {currentView === "openclawEnv" && t("openclaw.env.title")}
                  {currentView === "openclawTools" && t("openclaw.tools.title")}
                  {currentView === "openclawAgents" &&
                    t("openclaw.agents.title")}
                  {currentView === "hermesMemory" && t("hermes.memory.title")}
                  {currentView === "codexRouter" && "Codex 多模型路由"}
                  {currentView === "codexUsage" && "Codex 用量与重置额度"}
                  {currentView === "openaiApi" && "第三方 Agent API"}
                </h1>
              </div>
            ) : (
              <div className="flex items-center gap-2">
                <div className="relative inline-flex items-center">
                  <a
                    href={CCSWITCHMULTI_REPOSITORY_URL}
                    target="_blank"
                    rel="noreferrer"
                    className={cn(
                      "text-xl font-semibold transition-colors",
                      isProxyRunning && isCurrentAppTakeoverActive
                        ? "text-emerald-500 hover:text-emerald-600 dark:text-emerald-400 dark:hover:text-emerald-300"
                        : "text-blue-500 hover:text-blue-600 dark:text-blue-400 dark:hover:text-blue-300",
                    )}
                  >
                    CCSwitchMulti
                  </a>
                </div>
                <Button
                  variant="ghost"
                  size="icon"
                  onClick={() => {
                    setSettingsDefaultTab("general");
                    setCurrentView("settings");
                  }}
                  title={t("common.settings")}
                  className="hover:bg-black/5 dark:hover:bg-white/5"
                >
                  <Settings className="w-4 h-4" />
                </Button>
                <UpdateBadge
                  onClick={() => {
                    setSettingsDefaultTab("about");
                    setCurrentView("settings");
                  }}
                />
                {isCurrentAppTakeoverActive && (
                  <Button
                    variant="ghost"
                    size="icon"
                    onClick={() => {
                      setSettingsDefaultTab("usage");
                      setCurrentView("settings");
                    }}
                    title={t("usage.title", {
                      defaultValue: "使用统计",
                    })}
                    className="hover:bg-black/5 dark:hover:bg-white/5"
                  >
                    <BarChart2 className="w-4 h-4" />
                  </Button>
                )}
              </div>
            )}
          </div>

          <div className="flex flex-1 min-w-0 items-center justify-end gap-1.5">
            {currentView === "providers" &&
              (activeApp === "claude-desktop" || proxyAppId) && (
                <div
                  className="flex shrink-0 items-center gap-1.5"
                  style={{ WebkitAppRegion: "no-drag" } as any}
                >
                  {activeApp === "claude-desktop" ? (
                    <ClaudeDesktopRouteToggle />
                  ) : proxyAppId ? (
                    <>
                      {settingsData?.enableLocalProxy && (
                        <ProxyToggle activeApp={proxyAppId} />
                      )}
                      {settingsData?.enableFailoverToggle && (
                        <FailoverToggle activeApp={proxyAppId} />
                      )}
                    </>
                  ) : null}
                </div>
              )}
            {currentView === "providers" &&
              (settingsData?.showProfileSwitcher ?? true) && (
                <div
                  className="flex shrink-0 items-center"
                  style={{ WebkitAppRegion: "no-drag" } as any}
                >
                  <ProfileSwitcher activeApp={activeApp} />
                </div>
              )}
            <div className="flex min-w-0 flex-1 items-center justify-end overflow-hidden py-4">
              {currentView === "providers" && (
                <AppSwitcher
                  activeApp={activeApp}
                  onSwitch={setActiveApp}
                  visibleApps={visibleApps}
                />
              )}
            </div>
            <div className="flex shrink-0 items-center py-4 pr-2">
              <div
                className="flex shrink-0 items-center gap-1.5"
                style={{ WebkitAppRegion: "no-drag" } as any}
              >
                {currentView === "prompts" && promptPrimaryAction && (
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={promptManagementBusy}
                    onClick={() => promptPanelRef.current?.openAdd()}
                    className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                  >
                    <Plus className="w-4 h-4 mr-2" />
                    {t(
                      promptPrimaryAction === "template"
                        ? "pi.prompts.newTemplate"
                        : "prompts.add",
                    )}
                  </Button>
                )}
                {currentView === "mcp" && (
                  <>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={mcpManagementBusy}
                      onClick={() => mcpPanelRef.current?.openImport()}
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <Download className="w-4 h-4 mr-2" />
                      {t("mcp.importExisting")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={mcpManagementBusy}
                      onClick={() => mcpPanelRef.current?.openAdd()}
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <Plus className="w-4 h-4 mr-2" />
                      {t("mcp.addMcp")}
                    </Button>
                  </>
                )}
                {currentView === "skills" && (
                  <>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={
                        skillsManagementBusy ||
                        skillsCheckUpdatesState.isChecking ||
                        !skillsCheckUpdatesState.hasSkills
                      }
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.checkUpdates()
                      }
                      className={cn(
                        "hover:bg-black/5 dark:hover:bg-white/5",
                        skillsManagementBusy && "disabled:opacity-100",
                      )}
                    >
                      {skillsCheckUpdatesState.isChecking ? (
                        <Loader2 className="w-4 h-4 mr-2 animate-spin" />
                      ) : (
                        <RefreshCw className="w-4 h-4 mr-2" />
                      )}
                      {skillsCheckUpdatesState.isChecking
                        ? t("skills.checkingUpdates")
                        : t("skills.checkUpdates")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openRestoreFromBackup()
                      }
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <History className="w-4 h-4 mr-2" />
                      {t("skills.restoreFromBackup.button")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openInstallFromZip()
                      }
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <FolderArchive className="w-4 h-4 mr-2" />
                      {t("skills.installFromZip.button")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openImport()
                      }
                      className="relative hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                      title={
                        hasUnmanagedSkills
                          ? t("skills.unmanagedAvailable")
                          : undefined
                      }
                    >
                      <Download className="w-4 h-4 mr-2" />
                      {t("skills.import")}
                      {hasUnmanagedSkills && (
                        <span
                          className="absolute top-1 right-1 h-2 w-2 rounded-full bg-green-500"
                          aria-hidden="true"
                        />
                      )}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openDiscovery()
                      }
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <Search className="w-4 h-4 mr-2" />
                      {t("skills.discover")}
                    </Button>
                  </>
                )}
                {currentView === "skillsDiscovery" && (
                  <>
                    {getSkillsPageHeaderActions(skillsDiscoverySource).map(
                      ({ key, labelKey, Icon, execute }) => (
                        <Button
                          key={key}
                          variant="ghost"
                          size="sm"
                          onClick={() => execute(skillsPageRef.current)}
                          className="hover:bg-black/5 dark:hover:bg-white/5"
                        >
                          <Icon className="w-4 h-4 mr-2" />
                          {t(labelKey)}
                        </Button>
                      ),
                    )}
                  </>
                )}
                {currentView === "providers" && (
                  <>
                    <div className="flex items-center gap-1 p-1 bg-muted rounded-xl">
                      <AnimatePresence mode="wait">
                        <motion.div
                          key={
                            activeApp === "openclaw"
                              ? "openclaw"
                              : activeApp === "hermes"
                                ? "hermes"
                                : activeApp === "grokbuild"
                                  ? "grokbuild"
                                  : "default"
                          }
                          className="flex items-center gap-1"
                          initial={{ opacity: 0 }}
                          animate={{ opacity: 1 }}
                          exit={{ opacity: 0 }}
                          transition={{ duration: 0.15 }}
                        >
                          {activeApp === "hermes" ? (
                            <>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("skills")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("skills.manage")}
                              >
                                <Wrench className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("hermesMemory")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("hermes.memory.title")}
                              >
                                <Brain className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => void openHermesWebUI()}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("hermes.webui.open")}
                              >
                                <LayoutDashboard className="w-4 h-4" />
                              </Button>
                              {hasMcpSupport && (
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  onClick={() => setCurrentView("mcp")}
                                  className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                  title={t("mcp.title")}
                                >
                                  <McpIcon size={16} />
                                </Button>
                              )}
                            </>
                          ) : activeApp === "openclaw" ? (
                            <>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("workspace")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("workspace.manage")}
                              >
                                <FolderOpen className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openclawEnv")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("openclaw.env.title")}
                              >
                                <KeyRound className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openclawTools")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("openclaw.tools.title")}
                              >
                                <Shield className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openclawAgents")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("openclaw.agents.title")}
                              >
                                <Cpu className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("sessions")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("sessionManager.title")}
                              >
                                <History className="w-4 h-4" />
                              </Button>
                            </>
                          ) : (
                            <>
                              {activeApp === "codex" && (
                                <>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() =>
                                      openCodexRouterWorkspace(null, "status")
                                    }
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title="Codex 多模型路由"
                                  >
                                    <RouteIcon className="w-4 h-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() => setCurrentView("codexUsage")}
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title="Codex 用量与重置额度"
                                  >
                                    <BarChart2 className="w-4 h-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() =>
                                      void codexConfigConsistency.openStatusPanel()
                                    }
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title={t(
                                      "codexConfigConsistency.statusTitle",
                                    )}
                                  >
                                    <RefreshCw className="w-4 h-4" />
                                  </Button>
                                </>
                              )}
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openaiApi")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title="第三方 Agent API"
                              >
                                <Network className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("skills")}
                                className={cn(
                                  "text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5",
                                  "transition-all duration-200 ease-in-out overflow-hidden",
                                  hasSkillsSupport
                                    ? "opacity-100 w-8 scale-100 px-2"
                                    : "opacity-0 w-0 scale-75 pointer-events-none px-0 -ml-1",
                                )}
                                title={t("skills.manage")}
                              >
                                <Wrench className="flex-shrink-0 w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("prompts")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("prompts.manage")}
                              >
                                <Book className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("sessions")}
                                className={cn(
                                  "text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5",
                                  "transition-all duration-200 ease-in-out overflow-hidden",
                                  hasSessionSupport
                                    ? "opacity-100 w-8 scale-100 px-2"
                                    : "opacity-0 w-0 scale-75 pointer-events-none px-0 -ml-1",
                                )}
                                title={t("sessionManager.title")}
                              >
                                <History className="flex-shrink-0 w-4 h-4" />
                              </Button>
                              {hasMcpSupport && (
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  onClick={() => setCurrentView("mcp")}
                                  className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                  title={t("mcp.title")}
                                >
                                  <McpIcon size={16} />
                                </Button>
                              )}
                            </>
                          )}
                        </motion.div>
                      </AnimatePresence>
                    </div>

                    <Button
                      onClick={() => setIsAddOpen(true)}
                      size="icon"
                      className={`ml-2 ${addActionButtonClass}`}
                    >
                      <Plus className="w-5 h-5" />
                    </Button>
                  </>
                )}
              </div>
            </div>
          </div>
        </div>
      </header>

      <main className="flex-1 min-h-0 flex flex-col overflow-y-auto animate-fade-in">
        {isOpenClawView && openclawHealthWarnings.length > 0 && (
          <OpenClawHealthBanner warnings={openclawHealthWarnings} />
        )}
        {renderContent()}
      </main>

      <AddProviderDialog
        open={isAddOpen}
        onOpenChange={(nextOpen) => {
          setIsAddOpen(nextOpen);
          if (
            nextOpen ||
            !isCodexMultiRouterWizardOpen ||
            !codexProviderIdsBeforeWizardAddRef.current
          ) {
            return;
          }
          const beforeIds = codexProviderIdsBeforeWizardAddRef.current;
          codexProviderIdsBeforeWizardAddRef.current = null;
          void (async () => {
            try {
              const nextProviders = await providersApi.getAll("codex");
              const createdIds = Object.keys(nextProviders).filter(
                (providerId) => !beforeIds.has(providerId),
              );
              setNewlyCreatedCodexProviderIds(createdIds);
              await queryClient.invalidateQueries({
                queryKey: ["providers", "codex"],
              });
            } catch (error) {
              toast.error(
                `新增模型源后刷新失败：${extractErrorMessage(error)}`,
                { closeButton: true },
              );
            }
          })();
        }}
        appId={activeApp}
        panelZIndexClassName={
          isCodexMultiRouterWizardOpen
            ? WIZARD_CHILD_PANEL_Z_INDEX_CLASS
            : undefined
        }
        onSubmit={addProvider}
      />

      <ExternalAgentAuthNotice
        onOpenAuth={() => {
          setEditingProvider(null);
          setSettingsDefaultTab("auth");
          setCurrentView("settings");
        }}
      />
      <Dialog
        open={isCodexMultiRouterEntryChoiceOpen}
        onOpenChange={setIsCodexMultiRouterEntryChoiceOpen}
      >
        <DialogContent className="max-w-lg" zIndex="alert">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <RouteIcon className="h-5 w-5 text-primary" />
              配置多路模型
            </DialogTitle>
            <DialogDescription className="leading-6">
              先明确是创建独立的新方案，还是编辑一条已有方案。打开此窗口时会重新读取
              Provider 数据，避免沿用上次向导草稿。
            </DialogDescription>
          </DialogHeader>

          <div className="grid gap-3 px-6 py-4">
            <button
              type="button"
              onClick={handleCreateCodexMultiRouter}
              className="rounded-xl border border-blue-500/25 bg-gradient-to-r from-blue-500/10 via-background to-cyan-500/10 p-4 text-left shadow-sm transition-colors hover:border-blue-500/45 hover:from-blue-500/15"
            >
              <div className="flex items-center gap-2 font-medium">
                <Plus className="h-4 w-4 text-blue-500" />
                创建新配置
              </div>
              <p className="mt-2 text-sm leading-6 text-muted-foreground">
                从空白方案开始选择模型源。不会覆盖任何已有 MultiRouter。
              </p>
            </button>

            <div className="rounded-xl border border-violet-500/25 bg-gradient-to-r from-violet-500/10 via-background to-fuchsia-500/10 p-4 shadow-sm">
              <div className="flex items-center gap-2 font-medium">
                <Wrench className="h-4 w-4 text-violet-500" />
                编辑旧配置
              </div>
              <p className="mt-2 text-sm leading-6 text-muted-foreground">
                选择明确的方案后再进入向导；方案名称和 ID 会始终显示在顶部。
              </p>
              <div className="mt-3 max-h-40 space-y-2 overflow-y-auto pr-1">
                {codexRoutingPlans.length > 0 ? (
                  codexRoutingPlans.map((plan) => (
                    <button
                      key={plan.id}
                      type="button"
                      onClick={() => handleEditCodexMultiRouter(plan)}
                      className="flex w-full items-center justify-between gap-3 rounded-lg border border-border/60 bg-background/65 px-3 py-2 text-left transition hover:border-violet-500/40 hover:bg-violet-500/10"
                    >
                      <span className="min-w-0">
                        <span className="block truncate text-sm font-medium">
                          {plan.name}
                        </span>
                        <span className="block truncate text-xs text-muted-foreground">
                          {plan.id}
                        </span>
                      </span>
                      <span className="shrink-0 text-xs text-violet-600 dark:text-violet-300">
                        编辑
                      </span>
                    </button>
                  ))
                ) : (
                  <div className="rounded-lg border border-dashed border-border/70 px-3 py-3 text-xs text-muted-foreground">
                    暂无已有 MultiRouter，请先创建新配置。
                  </div>
                )}
              </div>
            </div>
          </div>

          <DialogFooter>
            <Button
              variant="outline"
              onClick={() => setIsCodexMultiRouterEntryChoiceOpen(false)}
            >
              暂不配置
            </Button>
            <Button
              variant="outline"
              onClick={handleOpenCodexMultiRouterWorkspaceDirectly}
            >
              <LayoutDashboard className="mr-2 h-4 w-4" />
              直接打开工作台
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {
        <CodexMultiRouterWizard
          open={isCodexMultiRouterWizardOpen}
          providers={codexWizardProviders}
          mode={codexMultiRouterWizardMode}
          planId={codexMultiRouterWizardPlanId}
          newlyCreatedProviderIds={newlyCreatedCodexProviderIds}
          onOpenChange={setIsCodexMultiRouterWizardOpen}
          onCreateProvider={() => {
            setActiveApp("codex");
            codexProviderIdsBeforeWizardAddRef.current = new Set(
              codexWizardProviders.map((provider) => provider.id),
            );
            setIsAddOpen(true);
          }}
          onOpenProviderConfig={(provider) => {
            setActiveApp("codex");
            setEditingProvider(provider);
          }}
          onOpenHistoryRepair={() => {
            setIsCodexMultiRouterWizardOpen(false);
            setActiveApp("codex");
            setOpenCodexHistoryRepair(true);
            setCurrentView("sessions");
          }}
          onOpenWorkspace={(provider, tab) =>
            openCodexRouterWorkspace(provider, tab)
          }
          onEnablePlan={handleEnableCodexMultiRouterPlan}
        />
      }

      <EditProviderDialog
        open={Boolean(editingProvider)}
        provider={effectiveEditingProvider}
        onOpenChange={(open) => {
          if (!open) {
            setEditingProvider(null);
          }
        }}
        onSubmit={handleEditProvider}
        appId={activeApp}
        isProxyTakeover={isCurrentAppTakeoverActive}
        panelZIndexClassName={
          isCodexMultiRouterWizardOpen
            ? WIZARD_CHILD_PANEL_Z_INDEX_CLASS
            : undefined
        }
      />

      {effectiveUsageProvider && (
        <UsageScriptModal
          key={effectiveUsageProvider.id}
          provider={effectiveUsageProvider}
          appId={activeApp}
          isOpen={Boolean(usageProvider)}
          onClose={() => setUsageProvider(null)}
          onSave={(script) => {
            if (usageProvider) {
              void saveUsageScript(usageProvider, script);
            }
          }}
        />
      )}

      <ConfirmDialog
        isOpen={Boolean(confirmAction)}
        title={
          confirmAction?.action === "remove"
            ? t("confirm.removeProvider")
            : t("confirm.deleteProvider")
        }
        message={
          confirmAction
            ? confirmAction.action === "remove"
              ? t("confirm.removeProviderMessage", {
                  name: confirmAction.provider.name,
                })
              : t("confirm.deleteProviderMessage", {
                  name: confirmAction.provider.name,
                })
            : ""
        }
        onConfirm={() => void handleConfirmAction()}
        onCancel={() => setConfirmAction(null)}
      />

      <ConfirmDialog
        isOpen={launchDashboardOpen}
        title={t("hermes.webui.launchConfirmTitle")}
        message={t("hermes.webui.launchConfirmMessage")}
        confirmText={t("hermes.webui.launchConfirmAction")}
        variant="info"
        onConfirm={() => {
          setLaunchDashboardOpen(false);
          void (async () => {
            try {
              await hermesApi.launchDashboard();
              toast.success(t("hermes.webui.launching"));
            } catch (error) {
              toast.error(t("hermes.webui.launchFailed"), {
                description: extractErrorMessage(error) || undefined,
              });
            }
          })();
        }}
        onCancel={() => setLaunchDashboardOpen(false)}
      />

      <Dialog
        open={activeStartupAttention === "codex-local-routing"}
        onOpenChange={(open) => {
          if (!open) {
            codexLocalRoutingNotice.dismiss();
          }
        }}
      >
        <DialogContent className="max-w-md" zIndex="alert">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <Shield className="h-5 w-5 text-amber-500" />
              Codex 本地路由已开启
            </DialogTitle>
            <DialogDescription className="leading-6">
              您正在使用本地路由功能，将由 ccsm 接管所有 codex
              流量，所以不要在使用 codex 时关闭本软件。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button onClick={codexLocalRoutingNotice.dismiss}>我知道了</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <DeepLinkImportDialog />
      <FirstRunNoticeDialog enabled={activeStartupAttention === "first-run"} />
      <CodexConfigConsistencyDialog
        report={
          activeStartupAttention === "codex-config-consistency" ||
          codexConfigConsistency.refresh.phase !== "idle"
            ? codexConfigConsistency.report
            : null
        }
        pending={codexConfigConsistency.pending}
        error={codexConfigConsistency.error}
        onApply={() => void codexConfigConsistency.resolve("apply_ccsm")}
        onKeep={() => void codexConfigConsistency.resolve("keep_codex")}
        onLater={() => void codexConfigConsistency.resolve("later")}
        onRetry={() => void codexConfigConsistency.recheck()}
        refresh={codexConfigConsistency.refresh}
        onInspectRefresh={() =>
          void codexConfigConsistency.inspectRuntimeRefresh()
        }
        onConfirmRefresh={() =>
          void codexConfigConsistency.confirmRuntimeRefresh()
        }
        onCancelRefresh={codexConfigConsistency.cancelRuntimeRefresh}
        onRetryRendererCompatibility={() =>
          void codexConfigConsistency.retryRendererCompatibility()
        }
      />
    </div>
  );
}

export default App;
