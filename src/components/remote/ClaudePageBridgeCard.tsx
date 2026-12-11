import { useEffect, useState } from "react";
import { toast } from "sonner";
import { remoteApi, type ClaudePageBridgeStatus } from "@/lib/api/remote";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { extractErrorMessage } from "@/utils/errorUtils";

export function ClaudePageBridgeCard() {
  const [status, setStatus] = useState<ClaudePageBridgeStatus | null>(null);
  const [connecting, setConnecting] = useState(false);
  const [enablingDevTools, setEnablingDevTools] = useState(false);
  const [togglingAuto, setTogglingAuto] = useState(false);

  useEffect(() => {
    let disposed = false;
    const refresh = async () => {
      try {
        const next = await remoteApi.claudePageBridgeStatus();
        if (!disposed) setStatus(next);
      } catch {
        /* Ignore transient polling errors while service restarts. */
      }
    };
    void refresh();
    const timer = setInterval(() => void refresh(), 5000);
    return () => {
      disposed = true;
      clearInterval(timer);
    };
  }, []);

  if (status && !status.supported) {
    return null;
  }

  const handleEnableDevTools = async () => {
    setEnablingDevTools(true);
    try {
      const next = await remoteApi.enableClaudeDevTools();
      setStatus(next);
      if (next.restartRequired) {
        toast.success("已开启 Claude 开发者模式，请重启一次 Claude Desktop 后再点击连接");
      } else {
        toast.info("Claude 开发者模式已开启，可直接点击连接");
      }
    } catch (error) {
      toast.error(extractErrorMessage(error) || "开启 Claude 开发者模式失败");
    } finally {
      setEnablingDevTools(false);
    }
  };

  const handleConnect = async () => {
    setConnecting(true);
    try {
      const next = await remoteApi.connectClaudePageBridge();
      setStatus(next);
      toast.success(
        next.liveSessionCount
          ? `Claude 页内桥接已连接，已同步 ${next.liveSessionCount} 个实时会话`
          : "Claude 页内桥接已连接",
      );
    } catch (error) {
      toast.error(extractErrorMessage(error) || "连接 Claude 页内桥接失败");
      void remoteApi.claudePageBridgeStatus().then(setStatus).catch(() => null);
    } finally {
      setConnecting(false);
    }
  };

  const handleAutoToggle = async (checked: boolean) => {
    setTogglingAuto(true);
    try {
      const next = await remoteApi.setClaudePageBridgeAutoInject(checked);
      setStatus(next);
      toast.success(
        checked
          ? "已启用 Claude 重载后自动重连页内桥接"
          : "已关闭自动重连（仍可手动连接或走原有兼容链路）",
      );
    } catch (error) {
      toast.error(extractErrorMessage(error) || "更新自动重连设置失败");
    } finally {
      setTogglingAuto(false);
    }
  };

  const badgeText = !status
    ? "检测中"
    : status.connected
      ? "已连接"
      : !status.appDataDetected
        ? "未检测到 Claude"
        : !status.devToolsEnabled
          ? "需开启开发者模式"
          : "未连接（自动走兼容链路）";

  const badgeVariant = status?.connected ? "default" : "secondary";

  return (
    <Card>
      <CardHeader>
        <div className="flex items-center justify-between gap-2">
          <CardTitle className="text-base">Claude 桌面页内加速桥接（可选）</CardTitle>
          <Badge variant={badgeVariant}>{badgeText}</Badge>
        </div>
      </CardHeader>
      <CardContent className="space-y-4 text-sm">
        <p className="text-muted-foreground">
          不修改 Claude 安装包与签名。连接后，手机端新建导入、切换 Bypass
          权限、归入侧边栏分组与中断桌面运行中的会话均走静默页内通道，无需抢占焦点，并实时同步子代理与后台任务状态；断开或锁屏时自动回退原有兼容链路。
        </p>

        <div className="flex flex-wrap items-center gap-3">
          {status && status.appDataDetected && !status.devToolsEnabled ? (
            <Button
              disabled={enablingDevTools}
              onClick={() => void handleEnableDevTools()}
            >
              {enablingDevTools ? "正在写入配置…" : "开启 Claude 开发者模式"}
            </Button>
          ) : null}
          <Button
            variant={status?.connected ? "outline" : "default"}
            disabled={
              connecting ||
              !status?.appDataDetected ||
              !status?.devToolsEnabled
            }
            onClick={() => void handleConnect()}
          >
            {connecting
              ? "正在连接…"
              : status?.connected
                ? "重新连接"
                : "立即连接页内桥接"}
          </Button>
        </div>

        <div className="flex items-center justify-between gap-4 rounded-md border px-3 py-2.5">
          <div className="space-y-0.5">
            <Label htmlFor="claude-page-bridge-auto" className="text-sm font-medium">
              Claude 重载后自动重连
            </Label>
            <p className="text-xs text-muted-foreground">
              监听 Claude 页面重载并在需要时通过离屏 DevTools 自动恢复连接（默认关闭，需要 macOS 辅助功能权限）。
            </p>
          </div>
          <Switch
            id="claude-page-bridge-auto"
            checked={Boolean(status?.autoInjectEnabled)}
            disabled={togglingAuto || !status?.appDataDetected}
            onCheckedChange={(checked) => void handleAutoToggle(checked)}
          />
        </div>

        {status?.connected ? (
          <p className="text-xs text-muted-foreground" role="status">
            {status.snapshotFresh
              ? `实时状态在线：已同步 ${status.liveSessionCount ?? 0} 个会话，运行中 ${status.liveRunningCount ?? 0} 个，含后台任务 ${status.liveBackgroundCount ?? 0} 个。`
              : "页内通道已连上，正在等待首份实时会话快照。"}
          </p>
        ) : status?.lastInjectError ? (
          <p className="text-xs text-muted-foreground" role="status">
            最近一次连接提示：{status.lastInjectError}
          </p>
        ) : (
          <p className="text-xs text-muted-foreground" role="status">
            {status?.serviceAlive === false
              ? "提示：请先在上方启用「手机远程」服务，再连接页内桥接。"
              : "未连接时不影响正常使用，所有手机远程操作都会自动回退到原有磁盘与 UDS 链路。"}
          </p>
        )}
      </CardContent>
    </Card>
  );
}
