import React, { useCallback, useEffect, useRef, useState } from 'react';
import { ArrowDownCircle, CheckCircle2, Loader2, RefreshCw, AlertTriangle } from 'lucide-react';
import { api, type UpdateStatus } from '@/lib/api';

/**
 * RatKnight fork: "Check for updates" button.
 *
 * Updates are built by the opcode-update systemd service from the fork's
 * `rat` branch. This button asks Rust for the status, can start that service
 * early, and offers a restart once a newer build is installed.
 */
const short = (sha: string | null) => (sha ? sha.slice(0, 7) : 'unknown');

export const UpdateButton: React.FC = () => {
  const [open, setOpen] = useState(false);
  const [status, setStatus] = useState<UpdateStatus | null>(null);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const ref = useRef<HTMLDivElement>(null);

  const refresh = useCallback(async (fetch: boolean) => {
    if (fetch) setChecking(true);
    try {
      setStatus(await api.getUpdateStatus(fetch));
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      if (fetch) setChecking(false);
    }
  }, []);

  // Quick local status on start (no network), so the badge can show.
  useEffect(() => {
    refresh(false);
  }, [refresh]);

  // While a build runs, poll the local status until it finishes.
  useEffect(() => {
    if (!status?.updating) return;
    const t = setInterval(() => refresh(false), 5000);
    return () => clearInterval(t);
  }, [status?.updating, refresh]);

  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener('mousedown', onDown);
    return () => document.removeEventListener('mousedown', onDown);
  }, []);

  const toggle = () => {
    const next = !open;
    setOpen(next);
    if (next) refresh(true);
  };

  const install = async () => {
    try {
      await api.startUpdate();
      setStatus((s) => (s ? { ...s, updating: true, last_run_failed: false } : s));
    } catch (e) {
      setError(`Couldn't start the update: ${e}`);
    }
  };

  const updateAvailable =
    !!status?.latest && !!status.installed && status.latest !== status.installed;
  const restartNeeded =
    !!status?.running && !!status.installed && status.running !== status.installed;

  let icon = <RefreshCw size={14} />;
  let label = 'Updates';
  if (status?.updating) {
    icon = <Loader2 size={14} className="animate-spin" />;
    label = 'Updating…';
  } else if (status?.last_run_failed) {
    icon = <AlertTriangle size={14} className="text-amber-500" />;
    label = 'Update failed';
  } else if (restartNeeded) {
    icon = <ArrowDownCircle size={14} className="text-green-500" />;
    label = 'Restart to update';
  } else if (updateAvailable) {
    icon = <ArrowDownCircle size={14} className="text-blue-500" />;
    label = 'Update available';
  }

  return (
    <div className="relative" ref={ref}>
      <button
        onClick={toggle}
        className="flex items-center gap-1.5 px-2 py-1.5 rounded-md text-xs hover:bg-accent hover:text-accent-foreground transition-colors"
        title="Check for updates"
      >
        {icon}
        <span>{label}</span>
      </button>

      {open && (
        <div className="absolute left-0 mt-2 w-80 bg-popover border border-border rounded-lg shadow-lg z-[250] p-3 text-sm space-y-2">
          <div className="flex items-center justify-between">
            <span className="font-medium">opcode updates</span>
            <button
              onClick={() => refresh(true)}
              disabled={checking || status?.updating}
              className="p-1 rounded hover:bg-accent disabled:opacity-50"
              title="Check again"
            >
              <RefreshCw size={13} className={checking ? 'animate-spin' : ''} />
            </button>
          </div>

          <div className="text-xs text-muted-foreground space-y-0.5">
            <div>Running: {short(status?.running ?? null)}</div>
            <div>Installed: {short(status?.installed ?? null)}</div>
            <div>Newest on your fork: {short(status?.latest ?? null)}</div>
          </div>

          {checking && <div className="text-xs">Checking GitHub…</div>}
          {status?.fetch_error && (
            <div className="text-xs text-amber-500">{status.fetch_error}</div>
          )}
          {error && <div className="text-xs text-red-500">{error}</div>}

          {status?.updating ? (
            <div className="text-xs">
              Building and testing the new version. This takes a few minutes; you'll get a
              notification when it's installed.
            </div>
          ) : status?.last_run_failed ? (
            <div className="space-y-2">
              <div className="text-xs">
                The last update didn't install (the current version still works). Details:{' '}
                <span className="font-mono break-all">{status.log_path}</span>
              </div>
              <button
                onClick={install}
                className="w-full px-3 py-1.5 rounded-md bg-primary text-primary-foreground text-xs hover:opacity-90"
              >
                Try again
              </button>
            </div>
          ) : updateAvailable ? (
            <div className="space-y-2">
              {status!.changes.length > 0 && (
                <ul className="text-xs font-mono max-h-40 overflow-y-auto space-y-0.5">
                  {status!.changes.map((c) => (
                    <li key={c} className="truncate" title={c}>
                      {c}
                    </li>
                  ))}
                </ul>
              )}
              <button
                onClick={install}
                className="w-full px-3 py-1.5 rounded-md bg-primary text-primary-foreground text-xs hover:opacity-90"
              >
                Install update
              </button>
            </div>
          ) : restartNeeded ? (
            <div className="space-y-2">
              <div className="text-xs">A newer version is installed. Restart opcode to use it (running chats will stop; you can resume them after).</div>
              <button
                onClick={() => api.restartApp()}
                className="w-full px-3 py-1.5 rounded-md bg-primary text-primary-foreground text-xs hover:opacity-90"
              >
                Restart now
              </button>
            </div>
          ) : (
            status &&
            !checking && (
              <div className="flex items-center gap-1.5 text-xs text-green-500">
                <CheckCircle2 size={13} /> Up to date
              </div>
            )
          )}
        </div>
      )}
    </div>
  );
};
