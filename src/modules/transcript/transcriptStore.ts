import { create } from "zustand";
import type { Segment } from "@/lib/tauri";
import * as api from "@/lib/tauri";

interface TranscriptStore {
  segments: Segment[];
  activeJobId: string | null;
  activeIdx: number;
  loading: boolean;
  load: (jobId: string) => Promise<void>;
  reload: () => Promise<void>;
  appendNewSegments: () => Promise<void>;
  clearSegments: () => void;
  setCurrentTime: (t: number) => void;
  applyCorrection: (startIdx: number, texts: string[]) => void;
}

export const useTranscriptStore = create<TranscriptStore>((set, get) => ({
  segments: [],
  activeJobId: null,
  activeIdx: -1,
  loading: false,

  load: async (jobId) => {
    set({ loading: true, activeJobId: jobId, activeIdx: -1 });
    const segments = await api.getSegments(jobId);
    set({ segments, loading: false });
  },

  reload: async () => {
    const { activeJobId } = get();
    if (!activeJobId) return;
    const segments = await api.getSegments(activeJobId);
    set({ segments });
  },

  clearSegments: () => set({ segments: [], activeIdx: -1 }),

  // Fetch only segments added after the last known row id — avoids re-fetching
  // the full list on every live recording chunk event.
  appendNewSegments: async () => {
    const { activeJobId, segments } = get();
    if (!activeJobId) return;
    const lastId = segments.reduce((m, s) => Math.max(m, s.id), 0);
    const newSegs = await api.getSegmentsAfterId(activeJobId, lastId);
    if (newSegs.length > 0) {
      // Concurrent calls can read the same cursor; drop rows already appended.
      set((s) => {
        const seen = new Set(s.segments.map((x) => x.id));
        const fresh = newSegs.filter((x) => !seen.has(x.id));
        return fresh.length ? { segments: [...s.segments, ...fresh] } : s;
      });
    }
  },

  // Only update store state when active segment boundary is crossed,
  // not on every timeupdate tick — prevents full list re-render during playback.
  setCurrentTime: (t) => {
    const { segments, activeIdx } = get();
    const newIdx = segments.findIndex((s) => t >= s.start && t < s.end);
    if (newIdx !== activeIdx) set({ activeIdx: newIdx });
  },

  applyCorrection: (startIdx, texts) => {
    set((s) => ({
      segments: s.segments.map((seg) => {
        const offset = seg.idx - startIdx;
        if (offset >= 0 && offset < texts.length)
          return { ...seg, corrected_text: texts[offset] };
        return seg;
      }),
    }));
  },
}));
