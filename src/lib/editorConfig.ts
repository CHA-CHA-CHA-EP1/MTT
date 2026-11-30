import { create } from "zustand";
import { persist } from "zustand/middleware";

export const NOTES_FONT_MIN = 10;
export const NOTES_FONT_MAX = 24;
export const NOTES_FONT_DEFAULT = 13;

interface EditorStore {
  vimMode: boolean;
  setVimMode: (v: boolean) => void;
  notesFontSize: number;
  setNotesFontSize: (px: number) => void;
}

export const useEditorStore = create<EditorStore>()(
  persist(
    (set) => ({
      vimMode: false,
      setVimMode: (vimMode) => set({ vimMode }),
      notesFontSize: NOTES_FONT_DEFAULT,
      setNotesFontSize: (px) =>
        set({ notesFontSize: Math.min(NOTES_FONT_MAX, Math.max(NOTES_FONT_MIN, Math.round(px))) }),
    }),
    { name: "mtt-editor" }
  )
);
