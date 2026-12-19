// Single source of truth for IPC channel names and their signatures.
// Only channels listed here are forwarded; the renderer gets full typing.

import type {
  Channel,
  ChatChunk,
  ChatMessage,
  Meeting,
  ScreenshotResult,
  SessionState,
  OwnKeyInput,
  ClaudeStatus,
  ShotsState,
  Settings,
  SettingsView,
  SuggestionsState,
  TranscriptEvent,
  Utterance,
  WindowKind,
  WindowsState,
  PanelTab
} from "./types"

/** Renderer -> main request/response. */
export interface InvokeMap {
  "settings:get": () => SettingsView
  "settings:update": (patch: Partial<Settings>) => SettingsView

  "windows:state": () => WindowsState
  "windows:show": (kind: WindowKind) => void
  "windows:hide": (kind: WindowKind) => void
  "windows:toggle": (kind: WindowKind) => boolean
  "windows:toggle-all": () => void
  /** Show the panel on a tab; toggle hides it when it is already showing that tab. */
  "panel:show": (tab: PanelTab) => void
  "panel:toggle": (tab: PanelTab) => void
  /** The user switched tabs inside the panel. */
  "panel:set-tab": (tab: PanelTab) => void
  /** Resize the calling window to fit its content. */
  "windows:fit": (size: { width: number; height: number }) => void
  /** Dragging the panel's header moves the toolbar (the panel follows): offsets from where the drag started. */
  "windows:drag": (step: { phase: "start" | "move" | "end"; dx: number; dy: number }) => void
  /** Show the last saved transcript (.txt) in the file manager, or the transcripts folder when there is none. */
  "transcripts:reveal": () => void
  "app:quit": () => void
  /** Reveal the log file in the OS file manager. */
  "app:open-logs": () => void
  /** Write a renderer diagnostic into the app log. */
  "app:log": (entry: { level: "debug" | "info" | "warn" | "error"; scope: string; message: string; data?: unknown }) => void

  "session:state": () => SessionState
  "session:start": () => SessionState
  "session:pause": () => SessionState
  "session:resume": () => SessionState
  /** Stops listening. The session stays as it is (what was said, the chat, the copies); Start goes on with it. */
  "session:stop": () => SessionState
  /** Saves the session as a meeting (again: the same meeting is updated). The report only when asked for. Null when nothing was said. */
  "session:save": (report: boolean) => Meeting | null
  /** A new session: the chat, the transcript, the suggestions and the copies start empty. */
  "session:new": () => void
  /** Whether there is something in the session, and whether it changed since it was saved. */
  "session:dirty": () => { hasContent: boolean; dirty: boolean }
  /** What was said so far, line by line (a session that came back at startup has lines already). */
  "session:lines": () => { text: string; speaker?: number | null; channel?: Channel | null }[]
  "session:audio": (pcm16: ArrayBuffer) => void
  "session:transcript": () => string
  /** The most recent finished utterance, if any. */
  "session:last-utterance": () => Utterance | null

  "chat:history": () => ChatMessage[]
  /** Streams the reply through chat:chunk / chat:message events. */
  "chat:send": (text: string) => void
  /** Answer the last thing heard in the meeting right now, whatever the hands-free setting. */
  "chat:answer-last": () => boolean
  /** Attach a picture the user added (base64 JPEG); it goes with shots:send. */
  "chat:image": (jpeg: string) => void
  "chat:clear": () => void
  "chat:screenshot": (prompt?: string) => ScreenshotResult
  /** Cover the screen to choose a part of it; the choice comes back as area:done and is analyzed like a screenshot. */
  "area:open": () => void
  /** Fractions of the screen. */
  "area:done": (part: { x: number; y: number; width: number; height: number }) => void
  "area:cancel": () => void
  /** Set mode: screenshots are collected and sent together. */
  "shots:state": () => ShotsState
  "shots:mode": (on: boolean) => void
  "shots:send": (text: string) => void
  "shots:clear": () => void

  /** A resume PDF (base64) written out as text by the model. */
  "resume:read": (pdf: string) => string

  "suggestions:state": () => SuggestionsState
  /** Regenerate the suggestions from the conversation now. */
  "suggestions:refresh": () => void
  /** Ask a suggestion (its id) or a quick action (QuickActionId); the answer streams into chat. */
  "suggestions:use": (id: string) => void

