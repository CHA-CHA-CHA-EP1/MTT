<h1 align="center">mtt</h1>

<p align="center">
  <b>Meet-to-Text</b> — record a meeting window, watch the transcript appear as people talk,<br>
  and turn it into notes and summaries. Transcription runs on your Mac.
</p>

<p align="center">
  <img src="docs/media/hero.gif" alt="mtt recording a meeting with a live transcript next to it" width="860">
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#what-you-can-do">What you can do</a> ·
  <a href="#good-to-know">Good to know</a> ·
  <a href="TECHNICAL.md">Technical docs</a>
</p>

---

## What you can do

### Record any window

Pick the meeting window (Meet, Zoom, Teams, a browser tab, anything on screen), check the
preview, optionally add your microphone, and start. Level meters show that sound is really being
captured.

<p align="center"><img src="docs/media/record-window.gif" alt="Choosing a window, previewing it and starting a recording" width="760"></p>

### Read the transcript while the meeting is still going

Turn on **Live** and text appears within about half a minute of being spoken. Sentences are kept
together, not cut at arbitrary points. Switch Live on late and it catches up on everything
you've already recorded. Open another meeting or your notes and it keeps working in the
background.

<p align="center"><img src="docs/media/live-transcript.gif" alt="Live transcript filling in while recording, with progress shown on the Live button" width="760"></p>

### A polished transcript when you stop

When you stop, mtt transcribes the full recording again with the whole conversation in view,
including your microphone, and swaps it in for the live draft. **Anything you edited by hand is
kept.**

<p align="center"><img src="docs/media/refine.gif" alt="After stopping: 'Refining transcript…' then the improved transcript appears" width="760"></p>

### Watch, read and jump around

Play the video next to the transcript. The current line follows playback; click any line to jump
there. Captions can be overlaid on the video in three sizes, the video can be zoomed and panned,
and the whole transcript (or just an SRT) can be copied in one click.

<p align="center"><img src="docs/media/player-sync.gif" alt="Video player synced with the transcript, captions on, clicking a line to seek" width="760"></p>

### Fix mistakes in place

Hover over a line and click the pencil to correct it. Corrections are searchable, show up in captions and summaries,
and survive the polish pass.

<p align="center"><img src="docs/media/edit-segment.gif" alt="Clicking the pencil on a transcript line, typing a correction and saving" width="760"></p>

### Search everything

Press <kbd>⌘</kbd> <kbd>K</kbd> to search all your meetings, or search inside the one you're
reading. Click a result to land on that moment in the video.

<p align="center"><img src="docs/media/search.gif" alt="Command-K search across meetings and jumping to a result" width="760"></p>

### Take notes beside the transcript

A notes editor sits next to every meeting. Type `/ts` to drop in a timestamp of the current moment
(click it later to jump back to that point in the video), and switch on Vim mode if you like it.

<p align="center"><img src="docs/media/notes.gif" alt="Writing notes with a slash command and inserting a timestamp" width="760"></p>

### Summaries, clean-ups and questions (optional AI)

Bring your own key (Anthropic, OpenAI, or any OpenAI-compatible service such as a company
gateway) and you can:

| | |
|---|---|
| **Summarize** | Streaming summary using a preset or your own prompt, saved with the meeting |
| **Improve text** | Fix transcription mistakes across the whole transcript; your own edits are never overwritten |
| **Chat** | Ask questions about the meeting and get answers as they stream in |

<p align="center"><img src="docs/media/ai.gif" alt="Generating a summary and asking a question about the meeting" width="760"></p>

### Keep it organized

Workspaces, folders and meetings in a sidebar tree. Double-click to rename. Light and dark
themes.

<p align="center"><img src="docs/media/organize.png" alt="Sidebar with workspaces, folders and meetings, in light and dark themes" width="760"></p>

---

## Install

**You need:** a Mac with Apple Silicon (macOS 13 or later; macOS 15 or later records video, older
versions record audio only) and `ffmpeg`:

```bash
brew install ffmpeg
```

1. Download the latest `mtt_x.x.x.dmg` from [Releases](../../releases).
2. Open it and drag **mtt** into Applications.
3. Run this once in Terminal so macOS lets the app open:
   ```bash
   xattr -cr /Applications/mtt.app
   ```
4. Open mtt and allow **Screen Recording** (and **Microphone**, if you want to record yourself).
5. *(Optional)* Open Settings ⚙️ to connect an AI provider for summaries, text clean-up and chat.

The first time you transcribe, mtt downloads its speech model (about 2.4 GB), so you need to be
online once. After that, transcription works offline.

---

## Good to know

- **Private by default.** Your recordings and transcripts stay on your Mac. Transcript text is
  sent only to the AI provider *you* configure, and only when you use an AI feature.
- **Built for Thai meetings**, including English words mixed in. It uses a Thai speech model
  (Pathumma), so other languages are not a goal at the moment.
- **Crash-safe.** If the app closes while you're recording, it recovers the audio on the next
  launch and you can re-transcribe it.
- **Video needs macOS 15+.** On macOS 13 and 14 you still get the audio and the transcript.
- **Export** is copy-to-clipboard (transcript or SRT) for now.

---

## For developers

Architecture, data flow, the live-transcription design, development setup and the release
process are in [TECHNICAL.md](TECHNICAL.md).
