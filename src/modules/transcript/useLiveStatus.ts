import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { getLiveStatus, type LiveStatus } from "@/lib/tauri";

/**
 * Live-transcription state of a job, owned by the backend. Reads the current state when
 * the page mounts (so reopening a page mid-recording shows the truth) and then follows
 * `live:status` events. Returns null until the first read completes.
 */
export function useLiveStatus(jobId: string | undefined): LiveStatus | null {
  const [status, setStatus] = useState<LiveStatus | null>(null);

  useEffect(() => {
    setStatus(null);
    if (!jobId) return;
    let cancelled = false;

    // Subscribe first, then read, so no update falls between the two.
    const unlisten = listen<LiveStatus>("live:status", (ev) => {
      if (!cancelled && ev.payload.job_id === jobId) setStatus(ev.payload);
    });
    getLiveStatus(jobId)
      .then((s) => { if (!cancelled) setStatus((prev) => prev ?? s); })
      .catch((e) => console.error("get_live_status failed:", e));

    return () => {
      cancelled = true;
      unlisten.then((fn) => fn());
    };
  }, [jobId]);

  return status;
}
