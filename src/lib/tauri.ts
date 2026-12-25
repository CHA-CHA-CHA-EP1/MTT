import { convertFileSrc, invoke } from "@tauri-apps/api/core";

export interface Project {
  id: string;
  name: string;
  created_at: number;
}

export interface Space {
  id: string;
  name: string;
  created_at: number;
  pinned: boolean;
}

export interface Folder {
  id: string;
  space_id: string;
  name: string;
  created_at: number;
}

export interface Job {
  id: string;
  project_id: string;
  space_id?: string | null;
  folder_id?: string | null;
  file_path: string;
  status: "pending" | "running" | "done" | "error" | "cancelled" | "recording";
  whisper_model: string;
  created_at: number;
  recording_window?: string | null;
  error_message?: string | null;
  title?: string | null;
  duration_secs?: number | null;
}

export interface Segment {
  id: number;
  job_id: string;
  idx: number;
  start: number;
  end: number;
  text: string;
  corrected_text: string | null;
  suspect: boolean;
  /** "me" = the local microphone; "s1", "s2", … = a speaker in the captured meeting audio,
   *  "s1+s2" = several people spoke in this line; null/undefined = unknown. */
  speaker?: string | null;
}

/** Display text for a segment's speaker, e.g. "Me", "Speaker 2", "Speaker 1 + 2". */
export function speakerText(speaker?: string | null): string | null {
  if (!speaker) return null;
  if (speaker === "me") return "Me";
  const m = /^s(\d+(?:\+s\d+)*)$/.exec(speaker);
  if (!m) return null;
  return "Speaker " + m[1].replace(/\+s/g, " + ");
}

// Projects
export const createProject = (name: string) =>
  invoke<string>("create_project", { name });

export const listProjects = () =>
  invoke<Project[]>("list_projects");

export const getProject = (id: string) =>
  invoke<Project>("get_project", { id });

export const renameProject = (id: string, name: string) =>
  invoke<void>("rename_project", { id, name });

export const deleteProject = (id: string) =>
  invoke<void>("delete_project", { id });

// Spaces
export const createSpace = (name: string) =>
  invoke<string>("create_space", { name });

export const listSpaces = () =>
  invoke<Space[]>("list_spaces");

export const getSpace = (id: string) =>
  invoke<Space>("get_space", { id });

export const renameSpace = (id: string, name: string) =>
  invoke<void>("rename_space", { id, name });

export const pinSpace = (id: string, pinned: boolean) =>
  invoke<void>("pin_space", { id, pinned });

export const deleteSpace = (id: string) =>
  invoke<void>("delete_space", { id });

// Folders
export const createFolder = (spaceId: string, name: string) =>
  invoke<string>("create_folder", { spaceId, name });

export const listFolders = (spaceId: string) =>
  invoke<Folder[]>("list_folders", { spaceId });

export const renameFolder = (id: string, name: string) =>
  invoke<void>("rename_folder", { id, name });

export const deleteFolder = (id: string) =>
  invoke<void>("delete_folder", { id });

// Jobs
export const initWorker = (whisperModel: string) =>
  invoke<void>("init_worker", { whisperModel });

export const createJob = (projectId: string, filePath: string, whisperModel: string) =>
  invoke<string>("create_job", { projectId, filePath, whisperModel });

export const cancelJob = (id: string) =>
  invoke<void>("cancel_job", { id });

export const retranscribeJob = (id: string, language: string) =>
  invoke<void>("retranscribe_job", { id, language });

export interface LiveStatus {
  job_id: string;
  state: "off" | "live" | "behind" | "finishing" | "refining" | "done";
  enabled: boolean;
  /** Audio recorded so far (end of the last finished chunk), seconds. */
  recorded_secs: number;
  /** Audio the transcriber has completed, seconds. */
  processed_secs: number;
  /** Chunks waiting plus the one in flight. */
  queued: number;
  error: string | null;
}

