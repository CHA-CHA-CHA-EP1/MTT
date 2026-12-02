from __future__ import annotations

import os
import subprocess
import tempfile
import threading
import zlib
from collections.abc import Generator

import numpy as np

from corrector import Corrector
from protocol import (
    CancelledMessage,
    ChunkMessage,
    CorrectionMessage,
    DoneMessage,
    ErrorMessage,
    OutgoingMessage,
    Segment,
    TotalMessage,
)

SR = 16_000
MAX_CHUNK = 28 * SR
BATCH_SIZE = 15
_mlx_lock = threading.Lock()
OVERLAP = 3
PATHUMMA_MODEL = "nectec/Pathumma-parakeet-rnnt-th-0.6b"
MIN_SEG_SECS = 3.0
GLOSSARY_TH = "การประชุม, สรุป, รายงาน, โปรเจกต์, ทีม, ผู้จัดการ, นักพัฒนา, ซอฟต์แวร์, แอปพลิเคชัน, ระบบ"
GLOSSARY_EN = "meeting, summary, report, project, team, manager, developer, software, application, system"

def _glossary(language: str) -> str:
    return GLOSSARY_TH if language == "th" else GLOSSARY_EN


# Static Qwen3-ASR context (system-prompt "background knowledge"/hotwords).
# Passed on every chunk of the Qwen path only; Whisper keeps using _glossary().
# Set MTT_QWEN_CONTEXT=off to disable (useful for A/B comparison).
QWEN_CONTEXT = """การประชุมภาษาไทยเรื่อง Solution Architecture ได้แก่ architecture design review, consult, workflow, DevOps และ security ผู้พูดพูดภาษาไทยสลับกับศัพท์เทคนิคภาษาอังกฤษ เช่น "ตัว Lambda จะ trigger มาที่ S3 bucket แล้ว Data Platform ค่อยมา pick up ไฟล์ CSV ไปทำ transform ต่อ" ถอดเสียงภาษาไทยเป็นตัวอักษรไทย และศัพท์เทคนิคเป็นภาษาอังกฤษ

Architecture: solution architecture, architecture design, ARB (Architecture Review Board), ADR, component, microservice, monolith, event-driven, orchestration, orchestrator, engine, workflow, domain service, use case, interim solution, short term, mid term, long term solution, trade-off, decision, impact, enhance, consolidate, centralize, bypass, responsibility, ownership, data owner, source of truth, high availability, scalability, latency, throughput, SLA, RTO, RPO, multi-region, disaster recovery, requirement, key discussion.
Integration and data: API, REST, gRPC, endpoint, webhook, API key, credential, rate limit, transaction per minute, IP whitelist, Kafka, Kinesis, topic, producer, consumer, trigger, outbox pattern, idempotent, race condition, batch, real-time, scheduler, pipeline, transform, CSV, Parquet, Iceberg, Iceberg table, raw data, curated layer, persist, data quality, Data Platform, ETL, S3, bucket, Redis, TTL, PostgreSQL, queue, SQS, SNS.
Cloud and DevOps: AWS, Lambda, EventBridge, ECS, Fargate, EKS, Kubernetes, Docker, VPC, subnet, CIDR, load balancer, Terraform, CI/CD, Airflow, SRE, deployment, rollout, rollback, config, change request, change freeze, observability, monitoring, CloudWatch, Prometheus, Grafana, end of day, EOD, month-end, business day, weekday, weekend.
Security: IAM, role, policy, least privilege, SSO, OAuth, JWT, mTLS, KMS, encryption at rest, encryption in transit, secret, Secrets Manager, WAF, firewall, security group, audit log, compliance, PDPA, zero trust.
Internal system names (often spoken as letters): CCD, DP (Data Platform / Digital Platform), DDP, DPP, DCB (Digital Core Bank), CBS (Core Bank System), Core Banking, CDI, eKYC, KYC Score, Opics, ThaiBMA, Cortex, email gateway, Treasury, Risk, Bond, Mutual Fund."""


def _qwen_context() -> str | None:
    if os.environ.get("MTT_QWEN_CONTEXT", "").lower() in ("off", "0", "false"):
        return None
    return QWEN_CONTEXT


def _leaks_context(text: str) -> bool:
    """True when the model regurgitated the context instead of transcribing.

    Observed on near-silent/noisy clips: with a context set, Qwen3-ASR can emit
    the context text itself. Real speech never reproduces a 30-char run of the
    comma-separated context verbatim.
    """
    t = text.strip()
    if len(t) < 30:
        return False
    return any(t[i : i + 30] in QWEN_CONTEXT for i in range(0, len(t) - 29, 10))


