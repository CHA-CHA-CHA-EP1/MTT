import { create } from "zustand";
import type { ChatMessage } from "@/lib/tauri";

interface ChatStore {
  /** Conversation per meeting, so closing the panel or switching meetings doesn't lose it. */
  byJob: Record<string, ChatMessage[]>;
  update: (jobId: string, fn: (prev: ChatMessage[]) => ChatMessage[]) => void;
}

const EMPTY: ChatMessage[] = [];

export const useChatStore = create<ChatStore>((set) => ({
  byJob: {},
  update: (jobId, fn) =>
    set((s) => ({ byJob: { ...s.byJob, [jobId]: fn(s.byJob[jobId] ?? EMPTY) } })),
}));

export const useChatMessages = (jobId: string) =>
  useChatStore((s) => s.byJob[jobId] ?? EMPTY);
