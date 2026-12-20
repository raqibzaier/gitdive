import { useEffect, useState } from "react";
import { AnimatePresence, motion } from "framer-motion";
import { UpdaterView } from "./UpdaterView";

export type AgentStatus = "idle" | "ready" | "waiting" | "active" | "thinking" | "error";
export type AgentProvider = "gitdive" | "gemini" | "claude" | "openai";

export interface AgentState {
  status: AgentStatus;
  provider: AgentProvider;
  agentName: string;
  version: string;
  thinkingLevel: string;
  isAssistant?: boolean;
  moving?: boolean;
  mouseLocked?: boolean;
  lockWarningAt?: number;
  waitingSince?: number;
}

const DEFAULT_STATE: AgentState = {
  status: "idle",
  provider: "gemini",
  agentName: "",
  version: "",
  thinkingLevel: "",
  isAssistant: false,
  mouseLocked: false,
  lockWarningAt: 0,
  waitingSince: 0,
};

const PROVIDER_LOGO: Record<AgentProvider, string> = {
  gitdive: "/GitDive.svg",
  gemini: "/Google_Gemini.svg",
  claude: "/Claude_AI.svg",
  openai: "/ChatGPT.svg",
};

const STATUS_DOT: Record<Exclude<AgentStatus, "idle">, { color: string; glow: string; label: string }> = {
  ready: {
    color: "bg-amber-400",
    glow: "shadow-[0_0_10px_rgba(251,191,36,0.85)]",
    label: "Thinking",
  },
  waiting: {
    color: "bg-amber-400",
    glow: "shadow-[0_0_10px_rgba(251,191,36,0.85)]",
    label: "Thinking",
  },
  active: {
    color: "bg-emerald-400",
    glow: "shadow-[0_0_10px_rgba(52,211,153,0.85)]",
    label: "Working",
  },
  thinking: {
    color: "bg-amber-400",
    glow: "shadow-[0_0_10px_rgba(251,191,36,0.85)]",
    label: "Thinking",
  },
  error: {
    color: "bg-rose-500",
    glow: "shadow-[0_0_10px_rgba(244,63,94,0.85)]",
    label: "Error",
  },
};

