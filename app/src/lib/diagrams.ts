/**
 * Draws the \`\`\`mermaid blocks of an answer: flowcharts, sequence and class diagrams, bar, line and pie charts.
 * The library is large, so it is loaded the first time an answer has a diagram. A block it cannot read stays code.
 */
const drawn = new Map<string, string>()
let count = 0

function show(block: Element, svg: string): void {
  const figure = document.createElement("div")
  figure.className = "diagram"
  figure.innerHTML = svg
  // Natural size, so labels stay readable: the library would shrink the drawing to the panel's width.
  const drawing = figure.querySelector("svg")
  const box = drawing?.viewBox.baseVal
  if (drawing && box?.width) {
    drawing.style.maxWidth = "none"
    drawing.setAttribute("width", String(box.width))
    drawing.setAttribute("height", String(box.height))
  }
  block.replaceWith(figure)
}

async function draw(source: string): Promise<string> {
  const mermaid = (await import("mermaid")).default
  // "strict": text from the model can't carry scripts or links into the page.
  mermaid.initialize({ startOnLoad: false, theme: "dark", securityLevel: "strict", suppressErrorRendering: true })
  return (await mermaid.render(`diagram-${++count}`, source)).svg
}

export function drawDiagrams(root: HTMLElement): void {
  for (const block of root.querySelectorAll("pre.mermaid-source")) {
    const source = block.textContent ?? ""
    const done = drawn.get(source)
    if (done) {
      show(block, done)
      continue
    }
    void draw(source)
      .then((svg) => {
        drawn.set(source, svg)
        // The reply may have been re-rendered meanwhile: the next pass takes it from the cache.
        if (block.isConnected) show(block, svg)
        else drawDiagrams(root)
      })
      .catch(() => {})
  }
}
