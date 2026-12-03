import { useEffect, useRef, useState, useCallback } from "react";
import {
  Play, Pause, SkipBack, SkipForward,
  Volume2, VolumeX, ChevronDown, Mic,
} from "lucide-react";
import { cn, formatDuration } from "@/lib/utils";
import { ZoomableContainer } from "@/common/components/ZoomableContainer";

const SPEEDS = [0.5, 0.75, 1, 1.25, 1.5, 2];

interface PlayerProps {
  src: string | null;
  onTimeUpdate: (t: number) => void;
  onSeek: (seek: (time: number) => void) => void;
  onEnded?: () => void;
  // DVR mode: override duration display and progress calculation
  totalDuration?: number;
  chunkOffset?: number;
  // DVR mode: called when user seeks via progress bar (absolute time)
  onAbsoluteSeek?: (absoluteTime: number) => void;
  // Called once per src when the webview sees no audio track in the loaded media
  onNoAudio?: () => void;
}

export function Player({ src, onTimeUpdate, onSeek, onEnded, totalDuration, chunkOffset = 0, onAbsoluteSeek, onNoAudio }: PlayerProps) {
  const noAudioChecked = useRef<string | null>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const progressRef = useRef<HTMLDivElement>(null);

  const [playing, setPlaying] = useState(false);
  const [currentTime, setCurrentTime] = useState(0);
  const [duration, setDuration] = useState(0);
  const [volume, setVolume] = useState(1);
  const [muted, setMuted] = useState(false);
  const [speed, setSpeed] = useState(1);
  const [showSpeeds, setShowSpeeds] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [audioOnly, setAudioOnly] = useState(false);
  // Voice-only recordings have no picture. Only decide that once the media is loaded, and look at
  // the video tracks too: HLS reports a 0x0 size until the first frames are known.
  const syncAudioOnly = useCallback((v: HTMLVideoElement & { videoTracks?: { length: number } }) => {
    if (v.readyState < 2) return;
    const hasVideo = v.videoWidth > 0 || (v.videoTracks?.length ?? 0) > 0;
    setAudioOnly(!hasVideo);
  }, []);
  useEffect(() => { setAudioOnly(false); }, [src]);

  // expose seekTo to parent
  useEffect(() => {
    onSeek((time: number) => {
      if (!videoRef.current) return;
      videoRef.current.currentTime = time;
      setCurrentTime(time);
    });
  }, [onSeek]);

  // when src changes mid-playback (DVR chunk switch), resume playing
  const wasPlayingRef = useRef(false);
  useEffect(() => {
    wasPlayingRef.current = playing;
  }, [playing]);

  useEffect(() => {
    const v = videoRef.current;
    if (!v || !src) return;
    if (wasPlayingRef.current) {
      v.play().catch(() => {});
    }
  }, [src]);

  const togglePlay = () => {
    const v = videoRef.current;
    if (!v) return;
    // play() rejects (AbortError) when a seek/reload interrupts it; that is not an error for the user
    if (playing) v.pause(); else v.play().catch(() => {});
  };

  const skip = (delta: number) => {
    const v = videoRef.current;
    if (!v) return;
    v.currentTime = Math.min(Math.max(0, v.currentTime + delta), duration);
  };

  const toggleMute = () => {
    const v = videoRef.current;
    if (!v) return;
    v.muted = !muted;
    setMuted(!muted);
  };

  const changeVolume = (val: number) => {
    const v = videoRef.current;
    if (!v) return;
    v.volume = val;
    setVolume(val);
    setMuted(val === 0);
  };

  const changeSpeed = (s: number) => {
    const v = videoRef.current;
    if (!v) return;
    v.playbackRate = s;
    setSpeed(s);
    setShowSpeeds(false);
  };

  const displayDuration = totalDuration ?? duration;
  const absoluteTime = chunkOffset + currentTime;

  const seekFromEvent = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    const bar = progressRef.current;
    const v = videoRef.current;
    if (!bar || !displayDuration) return;
    const rect = bar.getBoundingClientRect();
    const ratio = Math.min(Math.max((e.clientX - rect.left) / rect.width, 0), 1);
    const targetAbsolute = ratio * displayDuration;
    if (onAbsoluteSeek) {
      onAbsoluteSeek(targetAbsolute);
    } else if (v) {
      v.currentTime = targetAbsolute;
    }
  }, [displayDuration, onAbsoluteSeek]);

  // keyboard shortcuts
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      const tag = (e.target as HTMLElement).tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || (e.target as HTMLElement).isContentEditable) return;
      if (e.code === "Space") { e.preventDefault(); togglePlay(); }
      if (e.code === "ArrowLeft") skip(-5);
      if (e.code === "ArrowRight") skip(5);
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [playing, duration]);

  const progress = displayDuration ? (absoluteTime / displayDuration) * 100 : 0;

  return (
    <div className="flex h-full flex-col bg-black">
      {/* Video */}
      <ZoomableContainer className={audioOnly ? "hidden" : "min-h-0 flex-1"}>
        <video
          ref={videoRef}
          src={src ?? undefined}
          className={audioOnly ? "hidden" : "max-h-full max-w-full"}
          onTimeUpdate={(e) => {
            const t = e.currentTarget.currentTime;
            if (!dragging) setCurrentTime(t);
            onTimeUpdate(t);
          }}
          onLoadedMetadata={(e) => setDuration(e.currentTarget.duration)}
          onResize={(e) => syncAudioOnly(e.currentTarget)}
          onCanPlay={(e) => syncAudioOnly(e.currentTarget)}
          onLoadedData={(e) => {
            const v = e.currentTarget as HTMLVideoElement & { audioTracks?: { length: number } };
            syncAudioOnly(v);
            setTimeout(() => syncAudioOnly(v), 800);
            // WebKit silently drops the audio track of some long files; detect it so the app can react.
            if (!onNoAudio || !src || noAudioChecked.current === src) return;
            setTimeout(() => {
              if (v.audioTracks && v.audioTracks.length === 0 && noAudioChecked.current !== src) {
                noAudioChecked.current = src;
                onNoAudio();
              }
            }, 1000);
          }}
          onPlay={() => setPlaying(true)}
          onPause={() => setPlaying(false)}
          onEnded={() => { setPlaying(false); onEnded?.(); }}
        />
      </ZoomableContainer>
      {audioOnly && (
        <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-3 text-white/60">
          <Mic className={cn("h-14 w-14", playing && "animate-pulse text-white")} />
          <span className="text-xs">Voice recording</span>
        </div>
      )}

      {/* Controls */}
      <div className="shrink-0 flex flex-col gap-2 bg-black/90 px-4 pb-3 pt-3">
        {/* Progress bar */}
        <div
          ref={progressRef}
          className="group relative h-1 cursor-pointer rounded-full bg-white/20 hover:h-2 transition-all"
          onClick={seekFromEvent}
          onMouseDown={(e) => { setDragging(true); seekFromEvent(e); }}
          onMouseMove={(e) => { if (dragging) seekFromEvent(e); }}
          onMouseUp={() => setDragging(false)}
          onMouseLeave={() => setDragging(false)}
        >
          <div
            className="h-full rounded-full bg-white transition-none"
            style={{ width: `${progress}%` }}
          />
          <div
            className="absolute top-1/2 -translate-y-1/2 h-3 w-3 rounded-full bg-white opacity-0 group-hover:opacity-100 transition-opacity shadow"
            style={{ left: `${progress}%`, transform: "translate(-50%, -50%)" }}
          />
        </div>

        {/* Buttons row */}
        <div className="flex items-center gap-2 text-white">
          {/* Skip back */}
          <button onClick={() => skip(-10)} title="Back 10s (←)" className="rounded p-1 hover:bg-white/10">
            <SkipBack className="h-4 w-4" />
          </button>

          {/* Play/Pause */}
          <button onClick={togglePlay} title="Play/Pause (Space)" className="rounded p-1.5 hover:bg-white/10">
            {playing
              ? <Pause className="h-5 w-5 fill-white" />
              : <Play className="h-5 w-5 fill-white" />}
          </button>

          {/* Skip forward */}
          <button onClick={() => skip(10)} title="Forward 10s (→)" className="rounded p-1 hover:bg-white/10">
            <SkipForward className="h-4 w-4" />
          </button>

          {/* Time */}
          <span className="ml-1 text-xs tabular-nums text-white/70">
            {formatDuration(absoluteTime)} / {formatDuration(displayDuration)}
          </span>

          <div className="flex-1" />

          {/* Volume */}
          <div className="flex items-center gap-1.5">
            <button onClick={toggleMute} className="rounded p-1 hover:bg-white/10">
              {muted || volume === 0
                ? <VolumeX className="h-4 w-4" />
                : <Volume2 className="h-4 w-4" />}
            </button>
            <input
              type="range" min={0} max={1} step={0.05}
              value={muted ? 0 : volume}
              onChange={(e) => changeVolume(Number(e.target.value))}
              className="w-16 accent-white"
            />
          </div>

          {/* Speed */}
          <div className="relative">
            <button
              onClick={() => setShowSpeeds((s) => !s)}
              className="flex items-center gap-0.5 rounded px-2 py-1 text-xs hover:bg-white/10"
            >
              {speed}×<ChevronDown className="h-3 w-3" />
            </button>
            {showSpeeds && (
              <div className="absolute bottom-full right-0 mb-1 rounded-lg border border-white/10 bg-zinc-900 py-1 shadow-xl">
                {SPEEDS.map((s) => (
                  <button
                    key={s}
                    onClick={() => changeSpeed(s)}
                    className={cn(
                      "block w-full px-4 py-1 text-left text-xs hover:bg-white/10",
                      s === speed && "text-white font-medium"
                    )}
                  >
                    {s}×
                  </button>
                ))}
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
