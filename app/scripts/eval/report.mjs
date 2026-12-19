// Numbers of the runs made by run.mjs, and what changed between two of them.
//
//   node app/scripts/eval/report.mjs <out-dir>                  one run, a row per interview
//   node app/scripts/eval/report.mjs <before-dir> <after-dir>   the same interviews, before and after a change
import fs from "node:fs"
import path from "node:path"
import { fileURLToPath } from "node:url"

const read = (file) => (fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, "utf8")) : null)
const words = (text) => text.split(/\s+/).filter(Boolean).length

function load(dir) {
  const interviews = {}
  for (const file of fs.readdirSync(dir).filter((f) => f.endsWith(".answers.json")).sort()) {
    const id = file.slice(0, -".answers.json".length)
    const lines = read(path.join(dir, file)).filter((r) => r.who === "them")
    interviews[id] = { lines, verdicts: read(path.join(dir, `${id}.judge.json`)) ?? [] }
  }
  return interviews
}

function stats(list) {
  const lines = list.flatMap((x) => x.lines)
  const verdicts = list.flatMap((x) => x.verdicts)
  const answered = verdicts.filter((v) => v.modelAnswer && !/empty reply/.test(v.modelAnswer))
  const count = (key, value) => answered.filter((v) => v[key] === value).length
  const sizes = lines.filter((l) => l.got).map((l) => words(l.answer)).sort((a, b) => a - b)
  return {
    lines: lines.length,
    answered: sizes.length,
    correct: count("correct", "yes"),
    partial: count("correct", "partial"),
    wrong: count("correct", "no"),
    ideal: count("ideal", "yes"),
    noQuestion: count("should_answer", "no"),
    missed: verdicts.filter((v) => v.should_answer === "yes" && (!v.modelAnswer || /empty reply/.test(v.modelAnswer))).length,
    wrongLang: answered.filter((v) => v.language_ok === false).length,
    better: count("vs_candidate", "better"),
    worse: count("vs_candidate", "worse"),
    median: sizes[sizes.length >> 1] ?? 0,
    over150: sizes.filter((n) => n > 150).length,
    dropped: lines.filter((l) => l.dropped).length
  }
}

export function report([first, second]) {
  const before = load(first)
  if (!second) {
    const rows = Object.fromEntries(Object.entries(before).map(([id, x]) => [id, stats([x])]))
    rows.TOTAL = stats(Object.values(before))
    console.table(rows)
    return
  }
  const after = load(second)
  const common = Object.keys(before).filter((id) => after[id])
  console.log(`${common.length} interview(s) in both`)
  console.table({ before: stats(common.map((id) => before[id])), after: stats(common.map((id) => after[id])) })
  for (const [title, was, is] of [["answered before, silent after", true, false], ["silent before, answered after", false, true]]) {
    console.log(`\n=== ${title}`)
    for (const id of common) {
      after[id].lines.forEach((line, i) => {
        const old = before[id].lines[i]
        if (old && old.got === was && line.got === is) console.log(id, line.t, "|", line.text.slice(-90))
      })
    }
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const dirs = process.argv.slice(2)
  if (dirs.length) report(dirs)
  else console.error("usage: report.mjs <out-dir> [<after-dir>]")
}
