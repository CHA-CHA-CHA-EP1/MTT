import { memo, forwardRef, useCallback, useEffect, useRef, useState, useMemo } from "react";
import { useNavigate, useParams } from "react-router-dom";
import { ArrowLeft, Loader2, PanelRightClose, PanelRightOpen, Captions, CaptionsOff, Pencil, ScrollText, Copy, Check, Sparkles, Wand2, MessageSquare, Search, X, Square, AlertCircle, RefreshCw, Mic, MicOff, Monitor, Play, NotebookPen, FolderOpen, Share } from "lucide-react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useRecordingStore } from "@/modules/recording/recordingStore";
import { useTranscriptStore } from "./transcriptStore";
import { useWorkerEvents } from "@/common/hooks/useWorkerEvents";
import { ThemeToggle } from "@/common/components/ThemeToggle";
import { Player } from "./Player";
import { DVRPlayer, DVRChunk } from "./DVRPlayer";
import { cn, formatDuration } from "@/lib/utils";
import { recordingMic } from "@/modules/recording/micState";
import { useAudioInputs } from "@/modules/recording/useAudioInputs";
import { getJob, getAiConfig, updateSegment, searchSegmentsInJob, stopRecording, cancelJob, retranscribeJob, speakerText, setLiveEnabled, toggleMic, setMicDevice, captureWindowScreenshot, getPlaybackSource, playbackUrl, openInDefaultPlayer, revealInFinder, micExportInfo, exportMixed, MicExportInfo, Segment } from "@/lib/tauri";
import { ensureWorkerReady } from "@/lib/workerInit";
import { useLiveStatus } from "./useLiveStatus";
import { useWhisperStore } from "@/lib/whisperConfig";
import { SummaryPanel } from "@/modules/summary/SummaryPanel";
import { CorrectionPanel } from "@/modules/correction/CorrectionPanel";
import { ChatPanel } from "@/modules/chat/ChatPanel";
import { NotesPanel } from "@/modules/notes/NotesPanel";
import { ZoomableContainer } from "@/common/components/ZoomableContainer";
import { useVimModeState } from "@/lib/vimModeState";

const MIN_PCT = 20;
const MAX_PCT = 80;
const CC_SIZES = [
  { label: "S", cls: "text-xs" },
  { label: "M", cls: "text-sm" },
  { label: "L", cls: "text-base" },
] as const;

// --- SegmentItem ---

interface SegmentItemProps {
  seg: Segment;
  isActive: boolean;
  isEditing: boolean;
  editText: string;
  saveError: string | null;
  isLiveRecording: boolean;
  /** Some line in this transcript has a speaker: keep the text column aligned for the rest. */
  hasSpeakers: boolean;
  onSeek: (time: number) => void;
  onStartEdit: (seg: Segment) => void;
  onSaveEdit: (id: number) => void;
  onCancelEdit: () => void;
  onEditTextChange: (text: string) => void;
}

const SegmentItem = memo(
  forwardRef<HTMLLIElement, SegmentItemProps>(
    ({ seg, isActive, isEditing, editText, saveError, isLiveRecording, hasSpeakers, onSeek, onStartEdit, onSaveEdit, onCancelEdit, onEditTextChange }, ref) => {
      const displayText = seg.corrected_text ?? seg.text;
      return (
        <li
          ref={ref}
          className={cn(
            "group flex gap-3 rounded-lg px-3 py-2 transition-colors",
            isEditing ? "bg-accent" : isActive ? "bg-primary/10" : "hover:bg-accent",
            seg.suspect && !seg.corrected_text && "opacity-50"
          )}
        >
          <span
            className="mt-0.5 shrink-0 cursor-pointer text-xs tabular-nums text-muted-foreground"
            onClick={() => onSeek(seg.start)}
          >
            {formatDuration(seg.start)}
          </span>
          {hasSpeakers && (
            <span className="mt-0.5 w-24 shrink-0">
              {speakerText(seg.speaker) && (
                <span
                  className={cn(
                    "block h-fit truncate rounded px-1.5 text-center text-[10px] font-medium leading-5 tracking-wide",
                    seg.speaker === "me" ? "bg-primary/15 uppercase text-primary" : "bg-muted text-muted-foreground",
                    seg.speaker?.includes("+") && "ring-1 ring-inset ring-border"
                  )}
                  title={seg.speaker?.includes("+") ? "More than one person spoke in this line" : undefined}
                >
                  {speakerText(seg.speaker)}
                </span>
              )}
            </span>
          )}

          {isEditing ? (
            <div className="flex flex-1 flex-col gap-1.5">
              <textarea
                autoFocus
                value={editText}
                onChange={(e) => {
                  onEditTextChange(e.target.value);
                  e.target.style.height = "auto";
                  e.target.style.height = e.target.scrollHeight + "px";
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); onSaveEdit(seg.id); }
                  if (e.key === "Escape") onCancelEdit();
                }}
                ref={(el) => { if (el) { el.style.height = "auto"; el.style.height = el.scrollHeight + "px"; } }}
                rows={1}
                className="w-full resize-none overflow-hidden rounded border bg-background px-2 py-1 text-sm leading-relaxed outline-none focus:ring-1 focus:ring-foreground/30"
              />
              {saveError && (
                <p className="text-xs text-destructive">{saveError}</p>
              )}
              <div className="flex gap-1.5">
                <button
                  onClick={() => onSaveEdit(seg.id)}
                  className="rounded px-2 py-0.5 text-xs font-medium bg-foreground text-background hover:opacity-80"
                >
                  Save
                </button>
                <button
                  onClick={onCancelEdit}
                  className="rounded px-2 py-0.5 text-xs text-muted-foreground hover:text-foreground"
                >
                  Cancel
                </button>
              </div>
            </div>
          ) : (
            <div className="flex flex-1 items-start justify-between gap-2">
              <p
                className="cursor-pointer text-sm leading-relaxed"
                onClick={() => onSeek(seg.start)}
              >
                {displayText}
              </p>
              {!isLiveRecording && (
                <button
                  onClick={() => onStartEdit(seg)}
                  className="mt-0.5 shrink-0 rounded p-1 text-muted-foreground opacity-0 transition-opacity group-hover:opacity-100 hover:text-foreground"
                >
                  <Pencil className="h-3 w-3" />
                </button>
              )}
            </div>
          )}
        </li>
      );
    }
  ),
  (prev, next) =>
    prev.seg.id === next.seg.id &&
    prev.seg.text === next.seg.text &&
    prev.seg.corrected_text === next.seg.corrected_text &&
    prev.seg.suspect === next.seg.suspect &&
    prev.seg.speaker === next.seg.speaker &&
    prev.isActive === next.isActive &&
    prev.hasSpeakers === next.hasSpeakers &&
    prev.isEditing === next.isEditing &&
    prev.editText === next.editText &&
    prev.saveError === next.saveError &&
    prev.isLiveRecording === next.isLiveRecording
);