def _ratio(text: str) -> float:
    b = text.encode()
    return len(b) / max(1, len(zlib.compress(b)))


def _pathumma_segments(clip: np.ndarray, pathumma_model) -> list[tuple[float, float]]:
    """Run Pathumma on a clip, return (start, end) pairs in seconds."""
    import glob as _glob
    import soundfile as sf

    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tmp:
        tmp_path = tmp.name
    try:
        sf.write(tmp_path, clip, SR)
        results = pathumma_model.transcribe([tmp_path], timestamps=True, verbose=False)
        hyp = results[0] if results else None
    finally:
        os.unlink(tmp_path)

    if hyp is None:
        return []

    # Extract word-level timestamps if available, otherwise return full chunk
    words = getattr(hyp, "timestamp", None) or getattr(hyp, "words", None)
    if words:
        # Build segments by grouping words with MIN_SEG_SECS merging
        segs: list[tuple[float, float]] = []
        cur_s = words[0][0] if isinstance(words[0], (list, tuple)) else getattr(words[0], "start", 0.0)
        cur_e = words[0][1] if isinstance(words[0], (list, tuple)) else getattr(words[0], "end", 0.0)
        for w in words[1:]:
            ws = w[0] if isinstance(w, (list, tuple)) else getattr(w, "start", cur_e)
            we = w[1] if isinstance(w, (list, tuple)) else getattr(w, "end", cur_e)
            if we - cur_s < MIN_SEG_SECS:
                cur_e = we
            else:
                segs.append((cur_s, cur_e))
                cur_s, cur_e = ws, we
        segs.append((cur_s, cur_e))
        return segs

    # Fallback: single segment covering the whole clip
    return [(0.0, len(clip) / SR)]


def _twopass_chunk(
    clip: np.ndarray,
    offset: float,
    chunk_duration: float,
    qwen3_model,
    language: str,
    pathumma_model=None,
) -> list[Segment]:
    """Pathumma timestamps + Qwen3 text per merged segment."""
    if pathumma_model is not None:
        merged = _pathumma_segments(clip, pathumma_model)
    else:
        # Fallback: single segment from VAD chunk boundaries
        merged = [(0.0, chunk_duration)]

    if not merged:
        return []

    out: list[Segment] = []
    ctx = _qwen_context()
    for seg_start, seg_end in merged:
        sa = int(seg_start * SR)
        sb = min(int(seg_end * SR), len(clip))
        slice_audio = clip[sa:sb]
        if len(slice_audio) < SR // 4:
            continue
        with _mlx_lock:
            q_result = qwen3_model.transcribe(slice_audio, language=language if language != "auto" else None, context=ctx)
        text = q_result.text.strip()
        if _leaks_context(text) or not text:
            continue
        suspect = _ratio(text) > 2.8
        out.append(Segment(
            start=round(offset + seg_start, 2),
            end=round(offset + seg_end, 2),
            text=text,
            suspect=suspect,
        ))
    return out


