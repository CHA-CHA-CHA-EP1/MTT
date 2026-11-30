import { useCallback, useRef, useState, type ReactNode } from "react";

interface Props {
  /** Unique key; the chosen width is remembered per panel in localStorage. */
  storageKey: string;
  defaultWidth?: number;
  minWidth?: number;
  maxWidth?: number;
  children: ReactNode;
}

const clamp = (v: number, min: number, max: number) => Math.min(max, Math.max(min, v));

function loadWidth(key: string, fallback: number): number {
  try {
    const raw = localStorage.getItem(`panel-width:${key}`);
    const n = raw ? Number(raw) : NaN;
    return Number.isFinite(n) ? n : fallback;
  } catch {
    return fallback;
  }
}

/** Right-side panel whose left edge can be dragged to resize. */
export function ResizablePanel({
  storageKey,
  defaultWidth = 320,
  minWidth = 240,
  maxWidth = 720,
  children,
}: Props) {
  const [width, setWidth] = useState(() => clamp(loadWidth(storageKey, defaultWidth), minWidth, maxWidth));
  const widthRef = useRef(width);
  widthRef.current = width;

  const onMouseDown = useCallback(
    (e: React.MouseEvent) => {
      e.preventDefault();
      const startX = e.clientX;
      const startWidth = widthRef.current;
      const prevCursor = document.body.style.cursor;
      const prevSelect = document.body.style.userSelect;
      document.body.style.cursor = "col-resize";
      document.body.style.userSelect = "none";

      const onMove = (ev: MouseEvent) => {
        setWidth(clamp(startWidth + (startX - ev.clientX), minWidth, maxWidth));
      };
      const onUp = () => {
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
        document.body.style.cursor = prevCursor;
        document.body.style.userSelect = prevSelect;
        try {
          localStorage.setItem(`panel-width:${storageKey}`, String(widthRef.current));
        } catch {
          /* storage unavailable: width just isn't remembered */
        }
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
    },
    [storageKey, minWidth, maxWidth],
  );

  return (
    <div className="relative flex h-full shrink-0 flex-col border-l bg-background" style={{ width }}>
      <div
        onMouseDown={onMouseDown}
        className="absolute left-0 top-0 z-10 h-full w-1 cursor-col-resize transition-colors hover:bg-primary/30 active:bg-primary/50"
      />
      {children}
    </div>
  );
}