// --- TranscriptPage ---

interface TranscriptPageProps {
  jobId?: string;
  panelOpen?: boolean;
  onPanelOpenChange?: (open: boolean) => void;
  initialSeek?: number;
}

export function TranscriptPage({ jobId: jobIdProp, panelOpen: panelOpenProp, onPanelOpenChange, initialSeek }: TranscriptPageProps = {}) {
  const { projectId, jobId: jobIdParam } = useParams<{ projectId: string; jobId: string }>();
  const jobId = jobIdProp ?? jobIdParam;
  const navigate = useNavigate();
  const isEmbedded = !!jobIdProp;
  const { segments, loading, activeIdx, load, reload, appendNewSegments, clearSegments, setCurrentTime } = useTranscriptStore();
  const { load: loadWhisperModel } = useWhisperStore();

  const activeRef = useRef<HTMLLIElement>(null);
  const seekRef = useRef<(time: number) => void>(() => {});
  const containerRef = useRef<HTMLDivElement>(null);
  const draggingRef = useRef(false);
  const ccMenuRef = useRef<HTMLDivElement>(null);

  const [videoSrc, setVideoSrc] = useState<string | null>(null);
  // Long recordings are played through an HLS copy (see media.rs); keep the original path for fallbacks.
  const [mediaPath, setMediaPath] = useState<string | null>(null);
  const [preparingMedia, setPreparingMedia] = useState(false);
  // Exporting a copy with the microphone mixed in (for sharing); only offered when there is mic audio.
  const [micInfo, setMicInfo] = useState<MicExportInfo | null>(null);
  const [isExporting, setIsExporting] = useState(false);
  const [exportError, setExportError] = useState<string | null>(null);
  const [noAudioNotice, setNoAudioNotice] = useState(false);
  const playbackKindRef = useRef<"file" | "hls">("file");
  const triedForceRef = useRef(false);
  const [title, setTitle] = useState("Transcript");
  const [isLiveRecording, setIsLiveRecording] = useState(false);
  const [micEnabled, setMicEnabled] = useState(false);
  const [micUid, setMicUid] = useState("");
  const { devices: micDevices, refresh: refreshMicDevices } = useAudioInputs();
  const [micLevel, setMicLevel] = useState(0);
  const [systemLevel, setSystemLevel] = useState(0);
  const [isStopping, setIsStopping] = useState(false);
  const [recordingElapsed, setRecordingElapsed] = useState(0);
  const elapsedIntervalRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const currentTimeRef = useRef<number>(0);
  const lastLevelRef = useRef(0);
  const [isRefining, setIsRefining] = useState(false);
  const [liveChunks, setLiveChunks] = useState<DVRChunk[]>([]);
  const [splitPct, setSplitPct] = useState(50);
  const [panelOpenLocal, setPanelOpenLocal] = useState(false);
  const panelOpen = panelOpenProp !== undefined ? panelOpenProp : panelOpenLocal;
  const setPanelOpen = useCallback((v: boolean | ((prev: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(panelOpen) : v;
    setPanelOpenLocal(next);
    onPanelOpenChange?.(next);
  }, [panelOpen, onPanelOpenChange]);
  const [ccEnabled, setCcEnabled] = useState(false);
  const [ccSizeIdx, setCcSizeIdx] = useState(1);
  const [ccMenuOpen, setCcMenuOpen] = useState(false);
  const [editingSegId, setEditingSegId] = useState<number | null>(null);
  const [editText, setEditText] = useState("");
  const [saveError, setSaveError] = useState<string | null>(null);
  const [fullView, setFullView] = useState(false);
  const [copied, setCopied] = useState(false);
  const [copiedSrt, setCopiedSrt] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchResults, setSearchResults] = useState<Segment[]>([]);
  const [summaryOpen, setSummaryOpen] = useState(false);
  const [correctionOpen, setCorrectionOpen] = useState(false);
  const [chatOpen, setChatOpen] = useState(false);
  const [notesOpen, setNotesOpen] = useState(true);
  const [hasAiConfig, setHasAiConfig] = useState(false);
  const [jobStatus, setJobStatus] = useState<string>("pending");
  const [jobErrorMessage, setJobErrorMessage] = useState<string | null>(null);
  const [retranscribeLang, setRetranscribeLang] = useState<"th" | "en" | "auto">("th");
  const [isRetranscribing, setIsRetranscribing] = useState(false);
  const [isCancelling, setIsCancelling] = useState(false);
  const isLiveRecordingRef = useRef(false);
  const retranscribeLangRef = useRef<"th" | "en" | "auto">("th");
  const jobIdRef = useRef<string | undefined>(jobId);
  useEffect(() => { jobIdRef.current = jobId; }, [jobId]);

  // Live transcription is owned by the backend, which keeps going whichever page is open
  // (recording, another meeting, notes…). This view only reads its status and toggles it.
  const live = useLiveStatus(jobId);
  const liveTranscribeEnabled = live?.enabled ?? false;
  const liveBusy = !!live && live.enabled && (live.queued > 0 || live.state === "finishing" || live.state === "refining");
  const liveError = live?.error ?? null;
  const liveProgress = live && live.enabled && live.recorded_secs > 0
    ? `transcribed ${formatDuration(Math.floor(live.processed_secs))} of ${formatDuration(Math.floor(live.recorded_secs))}`
    : "";
  const liveEnabledRef = useRef(false);
  useEffect(() => { liveEnabledRef.current = liveTranscribeEnabled; }, [liveTranscribeEnabled]);
  const toggleLive = useCallback(() => {
    if (!jobId) return;
    setLiveEnabled(jobId, !liveTranscribeEnabled, retranscribeLangRef.current)
      .catch((e) => console.error("toggle live transcription failed:", e));
  }, [jobId, liveTranscribeEnabled]);

  // Live window preview
  const recordingWindowId = useRecordingStore((s) => s.windowId);
  const [previewSrc, setPreviewSrc] = useState<string | null>(null);
  const previewUnlistenRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    if (!isLiveRecording || recordingWindowId == null) {
      setPreviewSrc(null);
      previewUnlistenRef.current?.();
      previewUnlistenRef.current = null;
      return;
    }

    let cancelled = false;
    const setupListener = async () => {
      const unlisten = await listen<{ path: string }>("recorder:screenshot", async (ev) => {
        if (cancelled) return;
        try {
          const resp = await fetch(convertFileSrc(ev.payload.path), { cache: "no-store" });
          const blob = await resp.blob();
          const objUrl = URL.createObjectURL(blob);
          // preload before swapping so there's no blank flash
          await new Promise<void>((resolve) => {
            const img = new Image();
            img.onload = () => resolve();
            img.onerror = () => resolve();
            img.src = objUrl;
          });
          if (cancelled) { URL.revokeObjectURL(objUrl); return; }
          setPreviewSrc((prev) => {
            if (prev?.startsWith("blob:")) URL.revokeObjectURL(prev);
            return objUrl;
          });
        } catch { /* ignore */ }
      });
      previewUnlistenRef.current = unlisten;
    };
    setupListener();

    captureWindowScreenshot(recordingWindowId).catch(() => {});
    const interval = setInterval(() => {
      captureWindowScreenshot(recordingWindowId).catch(() => {});
    }, 1000);

    return () => {
      cancelled = true;
      clearInterval(interval);
      previewUnlistenRef.current?.();
      previewUnlistenRef.current = null;
      setPreviewSrc((prev) => { if (prev?.startsWith("blob:")) URL.revokeObjectURL(prev); return null; });
    };
  }, [isLiveRecording, recordingWindowId]);

  useEffect(() => {
    if (!jobId) return;
    load(jobId);
    getJob(jobId).then((job) => {
      setJobStatus(job.status);
      setJobErrorMessage(job.error_message ?? null);
      if (job.status === "recording") {
        setIsLiveRecording(true);
      } else if (job.status === "running") {
        setIsRefining(true);
        if (job.file_path) loadMedia(jobId, job.file_path);
      } else if (job.file_path) {
        loadMedia(jobId, job.file_path);
      }
      setTitle(job.title ?? job.recording_window ?? job.file_path.split("/").pop() ?? "Transcript");
    });
    getAiConfig().then((cfg) => setHasAiConfig(!!cfg?.api_key));
  }, [jobId]);


  // Pick what the player reads: the recording itself, or (long recordings) its HLS copy.
  const loadMedia = useCallback(async (id: string, filePath: string) => {
    setMediaPath(filePath);
    setNoAudioNotice(false);
    triedForceRef.current = false;
    playbackKindRef.current = "file";
    const slow = setTimeout(() => setPreparingMedia(true), 400);
    try {
      const src = await getPlaybackSource(id);
      if (jobIdRef.current !== id) return;
      playbackKindRef.current = src.kind;
      setVideoSrc(playbackUrl(src));
    } catch (e) {
      console.error("playback source failed, using the original file:", e);
      if (jobIdRef.current === id) setVideoSrc(convertFileSrc(filePath));
    } finally {
      clearTimeout(slow);
      setPreparingMedia(false);
    }
  }, []);

  // The webview found no audio track. If the file does have sound, retry through HLS once,
  // and if that does not help either, tell the user how to listen.
  const handleNoAudio = useCallback(async () => {
    const id = jobIdRef.current;
    if (!id) return;
    if (!triedForceRef.current) {
      triedForceRef.current = true;
      try {
        const src = await getPlaybackSource(id, true);
        if (jobIdRef.current !== id) return;
        if (src.has_audio === false) return; // the recording really is silent
        if (src.kind === "hls" && playbackKindRef.current === "file") {
          playbackKindRef.current = "hls";
          setVideoSrc(playbackUrl(src));
          return;
        }
        setNoAudioNotice(true);
      } catch {
        setNoAudioNotice(true);
      }
      return;
    }
    setNoAudioNotice(true);
  }, []);

  // Recording elapsed timer
  useEffect(() => {
    if (isLiveRecording) {
      elapsedIntervalRef.current = setInterval(() => {
        setRecordingElapsed((e) => {
          const next = e + 1;
          currentTimeRef.current = next;
          return next;
        });
      }, 1000);
      setPanelOpen(false);
    } else {
      if (elapsedIntervalRef.current) clearInterval(elapsedIntervalRef.current);
    }
    return () => { if (elapsedIntervalRef.current) clearInterval(elapsedIntervalRef.current); };
  }, [isLiveRecording]);

  useEffect(() => { isLiveRecordingRef.current = isLiveRecording; }, [isLiveRecording]);
  useEffect(() => { retranscribeLangRef.current = retranscribeLang; }, [retranscribeLang]);

  // Listen for recording stopped → switch to video player
  useEffect(() => {
    if (!jobId) return;
    const unlisten = listen<{ id: string; file_path: string }>("recorder:stopped", (ev) => {
      if (ev.payload.id !== jobId) return;
      setIsLiveRecording(false);
      // Update the ref now: a worker:done can arrive before the effect syncs it.
      isLiveRecordingRef.current = false;
      setIsStopping(false);
      setLiveChunks([]);
      setMicLevel(0);
      setSystemLevel(0);
      if (ev.payload.file_path) loadMedia(jobId, ev.payload.file_path);
      // Live on: the backend keeps transcribing the rest and reports "done" via live:status.
      // Live off: show the Transcribe button.
      setJobStatus(liveEnabledRef.current ? "running" : "pending");
    });
    return () => { unlisten.then((fn) => fn()); };
  }, [jobId]);

  // Listen for audio level updates during live recording
  useEffect(() => {
    if (!jobId) return;
    const unlistenLevel = listen<{ id: string; system_level: number; mic_level: number }>(
      "recorder:audio_level",
      (ev) => {
        if (ev.payload.id !== jobId) return;
        const now = Date.now();
        if (now - lastLevelRef.current < 66) return; // throttle ~15Hz
        lastLevelRef.current = now;
        setSystemLevel(ev.payload.system_level);
        setMicLevel(ev.payload.mic_level);
      }
    );
    return () => { unlistenLevel.then((fn) => fn()); };
  }, [jobId]);

  // Collect chunk file paths during live recording for DVR playback.
  // (Transcribing them is the backend's job — see useLiveStatus.)
  useEffect(() => {
    if (!jobId) return;
    const unlisten = listen<{ id: string; index: number; path: string; offset: number }>("recorder:chunk_ready", (ev) => {
      if (ev.payload.id !== jobId) return;
      setLiveChunks((prev) => {
        const next = prev.slice();
        next[ev.payload.index] = { path: convertFileSrc(ev.payload.path), offset: ev.payload.offset };
        return next;
      });
    });
    return () => { unlisten.then((fn) => fn()); };
  }, [jobId]);

  // New segments from live transcription.
  useEffect(() => {
    if (!jobId) return;
    const unlisten = listen<{ id: string }>("live:segments", (ev) => {
      if (ev.payload.id === jobIdRef.current) appendNewSegments();
    });
    return () => { unlisten.then((fn) => fn()); };
  }, [jobId, appendNewSegments]);

  // A refine pass replaced the live draft: show the new transcript.
  useEffect(() => {
    if (!jobId) return;
    const unlisten = listen<{ id: string }>("refine:applied", (ev) => {
      if (ev.payload.id === jobIdRef.current) reload();
    });
    return () => { unlisten.then((fn) => fn()); };
  }, [jobId, reload]);

  // Live transcription finished (after Stop): the job is complete.
  useEffect(() => {
    if (live?.state === "done" && !isLiveRecordingRef.current) {
      setIsRefining(false);
      setIsRetranscribing(false);
      setJobStatus("done");
    }
  }, [live?.state]);

  // Listen for Pass 2 starting → clear draft segments, show refining state
  useEffect(() => {
    if (!jobId) return;
    const unlisten = listen<{ id: string }>("recorder:refining", (ev) => {
      if (ev.payload.id !== jobId) return;
      setIsRefining(true);
      clearSegments();
    });
    return () => { unlisten.then((fn) => fn()); };
  }, [jobId]);

  useWorkerEvents({
    onChunk: ({ id }) => { if (id === jobIdRef.current) appendNewSegments(); },
    onDone: ({ id }) => {
      if (id !== jobIdRef.current) return;
      setIsRefining(false);
      setIsRetranscribing(false);
      setJobStatus("done");
    },
    onError: ({ id, message }) => {
      if (id !== jobIdRef.current) return;
      setIsRefining(false);
      setIsRetranscribing(false);
      setJobStatus("error");
      setJobErrorMessage(message);
    },
    onCancelled: ({ id }) => {
      if (id !== jobIdRef.current) return;
      setIsCancelling(false);
      setIsRetranscribing(false);
      setJobStatus("cancelled");
    },
  });

  // Offline transcription dies with the worker (live recovers on its own, backend-side).
  useEffect(() => {
    const unlisten = listen("worker:crashed", () => {
      setIsRetranscribing(false);
      setIsRefining(false);
    });
    return () => { unlisten.then((fn) => fn()); };
  }, []);

  useEffect(() => {
    activeRef.current?.scrollIntoView({ behavior: "smooth", block: "nearest" });
  }, [activeIdx]);

  const handleSeekReady = useCallback((seek: (time: number) => void) => {
    seekRef.current = seek;
    if (initialSeek != null) {
      setTimeout(() => seek(initialSeek), 150);
    }
  }, [initialSeek]);

  const handleSeek = useCallback((time: number) => seekRef.current(time), []);

  const handleTimeUpdate = useCallback((t: number) => {
    currentTimeRef.current = t;
    setCurrentTime(t);
  }, [setCurrentTime]);

  const startEdit = useCallback((seg: Segment) => {
    setEditingSegId(seg.id);
    setEditText(seg.corrected_text ?? seg.text);
    setSaveError(null);
  }, []);

  const saveEdit = useCallback(async (segId: number) => {
    try {
      await updateSegment(segId, editText.trim() || null);
      setEditingSegId(null);
      setSaveError(null);
      reload();
    } catch (e) {
      setSaveError(e instanceof Error ? e.message : "Failed to save — please try again");
    }
  }, [editText, reload]);

  const cancelEdit = useCallback(() => { setEditingSegId(null); setSaveError(null); }, []);

  const handleStopRecording = useCallback(() => {
    if (jobId && !isStopping) {
      setIsStopping(true);
      stopRecording(jobId).catch(console.error);
    }
  }, [jobId, isStopping]);

  // Show the mic state the recording really started with (not an assumed "off").
  useEffect(() => {
    if (jobId && recordingMic.jobId === jobId) {
      setMicEnabled(recordingMic.enabled);
      setMicUid(recordingMic.uid);
    }
  }, [jobId]);

  const handleChangeMicDevice = useCallback(async (uid: string) => {
    if (!jobId) return;
    setMicUid(uid);
    recordingMic.uid = uid;
    await setMicDevice(jobId, uid).catch(console.error);
  }, [jobId]);

  const handleToggleMic = useCallback(async () => {
    if (!jobId) return;
    const next = !micEnabled;
    setMicEnabled(next);
    await toggleMic(jobId, next).catch(console.error);
  }, [jobId, micEnabled]);

  const handleCancel = useCallback(() => {
    if (!jobId || isCancelling) return;
    setIsCancelling(true);
    cancelJob(jobId).catch(console.error);
  }, [jobId, isCancelling]);

  const handleRetranscribe = useCallback(async () => {
    if (!jobId || isRetranscribing) return;
    setIsRetranscribing(true);
    setJobStatus("running");
    setJobErrorMessage(null);
    clearSegments();
    setIsRefining(true);
    try {
      const model = await loadWhisperModel();
      await ensureWorkerReady(model);
      await retranscribeJob(jobId, retranscribeLang);
    } catch (e) {
      console.error(e);
      setIsRetranscribing(false);
      setIsRefining(false);
      setJobStatus("error");
    }
  }, [jobId, isRetranscribing, retranscribeLang, clearSegments, loadWhisperModel]);

  useEffect(() => {
    if (!searchQuery.trim() || !jobId) { setSearchResults([]); return; }
    const t = setTimeout(() => {
      searchSegmentsInJob(jobId, searchQuery.trim()).then(setSearchResults).catch(() => {});
    }, 300);
    return () => clearTimeout(t);
  }, [searchQuery, jobId]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "t" && e.key !== "T") return;
      const tag = (e.target as HTMLElement).tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || (e.target as HTMLElement).isContentEditable) return;
      if (useVimModeState.getState().isNormalMode) return;
      setPanelOpen((v) => !v);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [setPanelOpen]);

  // ⌘J: open the chat and jump to its input (works while recording and from the notes editor)
  useEffect(() => {
    if (!hasAiConfig) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.key.toLowerCase() !== "j") return;
      e.preventDefault();
      setSummaryOpen(false);
      setCorrectionOpen(false);
      setChatOpen(true);
      setTimeout(() => window.dispatchEvent(new Event("mtt:focus-chat")), 0);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [hasAiConfig]);

  const hasSpeakers = useMemo(() => segments.some((s) => !!speakerText(s.speaker)), [segments]);

  // Mic audio exists if the mic track is audible or any line was spoken through it.
  const hasMeSegments = useMemo(() => segments.some((s) => s.speaker === "me"), [segments]);
  useEffect(() => {
    setMicInfo(null);
    setExportError(null);
    if (!mediaPath || isLiveRecording) return;
    let cancelled = false;
    micExportInfo(mediaPath).then((info) => { if (!cancelled) setMicInfo(info); }).catch(() => {});
    return () => { cancelled = true; };
  }, [mediaPath, isLiveRecording]);
  const canExportMixed = !!micInfo?.has_mic && (micInfo.has_audio || hasMeSegments);
  const handleExportMixed = useCallback(async () => {
    if (!mediaPath || isExporting) return;
    setIsExporting(true);
    setExportError(null);
    try {
      const out = await exportMixed(mediaPath);
      setMicInfo((m) => (m ? { ...m, exported: out } : m));
      await revealInFinder(out);
    } catch (e) {
      setExportError(String(e));
    } finally {
      setIsExporting(false);
    }
  }, [mediaPath, isExporting]);

  const fullText = useMemo(
    () => segments.map((s) => (speakerText(s.speaker) ? `[${speakerText(s.speaker)}] ` : "") + (s.corrected_text ?? s.text)).join(" "),
    [segments]
  );

  const handleCopy = () => {
    navigator.clipboard.writeText(fullText);
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  };

  const toSrtTime = (s: number) => {
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const sec = Math.floor(s % 60);
    const ms = Math.round((s % 1) * 1000);
    return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}:${String(sec).padStart(2, "0")},${String(ms).padStart(3, "0")}`;
  };

  const handleCopySrt = () => {
    const srt = segments
      .map((s, i) => `${i + 1}\n${toSrtTime(s.start)} --> ${toSrtTime(s.end)}\n${speakerText(s.speaker) ? speakerText(s.speaker) + ": " : ""}${s.corrected_text ?? s.text}`)
      .join("\n\n");
    navigator.clipboard.writeText(srt);
    setCopiedSrt(true);
    setTimeout(() => setCopiedSrt(false), 2000);
  };

  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      if (!draggingRef.current || !containerRef.current) return;
      const rect = containerRef.current.getBoundingClientRect();
      const pct = ((e.clientX - rect.left) / rect.width) * 100;
      setSplitPct(Math.min(MAX_PCT, Math.max(MIN_PCT, pct)));
    };
    const onUp = () => { draggingRef.current = false; };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, []);

  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (ccMenuRef.current && !ccMenuRef.current.contains(e.target as Node))
        setCcMenuOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, []);

  const activeSegment = segments[activeIdx];
  const ccText = ccEnabled && activeSegment
    ? (activeSegment.corrected_text ?? activeSegment.text)
    : null;

  return (
    <div className={cn("flex flex-col bg-background", isEmbedded ? "flex-1 min-w-0 h-full" : "h-screen")}>
      <header className="flex items-center justify-between border-b px-4 py-2">
        <div className="flex items-center gap-2">
          {!isEmbedded && (
            <>
              <button
                onClick={() => navigate(`/projects/${projectId}`)}
                className="rounded p-1 text-muted-foreground hover:text-foreground"
              >
                <ArrowLeft className="h-4 w-4" />
              </button>
              <span className="text-xs text-muted-foreground/50">/</span>
            </>
          )}
          <div className="flex items-center gap-2">
            {isLiveRecording && (
              <span className="relative flex h-2 w-2 shrink-0">
                <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-red-400 opacity-75" />
                <span className="relative inline-flex h-2 w-2 rounded-full bg-red-500" />
              </span>
            )}
            <h1 className="max-w-xs truncate text-sm font-medium" title={title}>{title}</h1>
          </div>
        </div>
        <div className="flex items-center gap-1">
          {!isEmbedded && isLiveRecording && (
            <>
              {liveError && (
                <span className="max-w-[16rem] truncate text-xs text-destructive" title={liveError}>
                  {liveError}
                </span>
              )}
              <button
                onClick={toggleLive}
                className={cn(
                  "flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors",
                  liveTranscribeEnabled
                    ? "border-blue-500 bg-blue-500/10 text-blue-600 dark:text-blue-400"
                    : "text-muted-foreground hover:bg-accent"
                )}
                title={liveTranscribeEnabled ? `Live transcription on${liveProgress ? ` — ${liveProgress}` : ""} — click to disable` : "Enable live transcription"}
              >
                {liveBusy
                  ? <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  : <Captions className="h-3.5 w-3.5" />}
                {live?.state === "refining" ? "Refining…" : liveTranscribeEnabled && live?.state === "behind" ? "Catching up…" : liveBusy ? "Transcribing…" : "Live"}
              </button>
              <button
                onClick={handleStopRecording}
                disabled={isStopping}
                className="flex items-center gap-1.5 rounded-lg border border-destructive/50 bg-destructive/10 px-2.5 py-1.5 text-xs font-medium text-destructive transition-colors hover:bg-destructive/20 disabled:opacity-50"
              >
                {isStopping
                  ? <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  : <Square className="h-3.5 w-3.5 fill-current" />}
                {isStopping ? "Stopping..." : `Stop ${formatDuration(recordingElapsed)}`}
              </button>
            </>
          )}
          {!isLiveRecording && mediaPath && (
            <button
              onClick={() => revealInFinder(mediaPath).catch(console.error)}
              title="Show recording in Finder"
              className="flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
            >
              <FolderOpen className="h-3.5 w-3.5" />
              Open folder
            </button>
          )}
          {!isLiveRecording && mediaPath && micInfo?.has_mic && (
            <button
              onClick={handleExportMixed}
              disabled={!canExportMixed || isExporting}
              title={
                exportError ? `Export failed: ${exportError}`
                : !canExportMixed ? "No microphone audio in this recording"
                : micInfo?.exported ? "Show the copy with your microphone mixed in"
                : "Make a copy of the video with your microphone mixed in, to share"
              }
              className={cn(
                "flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors hover:bg-accent disabled:opacity-40 disabled:hover:bg-transparent",
                exportError ? "border-destructive/50 text-destructive" : "text-muted-foreground hover:text-foreground"
              )}
            >
              {isExporting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Share className="h-3.5 w-3.5" />}
              {isExporting ? "Exporting…" : exportError ? "Export failed" : micInfo?.exported ? "Show export" : "Export with mic"}
            </button>
          )}
          {!isLiveRecording && (live?.state === "finishing" || live?.state === "refining") && (
            <span className="text-xs text-muted-foreground">
              {live.state === "refining" ? "Refining transcript…" : "Finishing live transcript…"}
            </span>
          )}
          {(jobStatus === "running" || liveBusy) && !isLiveRecording && (
            <button
              onClick={handleCancel}
              disabled={isCancelling}
              className="flex items-center gap-1.5 rounded-lg border border-destructive/50 bg-destructive/10 px-2.5 py-1.5 text-xs font-medium text-destructive transition-colors hover:bg-destructive/20 disabled:opacity-50"
            >
              {isCancelling
                ? <Loader2 className="h-3.5 w-3.5 animate-spin" />
                : <X className="h-3.5 w-3.5" />}
              {isCancelling ? "Cancelling..." : "Cancel"}
            </button>
          )}
          {(jobStatus === "pending" || jobStatus === "error" || jobStatus === "cancelled" || jobStatus === "done") && !isLiveRecording && (
            <div className="flex items-center gap-1">
              <select
                value={retranscribeLang}
                onChange={(e) => setRetranscribeLang(e.target.value as "th" | "en" | "auto")}
                className="rounded border bg-background px-1.5 py-1 text-xs text-muted-foreground focus:outline-none"
              >
                <option value="th">Thai</option>
                <option value="en">English</option>
                <option value="auto">Auto</option>
              </select>
              <button
                onClick={handleRetranscribe}
                disabled={isRetranscribing}
                className="flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors hover:bg-accent disabled:opacity-50"
              >
                {isRetranscribing
                  ? <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  : jobStatus === "pending"
                    ? <Play className="h-3.5 w-3.5" />
                    : <RefreshCw className="h-3.5 w-3.5" />}
                {isRetranscribing ? "Transcribing..." : jobStatus === "pending" ? "Transcribe" : "Re-transcribe"}
              </button>
            </div>
          )}
          {/* CC config */}
          <div ref={ccMenuRef} className="relative">
            <button
              onClick={() => {
                if (!ccEnabled) { setCcEnabled(true); setCcMenuOpen(true); }
                else setCcMenuOpen((v) => !v);
              }}
              title={ccEnabled ? "CC settings" : "Enable CC"}
              className={cn(
                "flex items-center gap-1 rounded px-2 py-1.5 text-xs transition-colors",
                ccEnabled
                  ? "text-foreground hover:bg-accent"
                  : "text-muted-foreground hover:text-foreground"
              )}
            >
              {ccEnabled
                ? <Captions className="h-3.5 w-3.5" />
                : <CaptionsOff className="h-3.5 w-3.5" />}
              <span>CC</span>
            </button>

            {ccMenuOpen && (
              <div className="absolute right-0 top-full z-20 mt-1 w-44 rounded-lg border bg-popover p-3 shadow-lg">
                <div className="mb-3 flex items-center justify-between">
                  <span className="text-xs font-medium">Closed Captions</span>
                  <button
                    onClick={() => { setCcEnabled(false); setCcMenuOpen(false); }}
                    className="text-xs text-muted-foreground hover:text-destructive"
                  >
                    Turn off
                  </button>
                </div>
                <div>
                  <p className="mb-1.5 text-xs text-muted-foreground">Font size</p>
                  <div className="flex gap-1">
                    {CC_SIZES.map((s, i) => (
                      <button
                        key={s.label}
                        onClick={() => setCcSizeIdx(i)}
                        className={cn(
                          "flex-1 rounded py-1 text-xs font-medium transition-colors",
                          ccSizeIdx === i
                            ? "bg-foreground text-background"
                            : "bg-muted text-muted-foreground hover:text-foreground"
                        )}
                      >
                        {s.label}
                      </button>
                    ))}
                  </div>
                </div>
              </div>
            )}
          </div>

          <button
            onClick={() => { setNotesOpen((v) => !v); setSummaryOpen(false); setCorrectionOpen(false); }}
            title="Notes"
            className={cn(
              "flex items-center gap-1 rounded px-2 py-1.5 text-xs transition-colors",
              notesOpen ? "text-foreground" : "text-muted-foreground hover:text-foreground",
            )}
          >
            <NotebookPen className="h-3.5 w-3.5" />
            <span>Notes</span>
          </button>

          <button
            onClick={() => { setSummaryOpen((v) => !v); setCorrectionOpen(false); setChatOpen(false); setNotesOpen(false); }}
            disabled={!hasAiConfig || isLiveRecording}
            title={isLiveRecording ? "AI features unavailable during recording" : hasAiConfig ? "AI Summary" : "Set up AI in Settings first"}
            className={cn(
              "flex items-center gap-1 rounded px-2 py-1.5 text-xs transition-colors",
              summaryOpen ? "text-foreground" : "text-muted-foreground hover:text-foreground",
              !hasAiConfig && "opacity-30 cursor-not-allowed"
            )}
          >
            <Sparkles className="h-3.5 w-3.5" />
            <span>Summarize</span>
          </button>

          <button
            onClick={() => { setChatOpen((v) => !v); setSummaryOpen(false); setCorrectionOpen(false); }}
            disabled={!hasAiConfig}
            title={hasAiConfig ? "Chat about this meeting (⌘J)" : "Set up AI in Settings first"}
            className={cn(
              "flex items-center gap-1 rounded px-2 py-1.5 text-xs transition-colors",
              chatOpen ? "text-foreground" : "text-muted-foreground hover:text-foreground",
              !hasAiConfig && "opacity-30 cursor-not-allowed"
            )}
          >
            <MessageSquare className="h-3.5 w-3.5" />
            <span>Chat</span>
          </button>

          <button
            onClick={() => setPanelOpen((v) => !v)}
            title={panelOpen ? "Hide transcript" : "Show transcript"}
            className="rounded p-1.5 text-muted-foreground transition-colors hover:text-foreground"
          >
            {panelOpen
              ? <PanelRightClose className="h-4 w-4" />
              : <PanelRightOpen className="h-4 w-4" />}
          </button>
          {!isEmbedded && <ThemeToggle />}
        </div>
      </header>

      <div ref={containerRef} className="flex flex-1 overflow-hidden select-none">
        {/* Video / Recording panel */}
        <div
          className="relative flex flex-col"
          style={{ width: panelOpen ? `${splitPct}%` : "100%" }}
        >
          {isLiveRecording ? (
            <div className="relative flex flex-1 overflow-hidden bg-black">
              {/* Live window preview — shown for entire duration of recording */}
              {previewSrc ? (
                <ZoomableContainer className="flex-1">
                  <img
                    src={previewSrc}
                    key={previewSrc}
                    alt="Live preview"
                    className="max-h-full max-w-full object-contain"
                  />
                </ZoomableContainer>
              ) : (
                <div className="flex flex-1 items-center justify-center">
                  <Loader2 className="h-6 w-6 animate-spin text-white/20" />
                </div>
              )}
              {/* Overlay: recording indicator + controls */}
              <div className="absolute bottom-0 left-0 right-0 flex items-end justify-between gap-3 bg-gradient-to-t from-black/80 to-transparent px-5 pb-5 pt-10">
                {/* Audio levels */}
                <div className="flex flex-col gap-1.5">
                  <div className="flex items-center gap-2">
                    <button
                      onClick={handleToggleMic}
                      className={cn("rounded p-1 transition-colors", micEnabled ? "text-white/80 hover:text-white" : "text-white/30 hover:text-white/50")}
                    >
                      {micEnabled ? <Mic className="h-3.5 w-3.5" /> : <MicOff className="h-3.5 w-3.5" />}
                    </button>
                    {micDevices.length > 1 && (
                      <select
                        value={micUid || (micDevices.find(d => d.is_default)?.uid ?? "")}
                        onFocus={refreshMicDevices}
                        onChange={e => handleChangeMicDevice(e.target.value)}
                        title="Microphone"
                        className="max-w-[9rem] truncate rounded border border-white/20 bg-black/40 px-1 py-0.5 text-[10px] text-white/80"
                      >
                        {micDevices.map(d => (
                          <option key={d.uid} value={d.uid}>{d.name}</option>
                        ))}
                      </select>
                    )}
                    <div className="flex h-1.5 w-24 items-center gap-px">
                      {Array.from({ length: 16 }, (_, i) => (
                        <div
                          key={i}
                          className={cn("flex-1 rounded-full transition-all duration-75", micEnabled && micLevel * 16 > i ? "bg-green-400" : "bg-white/20")}
                          style={{ height: micEnabled && micLevel * 16 > i ? "100%" : "35%" }}
                        />
                      ))}
                    </div>
                  </div>
                  <div className="flex items-center gap-2">
                    <Monitor className="h-3.5 w-3.5 text-white/50" />
                    <div className="flex h-1.5 w-24 items-center gap-px">
                      {Array.from({ length: 16 }, (_, i) => (
                        <div
                          key={i}
                          className={cn("flex-1 rounded-full transition-all duration-75", systemLevel * 16 > i ? "bg-blue-400" : "bg-white/20")}
                          style={{ height: systemLevel * 16 > i ? "100%" : "35%" }}
                        />
                      ))}
                    </div>
                  </div>
                </div>
                {/* REC badge + stop */}
                <div className="flex items-center gap-3">
                  <div className="flex items-center gap-2">
                    <span className="relative flex h-2.5 w-2.5">
                      <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-red-400 opacity-75" />
                      <span className="relative inline-flex h-2.5 w-2.5 rounded-full bg-red-500" />
                    </span>
                    <span className="tabular-nums text-sm font-medium text-white">{formatDuration(recordingElapsed)}</span>
                  </div>
                  <button
                    onClick={toggleLive}
                    className={cn(
                      "flex items-center gap-1.5 rounded-lg border px-3 py-2 text-xs font-medium backdrop-blur-sm transition-colors",
                      liveTranscribeEnabled
                        ? "border-blue-400/60 bg-blue-500/20 text-blue-300"
                        : "border-white/20 bg-black/40 text-white/60 hover:bg-white/10"
                    )}
                    title={liveTranscribeEnabled ? "Live transcription on — click to disable" : "Enable live transcription"}
                  >
                    <Captions className="h-3.5 w-3.5" />
                    Live
                  </button>
                  <button
                    onClick={handleStopRecording}
                    disabled={isStopping}
                    className="flex items-center gap-2 rounded-lg border border-white/20 bg-black/40 px-4 py-2 text-xs font-medium text-white/80 backdrop-blur-sm transition-colors hover:bg-white/10 disabled:opacity-50"
                  >
                    {isStopping ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Square className="h-3.5 w-3.5 fill-current" />}
                    {isStopping ? "Stopping..." : "Stop Recording"}
                  </button>
                </div>
              </div>
            </div>
          ) : (
            <div className="relative flex min-h-0 flex-1 flex-col">
              {liveChunks.length > 0 ? (
                <DVRPlayer
                  chunks={liveChunks}
                  chunkDuration={30}
                  onTimeUpdate={handleTimeUpdate}
                  onSeek={handleSeekReady}
                />
              ) : (
                <>
                  {noAudioNotice && mediaPath && (
                    <div className="flex shrink-0 items-center gap-2 border-b bg-amber-500/15 px-3 py-1.5 text-xs">
                      <AlertCircle className="h-3.5 w-3.5 shrink-0 text-amber-500" />
                      <span className="flex-1">
                        Audio can't play inside mtt for this recording. The file is fine; open it in your default player to listen.
                      </span>
                      <button
                        onClick={() => openInDefaultPlayer(mediaPath).catch(console.error)}
                        className="shrink-0 rounded border px-2 py-0.5 font-medium hover:bg-accent"
                      >
                        Open in default player
                      </button>
                    </div>
                  )}
                  <div className="relative min-h-0 flex-1">
                    <Player
                      src={videoSrc}
                      onTimeUpdate={handleTimeUpdate}
                      onSeek={handleSeekReady}
                      onNoAudio={handleNoAudio}
                    />
                    {preparingMedia && (
                      <div className="absolute inset-0 flex flex-col items-center justify-center gap-2 bg-black/70 text-xs text-white/80">
                        <Loader2 className="h-5 w-5 animate-spin" />
                        Preparing this long recording for playback…
                      </div>
                    )}
                  </div>
                </>
              )}
            </div>
          )}

          {!isLiveRecording && ccText && (
            <div className="absolute bottom-20 left-0 right-0 flex justify-center px-6 pointer-events-none">
              <div className={cn(
                "max-w-lg rounded-md bg-black/70 px-3 py-1.5 text-center leading-snug text-white backdrop-blur-sm",
                CC_SIZES[ccSizeIdx].cls
              )}>
                {ccText}
              </div>
            </div>
          )}
        </div>

        {/* Drag handle */}
        {panelOpen && (
          <div
            onMouseDown={() => { draggingRef.current = true; }}
            className="group relative z-10 flex w-1 shrink-0 cursor-col-resize items-center justify-center bg-border hover:bg-primary/40 active:bg-primary/60 transition-colors"
          >
            <div className="h-8 w-0.5 rounded-full bg-muted-foreground/30 opacity-0 transition-opacity group-hover:opacity-100" />
          </div>
        )}

        {/* Transcript panel */}
        {panelOpen && (
          <div className="flex min-w-0 flex-1 flex-col">
            <div className="flex items-center justify-between border-b px-4 py-3">
              <p className="text-xs text-muted-foreground">{segments.length} segments</p>
              {!isLiveRecording && (
                <div className="flex items-center gap-1">
                  <button
                    onClick={handleCopySrt}
                    title="Copy as SRT"
                    className="flex items-center gap-1 rounded px-2 py-1 text-xs text-muted-foreground hover:text-foreground transition-colors"
                  >
                    {copiedSrt ? <Check className="h-3 w-3 text-green-500" /> : <Copy className="h-3 w-3" />}
                    {copiedSrt ? "Copied!" : "SRT"}
                  </button>
                  {fullView && (
                    <button
                      onClick={handleCopy}
                      className="flex items-center gap-1 rounded px-2 py-1 text-xs text-muted-foreground hover:text-foreground transition-colors"
                    >
                      {copied ? <Check className="h-3 w-3 text-green-500" /> : <Copy className="h-3 w-3" />}
                      {copied ? "Copied" : "Copy"}
                    </button>
                  )}
                  <button
                    onClick={() => { setCorrectionOpen((v) => !v); setSummaryOpen(false); setChatOpen(false); }}
                    disabled={!hasAiConfig}
                    title={hasAiConfig ? "AI Correction" : "Set up AI in Settings first"}
                    className={cn(
                      "flex items-center gap-1 rounded px-2 py-1 text-xs transition-colors",
                      correctionOpen ? "text-foreground" : "text-muted-foreground hover:text-foreground",
                      !hasAiConfig && "opacity-30 cursor-not-allowed"
                    )}
                  >
                    <Wand2 className="h-3.5 w-3.5" />
                    <span>Improve text</span>
                  </button>
                  <button
                    onClick={() => { setSearchOpen((v) => !v); setSearchQuery(""); setSearchResults([]); }}
                    title="Search transcript"
                    className={cn("rounded p-1 transition-colors", searchOpen ? "text-foreground" : "text-muted-foreground hover:text-foreground")}
                  >
                    <Search className="h-3.5 w-3.5" />
                  </button>
                  <button
                    onClick={() => setFullView((v) => !v)}
                    title={fullView ? "Show segments" : "View full transcript"}
                    className={cn("rounded p-1 transition-colors", fullView ? "text-foreground" : "text-muted-foreground hover:text-foreground")}
                  >
                    <ScrollText className="h-3.5 w-3.5" />
                  </button>
                </div>
              )}
            </div>

            {/* Search bar */}
            {searchOpen && (
              <div className="border-b px-3 py-2">
                <div className="flex items-center gap-2 rounded-lg border bg-muted/30 px-3 py-1.5">
                  <Search className="h-3 w-3 shrink-0 text-muted-foreground" />
                  <input
                    autoFocus
                    type="text"
                    value={searchQuery}
                    onChange={(e) => setSearchQuery(e.target.value)}
                    placeholder="Search segments..."
                    className="flex-1 bg-transparent text-xs outline-none placeholder:text-muted-foreground"
                  />
                  {searchQuery && (
                    <button onClick={() => { setSearchQuery(""); setSearchResults([]); }} className="text-muted-foreground hover:text-foreground">
                      <X className="h-3 w-3" />
                    </button>
                  )}
                </div>
                {searchQuery && (
                  <p className="mt-1.5 text-[10px] text-muted-foreground">
                    {searchResults.length} result{searchResults.length !== 1 ? "s" : ""}
                  </p>
                )}
              </div>
            )}

            {loading ? (
              <div className="flex flex-1 items-center justify-center">
                <Loader2 className="h-5 w-5 animate-spin text-muted-foreground" />
              </div>
            ) : jobStatus === "error" ? (
              <div className="flex flex-1 flex-col items-center justify-center gap-4 px-6 text-center">
                <AlertCircle className="h-8 w-8 text-destructive/70" />
                <div className="flex flex-col gap-1.5">
                  <p className="text-sm font-medium text-destructive">Transcription failed</p>
                  {jobErrorMessage && (
                    <p className="max-w-sm text-xs text-muted-foreground break-all">{jobErrorMessage}</p>
                  )}
                </div>
                <div className="flex items-center gap-2">
                  <select
                    value={retranscribeLang}
                    onChange={(e) => setRetranscribeLang(e.target.value as "th" | "en" | "auto")}
                    className="rounded border bg-background px-2 py-1.5 text-xs text-muted-foreground focus:outline-none"
                  >
                    <option value="th">Thai</option>
                    <option value="en">English</option>
                    <option value="auto">Auto</option>
                  </select>
                  <button
                    onClick={handleRetranscribe}
                    disabled={isRetranscribing}
                    className="flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-xs font-medium transition-colors hover:bg-accent disabled:opacity-50"
                  >
                    {isRetranscribing
                      ? <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      : <RefreshCw className="h-3.5 w-3.5" />}
                    {isRetranscribing ? "Transcribing..." : "Try again"}
                  </button>
                </div>
              </div>
            ) : fullView ? (
              <div className="flex-1 overflow-y-auto px-5 py-4 select-text">
                <p className="text-sm leading-relaxed whitespace-pre-wrap">{fullText}</p>
              </div>
            ) : searchOpen && searchQuery ? (
              <ul className="flex-1 overflow-y-auto p-3 space-y-0.5">
                {searchResults.length === 0 ? (
                  <li className="flex h-20 items-center justify-center text-xs text-muted-foreground">No results</li>
                ) : searchResults.map((seg) => (
                  <li
                    key={seg.id}
                    onClick={() => handleSeek(seg.start)}
                    className="flex cursor-pointer gap-3 rounded-lg px-3 py-2 transition-colors hover:bg-accent"
                  >
                    <span className="mt-0.5 shrink-0 text-xs tabular-nums text-muted-foreground">{formatDuration(seg.start)}</span>
                    <span className="text-xs leading-relaxed">{seg.corrected_text ?? seg.text}</span>
                  </li>
                ))}
              </ul>
            ) : (
              <div className="flex flex-1 flex-col overflow-hidden">
                <ul className="flex-1 overflow-y-auto p-3 space-y-0.5">
                  {segments.length === 0 && isRefining ? (
                    <li className="flex h-20 items-center justify-center gap-2 text-xs text-muted-foreground">
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      Transcribing...
                    </li>
                  ) : segments.map((seg, i) => (
                    <SegmentItem
                      key={seg.id}
                      ref={i === activeIdx ? activeRef : null}
                      seg={seg}
                      hasSpeakers={hasSpeakers}
                      isActive={i === activeIdx}
                      isEditing={editingSegId === seg.id}
                      editText={editingSegId === seg.id ? editText : ""}
                      saveError={editingSegId === seg.id ? saveError : null}
                      isLiveRecording={isLiveRecording}
                      onSeek={handleSeek}
                      onStartEdit={startEdit}
                      onSaveEdit={saveEdit}
                      onCancelEdit={cancelEdit}
                      onEditTextChange={setEditText}
                    />
                  ))}
                </ul>
                {isRefining && segments.length > 0 && (
                  <div className="flex shrink-0 items-center justify-center gap-1.5 border-t py-2 text-xs text-muted-foreground">
                    <Loader2 className="h-3 w-3 animate-spin" />
                    Transcribing...
                  </div>
                )}
              </div>
            )}
          </div>
        )}

        {notesOpen && jobId && (
          <NotesPanel
            jobId={jobId}
            currentTimeRef={currentTimeRef}
            isLiveRecording={isLiveRecording}
            onSeek={handleSeek}
          />
        )}
        {summaryOpen && jobId && (
          <SummaryPanel jobId={jobId} onClose={() => setSummaryOpen(false)} />
        )}
        {chatOpen && jobId && (
          <ChatPanel jobId={jobId} onClose={() => setChatOpen(false)} />
        )}
        {correctionOpen && jobId && (
          <CorrectionPanel
            jobId={jobId}
            onClose={() => setCorrectionOpen(false)}
            onDone={() => reload()}
          />
        )}
      </div>
    </div>
  );
}
