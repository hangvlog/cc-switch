import { invoke } from "@tauri-apps/api/core";

export interface CodexServerStatus {
  running: boolean;
  model?: string;
  models?: string[];
  availableQuota?: number;
  usedQuota?: number;
}

export interface ClawkitCodexConfigurationStatus {
  configured: boolean;
  model?: string;
  models?: string[];
  baseUrl?: string;
  configPath: string;
  availableQuota?: number;
  usedQuota?: number;
  canRollback: boolean;
}

export interface ClawkitCodexModelOptions {
  defaultModel: string;
  models: string[];
}

export interface CodexPlusPlusStatus {
  installed: boolean;
  summary: string;
}

export interface DiagnosticBundleUpload {
  bundleId: string;
  url: string;
  expiresAt: number;
  expiresInSeconds: number;
}

export interface DesktopRemoteStatus {
  enabled: boolean;
  phase: string;
  backgroundService?: boolean;
  serviceRunning?: boolean;
  ordinaryLaunchConfigured?: boolean;
  ordinaryLaunchReason?: string | null;
  mode?: "desktop-owner";
}
export interface DesktopCapabilities {
  build: string | null;
  canSend: boolean;
  socketAvailable: boolean;
  nativeCreation?: boolean;
  activity?: { ready: boolean; running?: boolean; reason?: string | null };
  codexHome: string;
}

export interface ClaudePageBridgeStatus {
  supported: boolean;
  serviceAlive?: boolean;
  connected: boolean;
  devToolsEnabled?: boolean;
  mcpRegistered?: boolean;
  autoInjectEnabled?: boolean;
  snapshotFresh?: boolean;
  liveSessionCount?: number;
  liveRunningCount?: number;
  liveBackgroundCount?: number;
  lastHeartbeatMs?: number | null;
  lastInjectCode?: number | null;
  lastInjectError?: string | null;
  appDataDetected?: boolean;
  restartRequired?: boolean;
}

export const remoteApi = {
  ownerStatus: () => invoke<DesktopRemoteStatus>("get_desktop_remote_status"),
  ownerCapabilities: () =>
    invoke<DesktopCapabilities>("get_desktop_remote_capabilities"),
  enableOwner: (enabled: boolean) =>
    invoke<DesktopRemoteStatus>("set_desktop_remote_enabled", { enabled }),
  launchOriginal: () => invoke<DesktopCapabilities>("launch_original_codex"),
  claudePageBridgeStatus: () =>
    invoke<ClaudePageBridgeStatus>("get_claude_page_bridge_status"),
  setClaudePageBridgeAutoInject: (enabled: boolean) =>
    invoke<ClaudePageBridgeStatus>("set_claude_page_bridge_auto_inject", {
      enabled,
    }),
  enableClaudeDevTools: () =>
    invoke<ClaudePageBridgeStatus>("enable_claude_dev_tools"),
  connectClaudePageBridge: () =>
    invoke<ClaudePageBridgeStatus>("connect_claude_page_bridge"),
  configurationStatus: () =>
    invoke<ClawkitCodexConfigurationStatus>(
      "get_clawkit_codex_configuration_status",
    ),
  modelOptions: () =>
    invoke<ClawkitCodexModelOptions>("get_clawkit_codex_model_options"),
  configure: (selectedModel?: string, baseUrl?: string) =>
    invoke<ClawkitCodexConfigurationStatus>("configure_clawkit_codex", {
      selectedModel: selectedModel || null,
      baseUrl: baseUrl || null,
    }),
  attachmentOptimization: (enabled: boolean) => invoke<boolean>("set_clawkit_attachment_optimization", { enabled }),
  uploadDiagnosticBundle: () =>
    invoke<DiagnosticBundleUpload>("upload_clawkit_diagnostic_bundle"),
  rollbackConfiguration: () =>
    invoke<ClawkitCodexConfigurationStatus>(
      "rollback_clawkit_codex_configuration",
    ),
  remoteStatus: () => invoke<CodexServerStatus>("get_codex_remote_status"),
  startRemote: (codexHomeOverride?: string) =>
    invoke<CodexServerStatus>("start_codex_remote_server", {
      codexHomeOverride: codexHomeOverride || null,
    }),
  send: (payload: string) =>
    invoke<void>("send_codex_remote_message", { payload }),
  stopRemote: () => invoke<CodexServerStatus>("stop_codex_remote_server"),
  codexPlusPlusStatus: () =>
    invoke<CodexPlusPlusStatus>("get_codex_plus_plus_status"),
  launchCodexPlusPlus: () => invoke<void>("launch_codex_plus_plus"),
};
