import { useEffect, useRef, useState } from "react"
import type { Channel, SessionState } from "@shared/types"
import { api, log } from "@/lib/api"
import { startAudioCapture, type AudioCapture, type AudioLevels } from "@/lib/audio"
import { useEvent } from "@/lib/hooks"

const NO_LEVELS: AudioLevels = { microphone: null, system: null }

export interface TranscriptLine {
  text: string
  speaker: number | null
  /** "you" (microphone) / "them" (system audio) when transcribed per channel. */
  channel: Channel | null
}

/** Words still being recognized, per side; both people can be mid-sentence at once. */
export type Interim = Partial<Record<Channel | "other", string>>

/**
 * Captures the microphone / system audio while the session is recording and streams it to
 * the main process. Lives in the panel window, which exists (shown or hidden) for the whole
 * session, so hiding the panel never stops the recording. Changing the source while recording
 * restarts the capture with the new one. `preview` captures both sides outside a session, only for
 * the levels in Settings: with no session recording, the app drops the audio.
 */
export function useAudioCapture(session: SessionState, preview: boolean): { levels: AudioLevels; error: string | null; warnings: string[] } {
  const [levels, setLevels] = useState<AudioLevels>(NO_LEVELS)
  const [error, setError] = useState<string | null>(null)
  const [warnings, setWarnings] = useState<string[]>([])
  const captureRef = useRef<AudioCapture | null>(null)
  // One start at a time: a start that finishes late stops its capture, and must not stop a newer one.
  const starting = useRef<Promise<void>>(Promise.resolve())

  useEffect(() => {
    if (captureRef.current) {
      captureRef.current.stop()
      captureRef.current = null
      setLevels(NO_LEVELS)
    }
    if (session.status !== "recording" && !preview) {
      if (session.status === "idle") setWarnings([])
      return undefined
    }
    let cancelled = false
    starting.current = starting.current.then(() => cancelled ? undefined : startAudioCapture(
      preview ? "both" : session.audioSource,
      session.audioDeviceId,
      (chunk) => void api.invoke("session:audio", chunk).catch(() => {}),
      (l) => setLevels(l)
    )
      .then((capture) => {
        if (cancelled) capture.stop()
        else {
          captureRef.current = capture
          if (preview) return
          setError(null)
          setWarnings(capture.warnings)
        }
      })
      .catch((err: Error) => {
        log("error", "audio", "capture failed", { source: session.audioSource, preview, message: err.message })
        if (preview) return
        setError(err.message)
        void api.invoke("session:pause")
      }))
    return () => {
      cancelled = true
    }
  }, [session.status, session.audioSource, session.audioDeviceId, preview])

  useEffect(() => () => captureRef.current?.stop(), [])
  return { levels, error, warnings }
}

/** The live transcript: one line per finished utterance plus in-progress words per side. */
export function useLiveTranscript(session: SessionState): { lines: TranscriptLine[]; interim: Interim } {
  const [lines, setLines] = useState<TranscriptLine[]>([])
  const [interim, setInterim] = useState<Interim>({})

  useEffect(() => {
    // A session that came back at startup has lines already.
    void api.invoke("session:lines").then((l) => setLines(l.map((x) => ({ text: x.text, speaker: x.speaker ?? null, channel: x.channel ?? null }))))
  }, [])
  // A new session starts with an empty transcript; a finished or stopped one stays on screen until then.
  useEvent("session:reset", () => {
    setLines([])
    setInterim({})
  })
  useEvent("session:transcript", (e) => {
    const side = e.channel ?? "other"
    if (e.isFinal) {
      // One line per finished utterance; the view groups consecutive lines from the same side.
      setLines((prev) => [...prev, { text: e.text, speaker: e.speaker, channel: e.channel ?? null }])
      setInterim((cur) => ({ ...cur, [side]: "" }))
    } else {
      setInterim((cur) => ({ ...cur, [side]: e.text }))
    }
  })
  // The words still being said go when listening stops; the lines stay.
  useEffect(() => {
    if (session.status === "idle") setInterim({})
  }, [session.status])
  return { lines, interim }
}