export const setLiveEnabled = (jobId: string, enabled: boolean, language: string) =>
  invoke<void>("set_live_enabled", { jobId, enabled, language });

export const getLiveStatus = (jobId: string) =>
  invoke<LiveStatus>("get_live_status", { jobId });

export const deleteJob = (id: string) =>
  invoke<void>("delete_job", { id });

export const listJobsByProject = (projectId: string) =>
  invoke<Job[]>("list_jobs_by_project", { projectId });

export const listJobsBySpace = (spaceId: string) =>
  invoke<Job[]>("list_jobs_by_space", { spaceId });

export const moveJobToFolder = (jobId: string, folderId: string | null) =>
  invoke<void>("move_job_to_folder", { jobId, folderId });

export const getJob = (id: string) =>
  invoke<Job>("get_job", { id });

export const renameMeeting = (id: string, title: string | null) =>
  invoke<void>("rename_meeting", { id, title });

export const getJobNotes = (id: string) =>
  invoke<string | null>("get_job_notes", { id });

export const saveJobNotes = (id: string, notes: string) =>
  invoke<void>("save_job_notes", { id, notes });

// Segments
export const getSegments = (jobId: string) =>
  invoke<Segment[]>("get_segments", { jobId });

export const getSegmentsAfterId = (jobId: string, afterId: number) =>
  invoke<Segment[]>("get_segments_after_id", { jobId, afterId });

export const searchSegments = (query: string) =>
  invoke<Segment[]>("search_segments", { query });

export const searchSegmentsInJob = (jobId: string, query: string) =>
  invoke<Segment[]>("search_segments_in_job", { jobId, query });

export interface SearchResult {
  job_id: string;
  space_id: string;
  job_title: string;
  source: "transcript" | "notes";
  snippet: string;
  start: number | null;
}

export const searchInSpace = (spaceId: string, query: string) =>
  invoke<SearchResult[]>("search_in_space", { spaceId, query });

export const searchAllSpaces = (query: string) =>
  invoke<SearchResult[]>("search_all_spaces", { query });

export const updateSegment = (segmentId: number, text: string | null) =>
  invoke<void>("update_segment", { segmentId, text });

// AI Config
export type AiProvider = "anthropic" | "openai" | "custom";

export interface AiConfig {
  provider: AiProvider;
  api_key: string;
  base_url?: string;
  model: string;
  extra_headers?: Record<string, string>;
}

export const PROVIDER_DEFAULTS: Record<AiProvider, { label: string; base_url?: string; model: string }> = {
  anthropic: { label: "Anthropic (Claude)", model: "claude-sonnet-4-6" },
  openai: { label: "OpenAI", model: "gpt-4o" },
  custom: { label: "Custom / LiteLLM", model: "" },
};

export const getAiConfig = () =>
  invoke<AiConfig | null>("get_ai_config");

export const saveAiConfig = (config: AiConfig) =>
  invoke<void>("save_ai_config", { config });

export const listAiModels = (config: AiConfig) =>
  invoke<string[]>("list_ai_models", { config });

export const testAiConnection = (config: AiConfig) =>
  invoke<void>("test_ai_connection", { config });

// Summary config
export interface SummaryConfig {
  prompt: string;
  model: string;
}

export const getSummaryConfig = () =>
  invoke<SummaryConfig>("get_summary_config");

export const saveSummaryConfig = (config: SummaryConfig) =>
  invoke<void>("save_summary_config", { config });

// Summary
export const getJobSummary = (jobId: string) =>
  invoke<string | null>("get_job_summary", { jobId });

export const generateSummary = (jobId: string, prompt: string, model: string) =>
  invoke<void>("generate_summary", { jobId, prompt, model });

export const cancelAiStream = (jobId: string) =>
  invoke<void>("cancel_ai_stream", { jobId });

// Whisper model
export const getWhisperModel = () =>
  invoke<string>("get_whisper_model");

