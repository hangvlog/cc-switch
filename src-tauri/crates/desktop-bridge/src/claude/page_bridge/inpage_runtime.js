// ClawKit resident in-page bridge runtime for Claude Desktop (Stage 2).
// CSP-safe (zero eval), idempotent, and exclusive: intercepts `mcp-server-connected`
// in capture phase so Claude's built-in MCP client never contends for the MessagePort.
(() => {
  const SERVER_NAME = "clawkit-bridge";
  const VERSION = 2;
  const SNAPSHOT_DEBOUNCE_MS = 600;
  const HEARTBEAT_MS = 8000;

  if (window.__clawkitPageBridge?.destroy) {
    try {
      window.__clawkitPageBridge.destroy();
    } catch {}
  }

  let stopped = false;
  let activePort = null;
  let handshakeReady = false;
  let reconnectTimer = null;
  let snapshotTimer = null;
  let heartbeatTimer = null;
  let unsubEvents = null;
  let backoffMs = 1000;
  let nextInitId = 1;
  let snapshotInFlight = false;

  const cw = () => window["claude.web"] || {};
  const cs = () => window["claude.settings"] || {};

  function pickActiveScopeKey(scopes, groupId) {
    if (!scopes || typeof scopes !== "object") return null;
    const entries = Object.entries(scopes).filter(([, v]) => v && typeof v === "object");
    if (!entries.length) return null;
    if (groupId) {
      for (const [key, scope] of entries) {
        if (Array.isArray(scope.groups) && scope.groups.some((g) => g && g.id === groupId)) {
          return key;
        }
      }
    }
    entries.sort((a, b) => {
      const score = (s) =>
        Object.keys(s.assignments || {}).length + (Array.isArray(s.groups) ? s.groups.length : 0);
      return score(b[1]) - score(a[1]);
    });
    return entries[0][0];
  }

  function compactSession(s) {
    if (!s || typeof s !== "object" || typeof s.sessionId !== "string") return null;
    return {
      sessionId: s.sessionId,
      isRunning: Boolean(s.isRunning),
      turnRunning: Boolean(s.turnRunning),
      hasBackgroundActivity: Boolean(s.hasBackgroundActivity),
      hasBackgroundWork: Boolean(s.hasBackgroundWork),
      permissionMode: typeof s.permissionMode === "string" ? s.permissionMode : null,
      model: typeof s.model === "string" ? s.model : null,
      isArchived: Boolean(s.isArchived),
      lastActivityAt: typeof s.lastActivityAt === "number" ? s.lastActivityAt : 0,
      scheduledTaskId: typeof s.scheduledTaskId === "string" ? s.scheduledTaskId : null,
    };
  }

  async function pushSessionSnapshot(reason) {
    if (stopped || !activePort || !handshakeReady || snapshotInFlight) return;
    const ls = cw().LocalSessions;
    if (typeof ls?.getSessionList !== "function") {
      try {
        activePort.postMessage({
          jsonrpc: "2.0",
          method: "clawkit/heartbeat",
          params: { ts: Date.now(), version: VERSION, reason },
        });
      } catch {}
      return;
    }
    snapshotInFlight = true;
    try {
      const raw = await ls.getSessionList();
      const list = Array.isArray(raw) ? raw : (Array.isArray(raw?.sessions) ? raw.sessions : null);
      if (!list || stopped || !activePort || !handshakeReady) return;
      const sessions = [];
      for (const item of list) {
        const c = compactSession(item);
        if (!c) continue;
        // Include all non-archived sessions and any archived session that still has live activity.
        if (!c.isArchived || c.isRunning || c.turnRunning || c.hasBackgroundActivity || c.hasBackgroundWork) {
          sessions.push(c);
        }
      }
      activePort.postMessage({
        jsonrpc: "2.0",
        method: "clawkit/sessionSnapshot",
        params: { ts: Date.now(), version: VERSION, reason, sessions },
      });
    } catch {
      // Transient preload error; next event or heartbeat will refresh.
    } finally {
      snapshotInFlight = false;
    }
  }

  function scheduleSnapshot(reason) {
    if (stopped || !handshakeReady || snapshotTimer !== null) return;
    snapshotTimer = setTimeout(() => {
      snapshotTimer = null;
      pushSessionSnapshot(reason);
    }, SNAPSHOT_DEBOUNCE_MS);
  }

  function ensureEventSubscription() {
    if (unsubEvents || stopped) return;
    const ls = cw().LocalSessions;
    if (typeof ls?.onOnEvent === "function") {
      try {
        const unsub = ls.onOnEvent((ev) => {
          const t = ev?.type || "";
          // Skip high-frequency token stream deltas; refresh on lifecycle & state transitions.
          if (t === "stream_event" || t === "content_block_delta") return;
          scheduleSnapshot("event");
        });
        if (typeof unsub === "function") unsubEvents = unsub;
      } catch {}
    }
  }

  function startHeartbeat() {
    if (heartbeatTimer !== null) return;
    heartbeatTimer = setInterval(() => {
      if (stopped || !handshakeReady) return;
      pushSessionSnapshot("heartbeat");
    }, HEARTBEAT_MS);
  }

  async function handleRpc(op, params) {
    const ls = cw().LocalSessions;
    const ap = cs().AppPreferences;
    const au = cw().AutoUpdater;

    switch (op) {
      case "ping": {
        let runningCount = null;
        try {
          const running = await au?.getRunningLocalSessions?.();
          if (Array.isArray(running)) runningCount = running.length;
        } catch {}
        return {
          ok: true,
          version: VERSION,
          url: location.href,
          runningCount,
          hasLocalSessions: Boolean(ls),
          hasAppPreferences: Boolean(ap),
        };
      }

      case "getSessionList": {
        if (typeof ls?.getSessionList !== "function") {
          throw new Error("LocalSessions.getSessionList unavailable");
        }
        return await ls.getSessionList();
      }

      case "resumeCliSession": {
        const cliId = params?.cliSessionId;
        if (typeof cliId !== "string" || !cliId) {
          throw new Error("missing cliSessionId");
        }
        if (typeof ls?.resumeCliSession !== "function") {
          throw new Error("LocalSessions.resumeCliSession unavailable");
        }
        const res = await ls.resumeCliSession(cliId, Boolean(params?.allowArchived));
        scheduleSnapshot("resumeCliSession");
        return { ok: true, cliSessionId: cliId, result: res ?? null };
      }

      case "setPermissionMode": {
        const sid = params?.sessionId;
        const mode = params?.mode;
        if (typeof sid !== "string" || !sid || typeof mode !== "string" || !mode) {
          throw new Error("missing sessionId or mode");
        }
        if (typeof ls?.setPermissionMode !== "function") {
          throw new Error("LocalSessions.setPermissionMode unavailable");
        }
        const applied = await ls.setPermissionMode(sid, mode);
        scheduleSnapshot("setPermissionMode");
        return { ok: applied !== false, sessionId: sid, mode, applied };
      }

      case "assignGroup": {
        const sid = params?.sessionId;
        const gid = params?.groupId;
        if (typeof sid !== "string" || !sid || typeof gid !== "string" || !gid) {
          throw new Error("missing sessionId or groupId");
        }
        if (typeof ap?.getPreferences !== "function" || typeof ap?.patchCodePreferences !== "function") {
          throw new Error("AppPreferences IPC unavailable");
        }
        const prefs = await ap.getPreferences();
        const rawScopes = prefs?.epitaxyPrefs?.["dframe-group-scopes"];
        const scopeKey = pickActiveScopeKey(rawScopes, gid);
        if (!scopeKey) {
          throw new Error("no active dframe-group-scopes entry");
        }
        const nextScopes = structuredClone(rawScopes);
        const scope = nextScopes[scopeKey];
        scope.assignments = { ...(scope.assignments || {}), [`code:${sid}`]: gid };
        await ap.patchCodePreferences([{ key: "dframe-group-scopes", value: nextScopes }]);
        if (typeof ls?.setCustomGroups === "function" && Array.isArray(scope.groups)) {
          try {
            await ls.setCustomGroups({ groups: scope.groups, assignments: scope.assignments });
          } catch {}
        }
        return { ok: true, sessionId: sid, groupId: gid, scopeKey };
      }

      case "interruptSession": {
        const sid = params?.sessionId;
        if (typeof sid !== "string" || !sid) {
          throw new Error("missing sessionId");
        }
        if (typeof ls?.interrupt !== "function") {
          throw new Error("LocalSessions.interrupt unavailable");
        }
        await ls.interrupt(sid);
        scheduleSnapshot("interruptSession");
        return { ok: true, sessionId: sid };
      }

      case "stopSession": {
        const sid = params?.sessionId;
        if (typeof sid !== "string" || !sid) {
          throw new Error("missing sessionId");
        }
        if (typeof ls?.stop !== "function") {
          throw new Error("LocalSessions.stop unavailable");
        }
        await ls.stop(sid);
        scheduleSnapshot("stopSession");
        return { ok: true, sessionId: sid };
      }

      default:
        throw new Error(`unsupported op: ${op}`);
    }
  }

  function scheduleReconnect() {
    if (stopped || reconnectTimer !== null) return;
    const delay = backoffMs;
    backoffMs = Math.min(backoffMs * 2, 10000);
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      connect().catch(() => scheduleReconnect());
    }, delay);
  }

  function attachPort(port) {
    if (stopped) {
      try { port.close(); } catch {}
      return;
    }
    if (activePort && activePort !== port) {
      try { activePort.close(); } catch {}
    }
    activePort = port;
    handshakeReady = false;
    backoffMs = 1000;

    const initId = nextInitId++;
    port.onmessage = async (ev) => {
      const msg = ev.data;
      if (!msg || typeof msg !== "object") return;
      if (msg.id === initId && msg.result) {
        handshakeReady = true;
        port.postMessage({ jsonrpc: "2.0", method: "notifications/initialized" });
        ensureEventSubscription();
        startHeartbeat();
        pushSessionSnapshot("connect");
        return;
      }
      if (msg.method === "clawkit/rpc" && msg.id !== undefined) {
        try {
          const result = await handleRpc(msg.params?.op, msg.params?.params);
          port.postMessage({ jsonrpc: "2.0", id: msg.id, result });
        } catch (err) {
          port.postMessage({
            jsonrpc: "2.0",
            id: msg.id,
            error: { code: -32000, message: String(err && err.message || err) },
          });
        }
      }
    };
    port.onmessageerror = () => scheduleReconnect();
    port.start();
    port.postMessage({
      jsonrpc: "2.0",
      id: initId,
      method: "initialize",
      params: {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "clawkit-page-bridge", version: String(VERSION) },
      },
    });
  }

  function onWindowMessage(ev) {
    const d = ev.data;
    if (d && d.type === "mcp-server-connected" && d.serverName === SERVER_NAME && ev.ports?.[0]) {
      ev.stopImmediatePropagation();
      attachPort(ev.ports[0]);
    }
  }

  window.addEventListener("message", onWindowMessage, true);

  async function connect() {
    if (stopped) return;
    const bindings = window.claudeAppBindings;
    if (typeof bindings?.connectToMcpServer !== "function") {
      scheduleReconnect();
      return;
    }
    try {
      await cs().MCP?.getMcpServersConfig?.(true);
    } catch {}
    try {
      await bindings.connectToMcpServer(SERVER_NAME);
    } catch {
      scheduleReconnect();
    }
  }

  window.__clawkitPageBridge = {
    version: VERSION,
    isConnected: () => Boolean(activePort && handshakeReady),
    reconnect: () => connect(),
    pushSnapshot: () => pushSessionSnapshot("manual"),
    destroy() {
      stopped = true;
      handshakeReady = false;
      if (reconnectTimer !== null) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      if (snapshotTimer !== null) {
        clearTimeout(snapshotTimer);
        snapshotTimer = null;
      }
      if (heartbeatTimer !== null) {
        clearInterval(heartbeatTimer);
        heartbeatTimer = null;
      }
      if (unsubEvents) {
        try { unsubEvents(); } catch {}
        unsubEvents = null;
      }
      window.removeEventListener("message", onWindowMessage, true);
      if (activePort) {
        try { activePort.close(); } catch {}
        activePort = null;
      }
    },
  };

  connect();
})();
