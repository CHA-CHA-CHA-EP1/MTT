// The notes editor saves with a debounce. Anything that reads notes from the DB
// (e.g. AI chat) calls flushNotes() first so the line typed a moment ago is included.
let flusher: (() => Promise<void>) | null = null;

export function registerNotesFlush(fn: (() => Promise<void>) | null) {
  flusher = fn;
}

export async function flushNotes() {
  try { await flusher?.(); } catch { /* best effort */ }
}
