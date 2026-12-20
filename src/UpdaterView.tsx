import { useEffect, useState } from "react";
import { Download, Sparkles, X } from "lucide-react";

interface UpdateInfo {
  currentVersion: string;
  latestVersion: string;
  releaseNotes: string;
  downloadUrl: string;
  assetName: string;
  htmlUrl: string;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: {
      invoke: <T = unknown>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
    };
  }
}

async function tauriInvoke<T = unknown>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!window.__TAURI_INTERNALS__?.invoke) {
    throw new Error("Tauri internals not available");
  }
  return window.__TAURI_INTERNALS__.invoke<T>(cmd, args);
}

export function UpdaterView() {
  const [update, setUpdate] = useState<UpdateInfo | null>(null);
  const [installing, setInstalling] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setInterval> | undefined;
    const fetchPending = () => {
      tauriInvoke<UpdateInfo | null>("get_pending_update")
        .then((info) => {
          if (active && info) {
            setUpdate(info);
            if (timer) {
              clearInterval(timer);
              timer = undefined;
            }
          }
        })
        .catch(() => {});
    };

    fetchPending();
    timer = setInterval(fetchPending, 1000);
    return () => {
      active = false;
      if (timer) clearInterval(timer);
    };
  }, []);

  const handleInstall = async () => {
    setInstalling(true);
    setError(null);
    try {
      await tauriInvoke("install_update");
    } catch (err) {
      setInstalling(false);
      setError(typeof err === "string" ? err : "Failed to download update");
    }
  };

  const handleDismiss = async (skipVersion?: string) => {
    try {
      await tauriInvoke("dismiss_update_window", {
        skipVersion: skipVersion ?? null,
      });
    } catch {
      // ignore
    }
  };

  if (!update) {
    return null;
  }

  return (
    <div className="w-screen h-screen flex items-center justify-center p-2 select-none bg-transparent">
      <div className="w-full h-full rounded-2xl bg-zinc-950/95 border border-white/15 shadow-[0_16px_48px_rgba(0,0,0,0.85)] text-white flex flex-col justify-between p-5 backdrop-blur-xl">
        <div>
          <div className="flex items-start justify-between gap-3">
            <div className="flex items-center gap-2.5">
              <div className="w-8 h-8 rounded-xl bg-sky-500/15 border border-sky-400/30 flex items-center justify-center text-sky-400">
                <Sparkles className="w-4 h-4" />
              </div>
              <div>
                <h2 className="text-sm font-semibold tracking-tight text-white">
                  GitDive Update Available
                </h2>
                <p className="text-xs text-zinc-400">
                  v{update.currentVersion} &rarr;{" "}
                  <span className="text-sky-400 font-medium">v{update.latestVersion}</span>
                </p>
              </div>
            </div>
            <button
              onClick={() => handleDismiss()}
              disabled={installing}
              className="p-1 rounded-lg text-zinc-400 hover:text-white hover:bg-white/10 transition-colors disabled:opacity-40"
              title="Close"
            >
              <X className="w-4 h-4" />
            </button>
          </div>

          <div className="mt-3 rounded-xl bg-white/[0.04] border border-white/10 p-3 max-h-24 overflow-y-auto text-xs text-zinc-300 leading-relaxed whitespace-pre-wrap">
            {update.releaseNotes?.trim() || "Bug fixes and performance improvements."}
          </div>

          {error && (
            <p className="mt-2 text-xs text-rose-400 truncate" title={error}>
              {error}
            </p>
          )}
        </div>

        <div className="flex items-center justify-between gap-2 pt-3">
          <button
            onClick={() => handleDismiss(update.latestVersion)}
            disabled={installing}
            className="px-3 py-1.5 rounded-lg text-xs text-zinc-400 hover:text-white hover:bg-white/5 transition-colors disabled:opacity-40"
          >
            Skip v{update.latestVersion}
          </button>

          <div className="flex items-center gap-2">
            <button
              onClick={() => handleDismiss()}
              disabled={installing}
              className="px-3 py-1.5 rounded-lg text-xs font-medium text-zinc-300 bg-white/5 hover:bg-white/10 border border-white/10 transition-colors disabled:opacity-40"
            >
              Later
            </button>
            <button
              onClick={handleInstall}
              disabled={installing}
              className="px-3.5 py-1.5 rounded-lg text-xs font-semibold text-zinc-950 bg-sky-400 hover:bg-sky-300 transition-colors flex items-center gap-1.5 disabled:opacity-60"
            >
              <Download className="w-3.5 h-3.5" />
              {installing ? "Downloading..." : "Update Now"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