def transcribe_file(
    file: str,
    job_id: str,
    vad_model,
    whisper_model_path: str,
    corrector: Corrector,
    cancel_event: threading.Event,
    language: str = "th",
    qwen3_model=None,
    chunk_offset_secs: float = 0.0,
    start_idx: int = 0,
    engine: str = "standard",
    pathumma_model=None,
) -> Generator[OutgoingMessage, None, None]:
    tmp_path = None
    try:
        # Decode audio to a temp file so numpy reads directly from disk —
        # avoids holding both the raw subprocess bytes AND the numpy array
        # in memory simultaneously (saves ~50% peak RAM for long recordings).
        with tempfile.NamedTemporaryFile(suffix=".pcm", delete=False) as tmp:
            tmp_path = tmp.name
        subprocess.run(
            ["ffmpeg", "-y", "-v", "error", "-i", file, "-vn", "-ac", "1", "-ar", str(SR), "-f", "f32le", tmp_path],
            check=True,
            stdin=subprocess.DEVNULL,
            timeout=600,
        )
        audio = np.memmap(tmp_path, dtype=np.float32, mode='r')

        import torch
        from silero_vad import get_speech_timestamps
        speech = get_speech_timestamps(
            torch.from_numpy(audio),
            vad_model,
            sampling_rate=SR,
            threshold=0.4,
            min_silence_duration_ms=800,
            speech_pad_ms=300,
        )

        chunks: list[list[int]] = []
        cur: list[int] | None = None
        for s in speech:
            if cur and s["end"] - cur[0] <= MAX_CHUNK:
                cur[1] = s["end"]
            else:
                if cur:
                    chunks.append(cur)
                cur = [s["start"], s["end"]]
                while cur[1] - cur[0] > MAX_CHUNK:
                    chunks.append([cur[0], cur[0] + MAX_CHUNK])
                    cur[0] += MAX_CHUNK
        if cur:
            chunks.append(cur)

        yield TotalMessage(id=job_id, count=len(chunks))

        glossary = _glossary(language)
        # None = auto-detect; "auto" is not a valid mlx_whisper language code
        lang = None if language == "auto" else language
        tail = ""
        seg_count = start_idx
        corrected_up_to = 0

        for i, (a, b) in enumerate(chunks):
            if cancel_event.is_set():
                yield CancelledMessage(id=job_id)
                return

            clip = audio[a:b]
            offset = a / SR
            chunk_duration = (b - a) / SR

            if engine == "twopass" and qwen3_model is not None:
                new_segs = _twopass_chunk(clip, offset, chunk_duration, qwen3_model, language, pathumma_model=pathumma_model)
            elif engine == "pathumma" and pathumma_model is not None:
                import soundfile as sf
                with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tmp:
                    wav_path = tmp.name
                try:
                    sf.write(wav_path, clip, SR)
                    results = pathumma_model.transcribe([wav_path], verbose=False)
                    raw = results[0] if results else None
                finally:
                    os.unlink(wav_path)
                text = (raw.text if hasattr(raw, "text") else str(raw)).strip() if raw else ""
                suspect = _ratio(text) > 2.8 or not text
                new_segs = [Segment(start=round(offset, 2), end=round(offset + chunk_duration, 2), text=text, suspect=suspect)] if text else []
                text = " ".join(s.text for s in new_segs)
                suspect = any(s.suspect for s in new_segs)
            elif qwen3_model is not None:
                with _mlx_lock:
                    result = qwen3_model.transcribe(
                        clip,
                        language=language if language != "auto" else None,
                        context=_qwen_context(),
                    )
                text = result.text.strip()
                if _leaks_context(text):
                    text = ""
                suspect = _ratio(text) > 2.8 or not text
                new_segs = [Segment(start=round(offset, 2), end=round(offset + chunk_duration, 2), text=text, suspect=suspect)] if text else []
            else:
                import mlx_whisper
                prompt = (glossary + " " + tail).strip()
                with _mlx_lock:
                    r = mlx_whisper.transcribe(
                        clip,
                        path_or_hf_repo=whisper_model_path,
                        language=lang,
                        initial_prompt=prompt,
                        condition_on_previous_text=False,
                    )
                text = r["text"].strip()
                suspect = _ratio(text) > 2.8 or not text

                if suspect:
                    with _mlx_lock:
                        r = mlx_whisper.transcribe(
                            clip,
                            path_or_hf_repo=whisper_model_path,
                            language=lang,
                            initial_prompt=glossary,
                            condition_on_previous_text=False,
                            temperature=(0.2, 0.4, 0.6),
                        )
                    text = r["text"].strip()
                    suspect = _ratio(text) > 2.8 or not text

                new_segs = [
                    Segment(
                        start=round(offset + s["start"], 2),
                        end=round(offset + s["end"], 2),
                        text=s["text"].strip(),
                        suspect=suspect,
                    )
                    for s in r["segments"]
                ]

            if not suspect:
                tail = text[-200:]

            if chunk_offset_secs:
                new_segs = [Segment(start=round(s.start + chunk_offset_secs, 2), end=round(s.end + chunk_offset_secs, 2), text=s.text, suspect=s.suspect) for s in new_segs]

            base_idx = seg_count
            seg_count += len(new_segs)

            yield ChunkMessage(id=job_id, index=i, base_idx=base_idx, segments=new_segs)

            # corrector disabled — enable when API key is configured

        yield DoneMessage(id=job_id)

    except subprocess.CalledProcessError as e:
        yield ErrorMessage(id=job_id, message="ffmpeg: " + e.stderr.decode())
    except Exception as e:
        yield ErrorMessage(id=job_id, message=str(e))
    finally:
        if tmp_path and os.path.exists(tmp_path):
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