export default function App() {
  const view = new URLSearchParams(window.location.search).get("view");
  if (view === "updater") {
    return <UpdaterView />;
  }

  const [agent, setAgent] = useState<AgentState>(DEFAULT_STATE);
  const [waitingSecs, setWaitingSecs] = useState<number>(0);
  const [showLockWarning, setShowLockWarning] = useState<boolean>(false);
  const isBorderView =
    typeof window !== "undefined" &&
    new URLSearchParams(window.location.search).get("view") === "border";

  // Connect to local GitDive bridge (WebSocket) with automatic reconnect
  useEffect(() => {
    let ws: WebSocket | null = null;
    let reconnectTimer: number | null = null;
    let disposed = false;

    const scheduleReconnect = () => {
      if (disposed || reconnectTimer !== null) return;
      reconnectTimer = window.setTimeout(() => {
        reconnectTimer = null;
        connect();
      }, 1000);
    };

    const connect = () => {
      if (disposed) return;
      try {
        const socket = new WebSocket("ws://127.0.0.1:8787");
        ws = socket;
        socket.onmessage = (event) => {
          if (disposed) return;
          try {
            const next = JSON.parse(event.data) as Partial<AgentState>;
            setAgent((prev) => ({ ...prev, ...next }));
          } catch {
            // Ignore malformed payloads
          }
        };
        socket.onerror = () => {
          socket.close();
          scheduleReconnect();
        };
        socket.onclose = () => {
          if (ws === socket) {
            ws = null;
          }
          scheduleReconnect();
        };
      } catch {
        scheduleReconnect();
      }
    };

    connect();

    return () => {
      disposed = true;
      if (reconnectTimer !== null) {
        window.clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      ws?.close();
      ws = null;
    };
  }, []);

  const visible = agent.status !== "idle";
  const dot = agent.status !== "idle" ? STATUS_DOT[agent.status] : null;

  useEffect(() => {
    if ((agent.status !== "waiting" && agent.status !== "ready") || !agent.waitingSince) {
      setWaitingSecs(0);
      return;
    }
    const update = () => {
      setWaitingSecs(Math.max(0, Math.floor((Date.now() - agent.waitingSince!) / 1000)));
    };
    update();
    const id = window.setInterval(update, 1000);
    return () => window.clearInterval(id);
  }, [agent.status, agent.waitingSince]);

  useEffect(() => {
    if (!agent.lockWarningAt) return;
    setShowLockWarning(true);
    const id = window.setTimeout(() => setShowLockWarning(false), 2500);
    return () => window.clearTimeout(id);
  }, [agent.lockWarningAt]);

  if (isBorderView) {
    const borderActive = agent.status !== "idle";
    return (
      <div className="fixed inset-0 pointer-events-none">
        <AnimatePresence>
          {borderActive && (
            <motion.div
              key="gitdive-border"
              initial={{ opacity: 0 }}
              animate={{ opacity: 1 }}
              exit={{ opacity: 0 }}
              transition={{ duration: 0.18 }}
              className="fixed inset-0 pointer-events-none border-[3px] border-sky-400/80 shadow-[inset_0_0_28px_rgba(56,189,248,0.55),0_0_28px_rgba(56,189,248,0.45)]"
            />
          )}
        </AnimatePresence>
        <AnimatePresence>
          {borderActive && showLockWarning && (
            <motion.div
              key="gitdive-lock-warning"
              initial={{ opacity: 0, y: -12 }}
              animate={{ opacity: 1, y: 0 }}
              exit={{ opacity: 0, y: -12 }}
              transition={{ duration: 0.16 }}
              className="fixed top-20 left-1/2 -translate-x-1/2 px-4 py-2 rounded-full bg-zinc-950/95 border border-sky-400/50 shadow-[0_8px_30px_rgba(0,0,0,0.65)] text-xs font-medium text-sky-100 whitespace-nowrap"
            >
              Agent is controlling the mouse — input locked; Double-Esc to emergency stop
            </motion.div>
          )}
        </AnimatePresence>
      </div>
    );
  }

  const isGenericName =
    !agent.agentName || agent.agentName === "GitDive" || agent.agentName === "MCP Agent";

  return (
    <div className="w-full flex justify-center pt-0 pointer-events-none">
      <AnimatePresence>
        {visible && dot && (
          <motion.div
            key="gitdive-notch"
            initial={{ opacity: 0, y: -36, scale: 0.92 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: -36, scale: 0.92 }}
            transition={{ type: "spring", stiffness: 420, damping: 32 }}
            className="relative flex items-start"
          >
            {/* Left inverted corner ear */}
            <svg width="16" height="16" viewBox="0 0 16 16" className="shrink-0 -mr-[1px]">
              <path d="M0 0 H16 V16 C16 7.163 8.837 0 0 0 Z" fill="#09090b" />
            </svg>

            {/* Main attached notch body */}
            <div className="min-w-[180px] justify-center flex items-center gap-2.5 px-4 pt-1.5 pb-2 rounded-b-2xl bg-zinc-950 border-x border-b border-white/10 shadow-[0_8px_30px_rgba(0,0,0,0.65)] text-white whitespace-nowrap">
              {/* Agent Logo, Model/Version & Live Status */}
              <img
                src={PROVIDER_LOGO[agent.provider] ?? PROVIDER_LOGO.gemini}
                alt={agent.provider}
                className="w-3.5 h-3.5 shrink-0"
              />
              {!isGenericName && (
                <span className="text-xs font-semibold tracking-wide text-white">
                  {agent.agentName}
                </span>
              )}
              <span className="text-xs text-neutral-400 font-normal w-14 text-center">
                {dot.label}
              </span>
            </div>

            {/* Right inverted corner ear */}
            <svg width="16" height="16" viewBox="0 0 16 16" className="shrink-0 -ml-[1px]">
              <path d="M16 0 H0 V16 C0 7.163 7.163 0 16 0 Z" fill="#09090b" />
            </svg>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}
