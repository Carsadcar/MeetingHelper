import { useState } from "react"
import { Camera, Captions, Crop, EyeOff, FilePlus2, Layers, MessageSquare, Mic, Pause, Play, Power, Save, Settings, Square, X } from "lucide-react"
import { DEFAULT_SHORTCUTS } from "@shared/types"
import { t } from "@shared/i18n"
import { api, shortcutLabel } from "@/lib/api"
import { useElapsed, useFitWindow, useSessionState, useSettings, useShots, useWindowsState } from "@/lib/hooks"
import type { PanelTab } from "@shared/types"
import { Button } from "@/components/ui/button"
import { Dot } from "@/components/ui/badge"
import { cn } from "@/lib/utils"

/** The always-on-top toolbar. Everything else hangs off it. */
export function MainWindow() {
  const ref = useFitWindow<HTMLDivElement>()
  const session = useSessionState()
  const windows = useWindowsState()
  const [settings] = useSettings()
  const set = useShots()
  const KEYS = settings?.shortcuts ?? DEFAULT_SHORTCUTS
  const elapsed = useElapsed(session.startedAt)
  const [error, setError] = useState<string | null>(null)
  // A question the toolbar asks in place of its buttons: about the report, or about saving before a new session.
  // "save": about the report; "new": whether to save before a new session; "newReport": the report, then the new session.
  const [ask, setAsk] = useState<null | "save" | "new" | "newReport">(null)
  const [note, setNote] = useState<string | null>(null)
  const flash = (text: string) => {
    setNote(text)
    setTimeout(() => setNote(null), 3000)
  }
  const run = async (action: () => Promise<unknown>) => {
    try {
      setError(null)
      await action()
    } catch (err) {
      setError((err as Error).message)
      setTimeout(() => setError(null), 6000)
    }
  }

  const listen = () =>
    run(async () => {
      await api.invoke("panel:show", "transcript")
      await api.invoke("session:start")
    })
  // Saving and a new session are the user's to press: listening only listens.
  const save = (report: boolean) =>
    run(async () => {
      setAsk(null)
      const meeting = await api.invoke("session:save", report)
      flash(meeting ? t("Session saved.") : t("Nothing to save yet."))
    })
  const askSave = () =>
    run(async () => {
      const { hasContent } = await api.invoke("session:dirty")
      if (!hasContent) return flash(t("Nothing to save yet."))
      // A report needs the AI, so it is asked about only when there is a key.
      if (settings?.ownKey) setAsk("save")
      else await save(false)
    })
  const askNew = () =>
    run(async () => {
      const { hasContent, dirty } = await api.invoke("session:dirty")
      if (hasContent && dirty) setAsk("new")
      else await api.invoke("session:new")
    })
  // Saving first is the same as the Save button: it asks about the report when there is a key to make one with.
  const newSession = (saveFirst: boolean, report = false) =>
    run(async () => {
      setAsk(null)
      if (saveFirst) await api.invoke("session:save", report)
      await api.invoke("session:new")
    })
  const screenshot = () =>
    run(async () => {
      await api.invoke("panel:show", "answers")
      await api.invoke("chat:screenshot")
    })
  const showing = (tab: PanelTab) => windows.chat && windows.panelTab === tab
  const live = session.status === "recording"
  const paused = session.status === "paused"
  const connecting = session.status === "connecting"

  return (
    <div ref={ref} className="inline-block p-1">
      <div className="glass drag flex h-10 items-center gap-0.5 px-1">
        <Grip />
        <Button variant="ghost" size="icon" onClick={() => api.invoke("windows:toggle-all")} title={t("Hide all windows ({shortcut})", { shortcut: shortcutLabel(KEYS.toggleAll) })}>
          <EyeOff className="h-4 w-4" />
        </Button>

        <Divider />

        {ask ? (
          <div className="flex items-center gap-1.5 px-1 text-xs">
            <span className="text-white/80">{ask === "new" ? t("Save this session first?") : t("Make a report?")}</span>
            {ask === "new" ? (
              <>
                <Button variant="secondary" size="md" onClick={() => (settings?.ownKey ? setAsk("newReport") : void newSession(true))}>
                  {t("Save")}
                </Button>
                <Button variant="ghost" size="md" onClick={() => void newSession(false)}>
                  {t("Don't save")}
                </Button>
              </>
            ) : (
              <>
                <Button variant="secondary" size="md" onClick={() => void (ask === "save" ? save(true) : newSession(true, true))}>
                  {t("With report")}
                </Button>
                <Button variant="ghost" size="md" onClick={() => void (ask === "save" ? save(false) : newSession(true, false))}>
                  {t("No report")}
                </Button>
              </>
            )}
            <Button variant="ghost" size="icon" onClick={() => setAsk(null)} title={t("Cancel")}>
              <X className="h-4 w-4" />
            </Button>
          </div>
        ) : (
          <>
            {session.status === "idle" ? (
              <Button variant="ghost" size="md" onClick={listen} title={t("Start listening ({shortcut})", { shortcut: shortcutLabel(KEYS.listen) })}>
                <Mic className="h-4 w-4" />
                {t("Listen")}
              </Button>
            ) : (
              <div className="flex items-center gap-1">
                {/* The timer doubles as the live-transcript toggle: closing that window must not strand the session. */}
                <Button
                  variant={showing("transcript") ? "secondary" : "ghost"}
                  size="md"
                  className={cn("gap-1.5 text-xs tabular-nums", live ? "text-rose-300" : "text-white/70")}
                  onClick={() => api.invoke("panel:toggle", "transcript")}
                  title={showing("transcript") ? t("Hide the live transcript") : t("Show the live transcript")}
                >
                  <Dot className={cn(live && "animate-pulse bg-rose-400", paused && "bg-amber-400", connecting && "animate-pulse bg-sky-400")} />
                  {elapsed}
                  <Captions className="h-4 w-4 opacity-80" />
                </Button>
                {live && (
                  <Button variant="ghost" size="icon" onClick={() => run(() => api.invoke("session:pause"))} title={t("Pause")}>
                    <Pause className="h-4 w-4" />
                  </Button>
                )}
                {paused && (
                  <Button variant="ghost" size="icon" onClick={() => run(() => api.invoke("session:resume"))} title={t("Resume")}>
                    <Play className="h-4 w-4" />
                  </Button>
                )}
                <Button variant="ghost" size="icon" onClick={() => run(() => api.invoke("session:stop"))} title={t("Stop listening")}>
                  <Square className="h-4 w-4" />
                </Button>
              </div>
            )}
            <Button variant="ghost" size="icon" className="text-emerald-300 hover:text-emerald-200" onClick={() => void askSave()} title={t("Save session")}>
              <Save className="h-4 w-4" />
            </Button>
            <Button variant="ghost" size="icon" onClick={() => void askNew()} title={t("New session")}>
              <FilePlus2 className="h-4 w-4" />
            </Button>
          </>
        )}

        <Divider />

        <Button variant={showing("answers") ? "secondary" : "ghost"} size="icon" onClick={() => api.invoke("panel:toggle", "answers")} title={t("Answers and chat ({shortcut})", { shortcut: shortcutLabel(KEYS.chat) })}>
          <MessageSquare className="h-4 w-4" />
        </Button>
        <Button variant="ghost" size="icon" onClick={screenshot} title={t("Analyze screen ({shortcut})", { shortcut: shortcutLabel(KEYS.screenshot) })}>
          <Camera className="h-4 w-4" />
        </Button>
        <Button variant="ghost" size="icon" onClick={() => run(() => api.invoke("area:open"))} title={t("Analyze part of the screen")}>
          <Crop className="h-4 w-4" />
        </Button>
        <Button
          variant={set.on ? "secondary" : "ghost"}
          size="icon"
          className="relative"
          onClick={() =>
            run(async () => {
              // The panel shows the set and its Send button.
              if (!set.on) await api.invoke("panel:show", "answers")
              await api.invoke("shots:mode", !set.on)
            })
          }
          title={set.on ? t("Leave set mode") : t("Set mode: collect several screenshots and send them together")}
        >
          <Layers className="h-4 w-4" />
          {set.on && <span className="absolute right-0.5 top-0.5 text-[9px] font-semibold text-sky-300">{set.count}</span>}
        </Button>
        {/* Settings for the next meeting open in the panel. */}
        <Button variant={showing("settings") ? "secondary" : "ghost"} size="icon" onClick={() => api.invoke("panel:toggle", "settings")} title={t("Settings")}>
          <Settings className="h-4 w-4" />
        </Button>
        <Divider />

        <Button variant="ghost" size="icon" className="text-rose-300/80 hover:text-rose-300" onClick={() => api.invoke("app:quit")} title={t("Quit Meetingly")}>
          <Power className="h-4 w-4" />
        </Button>
        <Grip />
      </div>
      {(error || note || session.notice) && (
        <div className="mt-1 max-w-[520px] truncate rounded-md bg-black/80 px-3 py-1 text-xs text-amber-200">{error ?? note ?? session.notice}</div>
      )}
    </div>
  )
}

/** A faint handle at each end of the toolbar: a spot to drag it by that is never a button. */
function Grip() {
  return (
    <span aria-hidden className="grid h-6 w-3 shrink-0 grid-cols-2 content-center justify-items-center gap-y-[3px] opacity-25">
      {[0, 1, 2, 3, 4, 5].map((i) => (
        <i key={i} className="block h-[2px] w-[2px] rounded-full bg-white" />
      ))}
    </span>
  )
}

function Divider() {
  return <span className="mx-0.5 h-4 w-px bg-white/15" />
}