  /** The models an OpenAI-compatible endpoint offers (empty key: the saved one, or none). */
  "ownkey:models": (input: OwnKeyInput) => string[]
  /** Check the endpoint, key and model with one tiny request, then use them for every AI request. */
  "ownkey:save": (input: OwnKeyInput) => SettingsView
  "ownkey:clear": () => SettingsView
  /** True once after the tray asked for the own-key form (the panel takes it when it loads). */
  "ownkey:pending": () => boolean
  /** Does the saved ElevenLabs key work now; says the credits left when the key may read them. */
  "eleven:check": () => string
  /** Check and save the ElevenLabs key and turn it on; an empty key removes it. */
  "eleven:save": (key: string) => SettingsView
  /** Claude Code (the Claude plan): is it installed, and signed in. */
  "claude:status": () => ClaudeStatus
  /** Opens Claude Code's own sign-in in the browser and waits for it. */
  "claude:login": () => ClaudeStatus

  /** Rust app only: audio is captured natively; the panel starts and stops it and gets levels (audio:levels). */
  "audio:start": (opts: { source: string; deviceId: string }) => { warnings: string[] }
  "audio:stop": () => void
  "audio:devices": () => { id: string; label: string; isMonitor: boolean }[]

}

/** Main -> renderer push events. */
export interface EventMap {
  "session:state": SessionState
  "session:transcript": TranscriptEvent
  "session:utterance": Utterance
  "windows:state": WindowsState
  "panel:tab": PanelTab
  "settings:changed": SettingsView
  "chat:message": ChatMessage
  "chat:chunk": ChatChunk
  /** A reply that was being written turned out to be a refusal to answer: take it off the screen. */
  "chat:dropped": { id: string }
  "chat:busy": boolean
  "chat:cleared": undefined
  "session:reset": undefined
  "shots:changed": ShotsState
  "suggestions:state": SuggestionsState
  "meetings:changed": undefined
  /** The tray asked for the own-key form. */
  "ownkey:open": undefined
  /** Rust app only: input levels while capturing, 0..1, null for a side not captured. */
  "audio:levels": { microphone: number | null; system: number | null }
}

export type InvokeChannel = keyof InvokeMap
export type EventChannel = keyof EventMap

export const INVOKE_CHANNELS: InvokeChannel[] = [
  "settings:get",
  "settings:update",
  "windows:state",
  "windows:show",
  "windows:hide",
  "windows:toggle",
  "windows:toggle-all",
  "panel:show",
  "panel:toggle",
  "panel:set-tab",
  "windows:fit",
  "windows:drag",
  "transcripts:reveal",
  "app:quit",
  "app:open-logs",
  "app:log",
  "session:state",
  "session:start",
  "session:pause",
  "session:resume",
  "session:stop",
  "session:save",
  "session:new",
  "session:dirty",
  "session:lines",
  "session:audio",
  "session:transcript",
  "session:last-utterance",
  "chat:history",
  "chat:send",
  "chat:answer-last",
  "chat:image",
  "chat:clear",
  "chat:screenshot",
  "area:open",
  "area:done",
  "area:cancel",
  "shots:state",
  "shots:mode",
  "shots:send",
  "shots:clear",
  "resume:read",
  "suggestions:state",
  "suggestions:refresh",
  "suggestions:use",
  "ownkey:models",
  "ownkey:save",
  "ownkey:clear",
  "ownkey:pending",
  "eleven:check",
  "eleven:save",
  "claude:status",
  "claude:login",
  "audio:start",
  "audio:stop",
  "audio:devices"
]

export const EVENT_CHANNELS: EventChannel[] = [
  "session:state",
  "session:transcript",
  "session:utterance",
  "windows:state",
  "panel:tab",
  "settings:changed",
  "chat:message",
  "chat:chunk",
  "chat:dropped",
  "chat:busy",
  "chat:cleared",
  "session:reset",
  "shots:changed",
  "suggestions:state",
  "meetings:changed",
  "audio:levels",
  "ownkey:open"
]

/** Shape exposed on `window.api` by the preload script. */
export interface RendererApi {
  invoke<K extends InvokeChannel>(
    channel: K,
    ...args: Parameters<InvokeMap[K]>
  ): Promise<Awaited<ReturnType<InvokeMap[K]>>>
  on<K extends EventChannel>(channel: K, listener: (payload: EventMap[K]) => void): () => void
  platform: string
}
