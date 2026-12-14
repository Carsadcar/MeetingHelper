import { useState } from "react"
import { t } from "@shared/i18n"
import { api } from "@/lib/api"
import { useSettings } from "@/lib/hooks"

/**
 * Covers the screen while the user drags out the part to analyze. It never takes focus (the meeting app keeps the
 * keyboard), so it is cancelled with the mouse: a right click, or a click without dragging.
 */
export function AreaWindow() {
  useSettings() // applies the cursor setting here too
  const [drag, setDrag] = useState<{ x: number; y: number; toX: number; toY: number } | null>(null)
  const box = drag && { left: Math.min(drag.x, drag.toX), top: Math.min(drag.y, drag.toY), width: Math.abs(drag.toX - drag.x), height: Math.abs(drag.toY - drag.y) }

  const done = () => {
    setDrag(null)
    if (!box || box.width < 8 || box.height < 8) return void api.invoke("area:cancel")
    // Fractions of the screen: the same whatever the display scaling.
    const { innerWidth: w, innerHeight: h } = window
    void api.invoke("area:done", { x: box.left / w, y: box.top / h, width: box.width / w, height: box.height / h })
  }

  return (
    <div
      className="fixed inset-0 cursor-crosshair select-none"
      // Not fully transparent: Windows passes clicks through pixels that are.
      style={{ background: box ? "rgba(0,0,0,0.01)" : "rgba(0,0,0,0.2)" }}
      onPointerDown={(e) => {
        if (e.button !== 0) return void api.invoke("area:cancel")
        e.currentTarget.setPointerCapture(e.pointerId)
        setDrag({ x: e.clientX, y: e.clientY, toX: e.clientX, toY: e.clientY })
      }}
      onPointerMove={(e) => drag && setDrag({ ...drag, toX: e.clientX, toY: e.clientY })}
      onPointerUp={(e) => e.button === 0 && drag && done()}
      onContextMenu={(e) => e.preventDefault()}
    >
      {box ? (
        <div className="absolute border-2 border-sky-400" style={{ ...box, boxShadow: "0 0 0 100vmax rgba(0,0,0,0.25)" }} />
      ) : (
        <div className="absolute left-1/2 top-6 -translate-x-1/2 rounded-md bg-black/80 px-3 py-1.5 text-[13px] text-white">
          {t("Drag to select an area. Click or right-click to cancel.")}
        </div>
      )}
    </div>
  )
}
