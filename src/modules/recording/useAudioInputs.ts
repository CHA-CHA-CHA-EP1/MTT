import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { listAudioInputs, type AudioInput } from "@/lib/tauri";

/** Microphones as the native recorder sees them (stable CoreAudio UIDs, default first). */
export function useAudioInputs() {
  const [devices, setDevices] = useState<AudioInput[]>([]);

  const refresh = useCallback(() => { listAudioInputs().catch(() => {}); }, []);

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    listen<AudioInput[]>("recorder:audio_inputs", (ev) => {
      if (!cancelled) setDevices(ev.payload);
    }).then((fn) => {
      if (cancelled) fn(); else unlisten = fn;
    });
    refresh();
    return () => { cancelled = true; unlisten?.(); };
  }, [refresh]);

  return { devices, refresh };
}