export const saveWhisperModel = (model: string) =>
  invoke<void>("save_whisper_model", { model });

// Transcription engine
export const getTranscriptionEngine = () =>
  invoke<string>("get_transcription_engine");

export const saveTranscriptionEngine = (engine: string) =>
  invoke<void>("save_transcription_engine", { engine });

// Correction
export const correctTranscript = (jobId: string, model: string, instruction: string) =>
  invoke<void>("correct_transcript", { jobId, model, instruction });

// Recording
export interface WindowInfo {
  id: number;
  title: string;
  app: string;
}

export interface MicOptions {
  enabled: boolean;
  /** CoreAudio UID of the chosen microphone; "" = system default. */
  deviceUid: string;
}

export interface AudioInput {
  uid: string;
  name: string;
  is_default: boolean;
}

/** Asks the recorder for connected microphones; the answer arrives as `recorder:audio_inputs`. */
export const listAudioInputs = () => invoke<void>("list_audio_inputs");

/** Switch the microphone of the running recording ("" = system default). */
export const setMicDevice = (id: string, uid: string) =>
  invoke<void>("set_mic_device", { id, uid });

export const listWindows = () =>
  invoke<void>("list_windows");

export const startRecording = (
  spaceId: string,
  windowId: number,
  windowTitle: string,
  whisperModel: string,
  includeMic: boolean,
  micDeviceUid: string,
  source: "window" | "mic" = "window",
) => invoke<string>("start_recording", { spaceId, windowId, windowTitle, whisperModel, includeMic, micDeviceUid, source });

/** Pseudo-window meaning "record the microphone only, no screen capture". */
export const VOICE_ONLY_WINDOW: WindowInfo = { id: 0, title: "Voice recording", app: "Microphone" };

export const stopRecording = (id: string) =>
  invoke<void>("stop_recording", { id });

export const captureWindowScreenshot = (windowId: number) =>
  invoke<void>("capture_window_screenshot", { windowId });

export const toggleMic = (id: string, enabled: boolean) =>
  invoke<void>("toggle_mic", { id, enabled });

export interface StorageInfo {
  path: string;
  size_bytes: number;
}

export const getStorageInfo = () =>
  invoke<StorageInfo>("get_storage_info");

// Chat
export interface ChatMessage { role: "user" | "assistant"; content: string; }

export const chatWithTranscript = (jobId: string, model: string, messages: ChatMessage[]) =>
  invoke<void>("chat_with_transcript", { jobId, model, messages });

export interface PlaybackSource { kind: "file" | "hls"; path: string; has_audio: boolean | null; }

/** URL the webview can load for a playback source. HLS goes through the app's own `mttmedia`
 *  scheme because the built-in asset protocol breaks HLS (wrong content type, 1 MB responses). */
export const playbackUrl = (src: PlaybackSource) =>
  convertFileSrc(src.path, src.kind === "hls" ? "mttmedia" : "asset");

/** Where to play a job's media from. `force` = the player found no audio track: try HLS. */
export const getPlaybackSource = (jobId: string, force = false) =>
  invoke<PlaybackSource>("get_playback_source", { jobId, force });

export const openInDefaultPlayer = (path: string) =>
  invoke<void>("open_in_default_player", { path });

export interface MicExportInfo {
  /** The recording has a separate microphone track. */
  has_mic: boolean;
  /** The microphone picked up sound (not just a muted or silent track). */
  has_audio: boolean;
  /** Path of an already exported copy with the microphone mixed in. */
  exported: string | null;
}
export const micExportInfo = (path: string) =>
  invoke<MicExportInfo>("mic_export_info", { path });

/** Build (or reuse) a copy of the video with the microphone mixed in; returns its path. */
export const exportMixed = (path: string) =>
  invoke<string>("export_mixed", { path });

/** Show the file in Finder, selected in its folder. */
export const revealInFinder = (path: string) =>
  invoke<void>("reveal_in_finder", { path });
