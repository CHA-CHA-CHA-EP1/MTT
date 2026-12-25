import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { recordingMic } from "./micState";
import { startRecording, stopRecording, VOICE_ONLY_WINDOW, type WindowInfo, type MicOptions } from "@/lib/tauri";
import { useWhisperStore } from "@/lib/whisperConfig";
import { useRecordingStore } from "./recordingStore";

interface RecordingState {
  jobId: string | null;
  elapsed: number;
  windowId: number | null;
}

export function useRecording(spaceId: string | undefined, onJobCreated: (jobId: string) => void) {
  const [state, setState] = useState<RecordingState>({ jobId: null, elapsed: 0, windowId: null });
  const whisperModel = useWhisperStore((s) => s.model);
  const setWindowId = useRecordingStore((s) => s.setWindowId);
  const intervalRef = useRef<ReturnType<typeof setInterval> | null>(null);
  // Ref tracks current jobId so stop() never reads a stale closure value.
  const jobIdRef = useRef<string | null>(null);

  useEffect(() => {
    jobIdRef.current = state.jobId;
  }, [state.jobId]);

  // Listen for recorder:stopped to clear recording state
  useEffect(() => {
    const unlisten = listen<{ id: string }>("recorder:stopped", (ev) => {
      setState(s => { if (s.jobId === ev.payload.id) { setWindowId(null); return { jobId: null, elapsed: 0, windowId: null }; } return s; });
    });
    const unlistenErr = listen<{ id: string; message: string }>("recorder:error", (ev) => {
      setState(s => { if (s.jobId === ev.payload.id) { setWindowId(null); return { jobId: null, elapsed: 0, windowId: null }; } return s; });
    });
    return () => {
      unlisten.then(fn => fn());
      unlistenErr.then(fn => fn());
    };
  }, []);

  // Elapsed timer
  useEffect(() => {
    if (state.jobId) {
      intervalRef.current = setInterval(() => {
        setState(s => ({ ...s, elapsed: s.elapsed + 1 }));
      }, 1000);
    } else {
      if (intervalRef.current) clearInterval(intervalRef.current);
    }
    return () => { if (intervalRef.current) clearInterval(intervalRef.current); };
  }, [state.jobId]);

  const start = async (window: WindowInfo, micOptions: MicOptions = { enabled: true, deviceUid: "" }) => {
    if (!spaceId) return;
    try {
      const voiceOnly = window.id === VOICE_ONLY_WINDOW.id;
      const jobId = await startRecording(
        spaceId, window.id,
        // Voice recordings have no window title, so make each name unique with the start time.
        voiceOnly ? `${window.title} · ${new Date().toLocaleString([], { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" })}` : window.title,
        whisperModel,
        voiceOnly ? true : micOptions.enabled, micOptions.deviceUid,
        voiceOnly ? "mic" : "window",
      );
      recordingMic.jobId = jobId;
      recordingMic.enabled = voiceOnly ? true : micOptions.enabled;
      recordingMic.uid = micOptions.deviceUid;
      setState({ jobId, elapsed: 0, windowId: window.id });
      setWindowId(window.id);
      onJobCreated(jobId);
    } catch (e) {
      console.error("start recording failed:", e);
    }
  };

  const stop = async () => {
    const id = jobIdRef.current;
    if (!id) return;
    await stopRecording(id).catch(console.error);
  };

  return {
    isRecording: state.jobId !== null,
    recordingJobId: state.jobId,
    recordingWindowId: state.windowId,
    elapsed: state.elapsed,
    start,
    stop,
  };
}
