import { useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { convertFileSrc } from "@tauri-apps/api/core";
import { Monitor, Loader2, X, ArrowLeft, Mic } from "lucide-react";
import { cn } from "@/lib/utils";
import type { WindowInfo, MicOptions } from "@/lib/tauri";
import { listWindows, captureWindowScreenshot, VOICE_ONLY_WINDOW } from "@/lib/tauri";
import { useAudioInputs } from "./useAudioInputs";

interface Props {
  onSelect: (window: WindowInfo, micOptions: MicOptions) => void;
  onClose: () => void;
}

type Step = "pick" | "preview";
type Mode = "window" | "voice";

export function WindowPickerModal({ onSelect, onClose }: Props) {
  const [windows, setWindows] = useState<WindowInfo[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [selected, setSelected] = useState<number | null>(null);
  const [thumbs, setThumbs] = useState<Record<number, string>>({});

  const [mode, setMode] = useState<Mode>("window");
  const [step, setStep] = useState<Step>("pick");
  const [previewWindow, setPreviewWindow] = useState<WindowInfo | null>(null);
  const [previewSrc, setPreviewSrc] = useState<string | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const unlistenRef = useRef<(() => void) | null>(null);

  // Mic state
  const [micEnabled, setMicEnabled] = useState(false);
  // The recorder picks the mic by its stable CoreAudio UID; the browser only drives the preview meter.
  const { devices: micDevices } = useAudioInputs();
  const [micUid, setMicUid] = useState<string>("");
  const [browserMics, setBrowserMics] = useState<MediaDeviceInfo[]>([]);
  const [micLevel, setMicLevel] = useState(0);

  // Default to the system default input once the list arrives.
  useEffect(() => {
    if (micUid === "" && micDevices.length > 0) {
      setMicUid((micDevices.find(d => d.is_default) ?? micDevices[0]).uid);
    }
  }, [micDevices, micUid]);

  // Browser device list (labels need a getUserMedia grant) — only to map the chosen mic to a preview stream.
  useEffect(() => {
    navigator.mediaDevices
      .getUserMedia({ audio: true })
      .then((s) => { s.getTracks().forEach(t => t.stop()); return navigator.mediaDevices.enumerateDevices(); })
      .then((devices) => setBrowserMics(devices.filter((d) => d.kind === "audioinput")))
      .catch(() => { /* no preview meter without permission */ });
  }, []);

  const previewDeviceId = useMemo(() => {
    const name = micDevices.find(d => d.uid === micUid)?.name;
    return browserMics.find(d => d.label === name || d.label.endsWith(`(${name})`) )?.deviceId ?? "";
  }, [micDevices, micUid, browserMics]);

  // Level meter effect — runs when in preview step and mic is enabled
  useEffect(() => {
    const meterOn = (step === "preview" || mode === "voice") && (micEnabled || mode === "voice");
    if (!meterOn) {
      setMicLevel(0);
      return;
    }

    let animFrame: number;
    let stream: MediaStream | null = null;
    let ctx: AudioContext | null = null;

    const setup = async () => {
      try {
        const constraints: MediaStreamConstraints = {
          audio: previewDeviceId ? { deviceId: { exact: previewDeviceId } } : true,
        };
        stream = await navigator.mediaDevices.getUserMedia(constraints);
        ctx = new AudioContext();
        const source = ctx.createMediaStreamSource(stream);
        const analyser = ctx.createAnalyser();
        analyser.fftSize = 256;
        source.connect(analyser);
        const data = new Uint8Array(analyser.frequencyBinCount);

        const tick = () => {
          analyser.getByteFrequencyData(data);
          const avg = data.reduce((a, b) => a + b, 0) / data.length;
          setMicLevel(avg / 255);
          animFrame = requestAnimationFrame(tick);
        };
        animFrame = requestAnimationFrame(tick);
      } catch {
        // mic unavailable — ignore
      }
    };

    setup();

    return () => {
      cancelAnimationFrame(animFrame);
      stream?.getTracks().forEach((t) => t.stop());
      ctx?.close();
      setMicLevel(0);
    };
  }, [step, mode, micEnabled, previewDeviceId]);

  useEffect(() => {
    let unlistenFn: (() => void) | null = null;
    let cancelled = false;

    const init = async () => {
      unlistenFn = await listen<WindowInfo[]>("recorder:windows", (ev) => {
        if (!cancelled) {
          setWindows(ev.payload);
          setLoading(false);
        }
      });
      const unlistenErr = await listen<{ id: string; message: string }>("recorder:error", (ev) => {
        if (!cancelled && ev.payload.id === "") {
          setError(ev.payload.message);
          setLoading(false);
        }
      });
      const unlistenThumb = await listen<{ id: number; path: string }>("recorder:thumbnail", (ev) => {
        if (!cancelled) {
          setThumbs((t) => ({ ...t, [ev.payload.id]: `${convertFileSrc(ev.payload.path)}?t=${Date.now()}` }));
        }
      });
      const originalUnlisten = unlistenFn;
      unlistenFn = () => { originalUnlisten(); unlistenErr(); unlistenThumb(); };
      try {
        await listWindows();
      } catch (e) {
        if (!cancelled) {
          setError(String(e));
          setLoading(false);
        }
      }
    };

    init();

    return () => {
      cancelled = true;
      unlistenFn?.();
      unlistenRef.current?.();
    };
  }, []);

  const handlePreview = async (id: number | null = selected) => {
    const win = windows.find(w => w.id === id);
    if (!win) return;

    setPreviewLoading(true);
    setPreviewWindow(win);
    setPreviewSrc(null);

    // Clean up any previous screenshot listener
    unlistenRef.current?.();

    const unlisten = await listen<{ path: string }>("recorder:screenshot", (ev) => {
      setPreviewSrc(convertFileSrc(ev.payload.path));
      setPreviewLoading(false);
      setStep("preview");
      unlistenRef.current?.();
      unlistenRef.current = null;
    });
    unlistenRef.current = unlisten;

    try {
      await captureWindowScreenshot(win.id);
    } catch (e) {
      unlisten();
      unlistenRef.current = null;
      setPreviewLoading(false);
      console.error("screenshot failed:", e);
    }
  };

  const micPanel = (forced: boolean) => {
    const micOn = forced || micEnabled;
    return (
              <div className="mt-3 rounded-lg border bg-muted/30 p-3 space-y-2">
                <div className="flex items-center justify-between">
                  <div className="flex items-center gap-1.5">
                    <Mic className="h-3.5 w-3.5 text-muted-foreground" />
                    <span className="text-xs font-medium">Microphone</span>
                  </div>
                  {/* Toggle */}
                  {!forced && <button
                    onClick={() => setMicEnabled(v => !v)}
                    className={cn(
                      "relative inline-flex h-5 w-9 items-center rounded-full transition-colors",
                      micOn ? "bg-primary" : "bg-muted"
                    )}
                  >
                    <span className={cn(
                      "inline-block h-3.5 w-3.5 translate-x-0.5 rounded-full bg-white shadow transition-transform",
                      micOn && "translate-x-4"
                    )} />
                  </button>}
                </div>

                {micOn && (
                  <>
                    {/* Device selector */}
                    {micDevices.length > 1 && (
                      <select
                        value={micUid}
                        onChange={e => setMicUid(e.target.value)}
                        className="w-full rounded border bg-background px-2 py-1 text-xs text-foreground"
                      >
                        {micDevices.map(d => (
                          <option key={d.uid} value={d.uid}>{d.name}{d.is_default ? " (default)" : ""}</option>
                        ))}
                      </select>
                    )}

                    {/* Level meter — 20 bars */}
                    <div className="flex items-end gap-0.5 h-5">
                      {Array.from({ length: 20 }, (_, i) => (
                        <div
                          key={i}
                          className={cn(
                            "flex-1 rounded-sm transition-all duration-75",
                            micLevel * 20 > i ? "bg-green-500" : "bg-muted"
                          )}
                          style={{ height: `${Math.max(20, Math.min(100, 20 + (i < micLevel * 20 ? (i / 20) * 80 : 0)))}%` }}
                        />
                      ))}
                    </div>
                  </>
                )}
              </div>
    );
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50">
      <div className="w-[min(860px,92vw)] rounded-xl border bg-card shadow-xl">
        <div className="flex items-center justify-between border-b px-4 py-3">
          <div className="flex items-center gap-2">
            {step === "preview" && (
              <button
                onClick={() => { setStep("pick"); setPreviewSrc(null); }}
                className="rounded p-1 text-muted-foreground hover:text-foreground"
              >
                <ArrowLeft className="h-4 w-4" />
              </button>
            )}
            <Monitor className="h-4 w-4 text-muted-foreground" />
            <span className="text-sm font-medium">
              {step === "preview" ? "Preview" : mode === "voice" ? "Record Voice" : "Select Window to Record"}
            </span>
          </div>
          <button onClick={onClose} className="rounded p-1 text-muted-foreground hover:text-foreground">
            <X className="h-4 w-4" />
          </button>
        </div>

        {step === "pick" && (
          <div className="flex gap-1 border-b px-3 pt-2">
            {([["window", "Window", Monitor], ["voice", "Voice only", Mic]] as const).map(([m, label, Icon]) => (
              <button
                key={m}
                onClick={() => setMode(m)}
                className={cn(
                  "flex items-center gap-1.5 rounded-t-md border-b-2 px-3 py-1.5 text-xs font-medium",
                  mode === m ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground"
                )}
              >
                <Icon className="h-3.5 w-3.5" />
                {label}
              </button>
            ))}
          </div>
        )}

        {step === "pick" && mode === "voice" ? (
          <>
            <div className="p-4">
              <p className="text-xs text-muted-foreground">
                Records your microphone only, with no screen capture. Good for in-person meetings and
                voice notes. Speak close to the microphone for the best transcript.
              </p>
              {micPanel(true)}
            </div>
            <div className="flex items-center justify-end gap-2 border-t px-4 py-3">
              <button
                onClick={onClose}
                className="rounded-lg border px-3 py-1.5 text-xs text-muted-foreground hover:bg-accent"
              >
                Cancel
              </button>
              <button
                onClick={() => {
                  onSelect(VOICE_ONLY_WINDOW, { enabled: true, deviceUid: micUid });
                }}
                className="flex items-center gap-1.5 rounded-lg bg-red-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-red-700"
              >
                <span className="relative flex h-2 w-2">
                  <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-red-300 opacity-75" />
                  <span className="relative inline-flex h-2 w-2 rounded-full bg-white" />
                </span>
                Start Recording
              </button>
            </div>
          </>
        ) : step === "pick" ? (
          <>
            <div className="max-h-[60vh] overflow-y-auto p-2">
              {loading ? (
                <div className="flex h-32 items-center justify-center">
                  <Loader2 className="h-5 w-5 animate-spin text-muted-foreground" />
                </div>
              ) : error ? (
                <div className="p-4 text-center text-sm text-destructive">
                  <p>{error}</p>
                  <p className="mt-1 text-xs text-muted-foreground">
                    Make sure Screen Recording permission is granted in System Settings → Privacy & Security.
                  </p>
                </div>
              ) : windows.length === 0 ? (
                <div className="p-4 text-center text-sm text-muted-foreground">
                  No windows found. Make sure Screen Recording permission is granted.
                </div>
              ) : (
                <ul className="grid grid-cols-2 gap-3 p-1 sm:grid-cols-3">
                  {windows.map((w) => (
                    <li key={w.id}>
                      <button
                        className={cn(
                          "group w-full overflow-hidden rounded-lg border bg-card text-left transition-all hover:border-foreground/40 hover:shadow-sm",
                          selected === w.id && "border-primary ring-2 ring-primary"
                        )}
                        onClick={() => setSelected(w.id)}
                        onDoubleClick={() => { setSelected(w.id); handlePreview(w.id); }}
                      >
                        <div className="flex aspect-video items-center justify-center overflow-hidden bg-muted">
                          {thumbs[w.id] ? (
                            <img src={thumbs[w.id]} alt="" className="h-full w-full object-cover object-top" draggable={false} />
                          ) : (
                            <Monitor className="h-6 w-6 text-muted-foreground/30" />
                          )}
                        </div>
                        <div className="px-2.5 py-2">
                          <p className="truncate text-xs font-medium leading-tight" title={w.title}>{w.title}</p>
                          <p className="truncate text-[11px] text-muted-foreground">{w.app}</p>
                        </div>
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </div>

            <div className="flex items-center justify-end gap-2 border-t px-4 py-3">
              <button
                onClick={onClose}
                className="rounded-lg border px-3 py-1.5 text-xs text-muted-foreground hover:bg-accent"
              >
                Cancel
              </button>
              <button
                onClick={() => handlePreview()}
                disabled={selected === null || previewLoading}
                className="flex items-center gap-1.5 rounded-lg bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-40 hover:opacity-90"
              >
                {previewLoading && <Loader2 className="h-3 w-3 animate-spin" />}
                Preview
              </button>
            </div>
          </>
        ) : (
          <>
            <div className="p-4">
              <div className="overflow-hidden rounded-lg border bg-muted">
                {previewSrc ? (
                  <img src={previewSrc} alt="Window preview" className="w-full object-contain" />
                ) : (
                  <div className="flex h-48 items-center justify-center">
                    <Loader2 className="h-5 w-5 animate-spin text-muted-foreground" />
                  </div>
                )}
              </div>
              {previewWindow && (
                <div className="mt-3">
                  <p className="text-sm font-medium">{previewWindow.title}</p>
                  <p className="text-xs text-muted-foreground">{previewWindow.app}</p>
                </div>
              )}

              {micPanel(false)}
            </div>

            <div className="flex items-center justify-end gap-2 border-t px-4 py-3">
              <button
                onClick={() => { setStep("pick"); setPreviewSrc(null); }}
                className="rounded-lg border px-3 py-1.5 text-xs text-muted-foreground hover:bg-accent"
              >
                Back
              </button>
              <button
                onClick={() => {
                  if (!previewWindow) return;
                  onSelect(previewWindow, {
                    enabled: micEnabled,
                    deviceUid: micUid,
                  });
                }}
                className="flex items-center gap-1.5 rounded-lg bg-red-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-red-700"
              >
                <span className="relative flex h-2 w-2">
                  <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-red-300 opacity-75" />
                  <span className="relative inline-flex h-2 w-2 rounded-full bg-white" />
                </span>
                Start Recording
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
