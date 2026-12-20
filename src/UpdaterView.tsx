import { useEffect, useState } from "react";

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
    <div
      className="w-screen h-screen flex flex-col justify-between bg-[#F9F9F9] dark:bg-[#202020] text-[#1A1A1A] dark:text-[#F3F3F3] select-none"
      style={{ fontFamily: "'Segoe UI Variable', 'Segoe UI', system-ui, sans-serif" }}
    >
      <div className="p-5 flex-1 flex flex-col gap-3 overflow-hidden">
        <div className="flex items-center gap-3">
          <img
            src="/GitDive.svg"
            alt="GitDive"
            className="w-[38px] h-[38px] rounded-md shrink-0 dark:invert"
          />
          <div className="min-w-0">
            <h1 className="text-[14px] font-semibold leading-[1.3]">
              Update available: v{update.latestVersion}
            </h1>
            <p className="text-[12px] text-[#5C5C5C] dark:text-[#A6A6A6] leading-[1.3] mt-0.5">
              Installed version: v{update.currentVersion}
            </p>
          </div>
        </div>

        {update.releaseNotes?.trim() ? (
          <div className="flex-1 min-h-0 overflow-y-auto rounded-[4px] bg-white dark:bg-[#2B2B2B] border border-[#E5E5E5] dark:border-[#3A3A3A] px-3 py-2 text-[12px] text-[#3B3B3B] dark:text-[#D4D4D4] whitespace-pre-wrap leading-relaxed">
            {update.releaseNotes}
          </div>
        ) : (
          <p className="text-[12.5px] text-[#5C5C5C] dark:text-[#A6A6A6]">
            A new version of GitDive is ready to download and install.
          </p>
        )}

        {error && (
          <p className="text-[12px] text-[#C42B1C] dark:text-[#FF99A4] truncate" title={error}>
            {error}
          </p>
        )}
      </div>

      <div className="px-5 py-3 bg-[#F3F3F3] dark:bg-[#282828] border-t border-[#E5E5E5] dark:border-[#333333] flex items-center justify-between gap-2">
        <button
          type="button"
          disabled={installing}
          onClick={() => handleDismiss(update.latestVersion)}
          className="text-[12px] text-[#5C5C5C] dark:text-[#A6A6A6] hover:text-[#1A1A1A] dark:hover:text-white disabled:opacity-50 cursor-pointer"
        >
          Skip this version
        </button>

        <div className="flex items-center gap-2">
          <button
            type="button"
            disabled={installing}
            onClick={() => handleDismiss()}
            className="h-[30px] px-4 rounded-[4px] text-[12.5px] font-medium bg-white dark:bg-[#323232] border border-[#D1D1D1] dark:border-[#454545] hover:bg-[#F5F5F5] dark:hover:bg-[#3B3B3B] disabled:opacity-50 cursor-pointer"
          >
            Later
          </button>
          <button
            type="button"
            disabled={installing}
            onClick={handleInstall}
            className="h-[30px] px-4 rounded-[4px] text-[12.5px] font-medium bg-[#0067C0] hover:bg-[#005A9E] active:bg-[#004C87] text-white disabled:opacity-60 cursor-pointer"
          >
            {installing ? "Downloading..." : "Update"}
          </button>
        </div>
      </div>
    </div>
  );
}
