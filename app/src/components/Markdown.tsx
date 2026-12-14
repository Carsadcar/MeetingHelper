import { useLayoutEffect, useMemo, useRef } from "react"
import { renderMarkdown } from "@/lib/markdown"
import { drawDiagrams } from "@/lib/diagrams"
import { cn } from "@/lib/utils"

export function Markdown({ text, className }: { text: string; className?: string }) {
  const html = useMemo(() => renderMarkdown(text), [text])
  const ref = useRef<HTMLDivElement>(null)
  // Before the screen is painted, so a diagram already drawn doesn't flash as code while the reply streams on.
  useLayoutEffect(() => {
    if (ref.current) drawDiagrams(ref.current)
  }, [html])
  return <div ref={ref} className={cn("md selectable text-[13px] leading-relaxed text-white/90", className)} dangerouslySetInnerHTML={{ __html: html }} />
}
