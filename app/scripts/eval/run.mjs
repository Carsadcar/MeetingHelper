// Plays real interview transcripts through the app's chat (chat-eval) and has a second model grade the answers.
// How and why: docs/prompt-testing.md. Every interviewer line is a model request: it spends your limit.
//
//   node app/scripts/eval/run.mjs <out-dir> <transcript.txt>... [--qa <dir>] [--convert-only] [--no-judge]
//
// Env: SIM_MODE, SIM_DOCS, SIM_LENGTH... (see chat_eval.rs); EVAL_PARALLEL (interviews at a time, 1);
// EVAL_ME (regexp of your speaker label, "Кандидат|Candidate"); EVAL_CANDIDATE (who you are, for the judge);
// MEETINGLY_CLAUDE (path to the claude binary).
import { spawn, spawnSync } from "node:child_process"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { fileURLToPath } from "node:url"
import { report } from "./report.mjs"

const tauriDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../src-tauri")
const windows = process.platform === "win32"
// A Claude Code started from inside another one must not inherit its variables.
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(CLAUDE|ANTHROPIC)/i.test(k)))

const args = process.argv.slice(2)
const flag = (name) => args.includes(name) && args.splice(args.indexOf(name), 1).length > 0
const option = (name) => (args.includes(name) ? args.splice(args.indexOf(name), 2)[1] : undefined)
const qaOption = option("--qa")
const convertOnly = flag("--convert-only")
const noJudge = flag("--no-judge")
const [outDir, ...transcripts] = args
if (!outDir || !transcripts.length) {
  console.error("usage: run.mjs <out-dir> <transcript.txt>... [--qa <dir>] [--convert-only] [--no-judge]")
  process.exit(1)
}
fs.mkdirSync(outDir, { recursive: true })

function findClaude() {
  if (env.MEETINGLY_CLAUDE) return env.MEETINGLY_CLAUDE
  const extensions = path.join(os.homedir(), ".vscode", "extensions")
  const found = (fs.existsSync(extensions) ? fs.readdirSync(extensions) : [])
    .filter((d) => d.startsWith("anthropic.claude-code-"))
    .sort((a, b) => b.localeCompare(a, undefined, { numeric: true }))
    .map((d) => path.join(extensions, d, "resources", "native-binary", windows ? "claude.exe" : "claude"))
    .find((p) => fs.existsSync(p))
  if (found) env.MEETINGLY_CLAUDE = found
  return found ?? "claude"
}

/** "[hh:mm:ss] Name:" headers with the speech under them -> scenario steps. */
function convert(file) {
  const me = new RegExp(env.EVAL_ME || "Кандидат|Candidate", "i")
  const chunk = (text, max = 650) => {
    if (text.length <= max) return [text]
    const parts = []
    let current = ""
    for (const sentence of text.match(/[^.!?…]+[.!?…]*\s*/g) || [text]) {
      if (current && (current + sentence).length > max) {
        parts.push(current.trim())
        current = ""
      }
      current += sentence
    }
    if (current.trim()) parts.push(current.trim())
    return parts
  }
  const turns = []
  for (const line of fs.readFileSync(file, "utf8").replace(/^\uFEFF/, "").replace(/\r/g, "").split("\n")) {
    const header = line.match(/^\[(\d\d:\d\d:\d\d)\] (.+):\s*$/)
    if (header) turns.push({ t: header[1], label: header[2], text: "" })
    else if (turns.length) turns[turns.length - 1].text += " " + line
  }
  const steps = []
  for (const turn of turns) {
    const text = turn.text.replace(/\[[^\]]*\]/g, " ").replace(/\s+/g, " ").trim()
    if (!text) continue
    if (me.test(turn.label)) steps.push({ who: "you", text, t: turn.t })
    else for (const part of chunk(text)) steps.push({ who: "them", text: part, t: turn.t })
  }
  return steps
}

function play(binary, scenario, answers, log) {
  return new Promise((done, fail) => {
    const out = fs.openSync(log, "w")
    const child = spawn(binary, [scenario, answers], { env, stdio: ["ignore", out, out] })
    child.on("error", fail)
    child.on("close", (code) => {
      fs.closeSync(out)
      code === 0 ? done() : fail(new Error(`chat-eval exited with ${code}, see ${log}`))
    })
  })
}

/** The graded questions of this interview from <qa>/<name>*.md: blocks "## Вопрос N" with question, answer, grade. */
function questionList(file) {
  const dir = qaOption ?? path.join(path.dirname(file), "qa")
  const name = path.basename(file, ".txt")
  const found = fs.existsSync(dir) && fs.readdirSync(dir).find((f) => f.startsWith(name) && f.endsWith(".md"))
  if (!found) return ""
  const blocks = fs.readFileSync(path.join(dir, found), "utf8").replace(/\r/g, "").split(/\n## /).slice(1)
  return blocks
    .filter((b) => /^Вопрос (\d+)/.test(b))
    .map((b) => {
      const field = (re) => (b.match(re) || [, ""])[1].trim()
      return `Q${b.match(/^Вопрос (\d+)/)[1]} [${field(/Оценка:\*\* (.+)/)}] ${field(/Вопрос:\*\* (.+)/).slice(0, 220)} || candidate: ${field(/Ответ:\*\* (.+)/).slice(0, 260)}`
    })
    .join("\n")
}

const MODES = {
  technical: `"technical questions only": it must answer technical questions and technical-experience questions, and stay silent (null) on organisational talk, small talk, connection checks, statements, and half-finished sentences`,
  questions: `"any question": it must answer every question or task put to the candidate, and stay silent (null) on connection checks, statements, and sentences cut before it is clear what is asked`,
  always: `"every pause": it answers whatever was heard, and stays silent (null) only on a repetition of something it has already answered`
}

const system = () => `You audit an AI assistant that whispers answers to a candidate (${env.EVAL_CANDIDATE || "a software developer"}) during a job interview. The assistant listens to the interviewer. The mode is ${MODES[env.SIM_MODE || "technical"]}.
The assistant's own rules for an answer: correct, concrete and specific; first person as the candidate when the question is about their experience, a plain correct explanation for a pure knowledge question; in the language of the question; never volunteers a weakness ("I haven't done this in production", "only theory"); no preamble, no coaching ("you could say"), no closing question; spoken sentences, no bullets or bold; ordinary questions about 3-5 sentences; questions about experience or projects 4-5 short examples; asked for one thing, one example told fully; code with brief comments; consistent with what it said before.
You get ITEMS. Each has the interviewer's text, the assistant's answer (or null = it stayed silent) and what the candidate really said right after. You may also get the list of questions of this interview with the grade the candidate got (Q-list; a paraphrase, possibly in another language).
Reply with ONLY a JSON array, one object per item, same order: {"i": <item i>, "qa": <number of the matching Q or null>, "should_answer": "yes|no|unclear" (was there a question to the candidate that this mode answers), "correct": "yes|partial|no|n/a" (technical correctness of the answer, n/a for silence), "ideal": "yes|no|n/a" (would a strong candidate say this: complete, precise, the points an interviewer wants), "vs_candidate": "better|similar|worse|n/a" (compared with what the candidate really said and the grade in the Q-list), "language_ok": true|false|null, "rule_issues": [short strings, only real violations], "note": "one short sentence on what is wrong or missing, or why it is good"}.`

function ask(claude, prompt, text) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "judge-"))
  const file = path.join(dir, "system.txt")
  fs.writeFileSync(file, prompt)
  return new Promise((done) => {
    const child = spawn(claude, ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--tools", "", "--no-session-persistence", "--setting-sources", "", "--strict-mcp-config", "--disable-slash-commands", "--model", "sonnet", "--effort", "medium", "--system-prompt-file", file], { cwd: dir, env, stdio: ["pipe", "pipe", "pipe"] })
    let out = ""
    const timer = setTimeout(() => child.kill(), 400000)
    const finish = (result) => {
      clearTimeout(timer)
      try { fs.rmSync(dir, { recursive: true, force: true }) } catch {}
      done(result)
    }
    child.stdout.on("data", (d) => (out += d))
    child.on("error", (e) => finish({ error: e.message }))
    child.on("close", () => {
      for (const line of out.split("\n")) {
        let event
        try { event = JSON.parse(line) } catch { continue }
        if (event.type !== "result") continue
        if (event.is_error) return finish({ error: event.result })
        try { return finish({ rows: JSON.parse(event.result.match(/\[[\s\S]*\]/)[0]) }) } catch { return finish({ error: "unreadable: " + String(event.result).slice(0, 200) }) }
      }
      finish({ error: "no result" })
    })
    child.stdin.end(JSON.stringify({ type: "user", message: { role: "user", content: [{ type: "text", text }] } }) + "\n")
  })
}

/** Audits every answer, and every silence after which the candidate said a lot (a question may have been missed). */
async function judge(claude, steps, answers, questions, out) {
  const rows = answers.filter((r) => r.who)
  const items = []
  for (let i = 0; i < steps.length; i++) {
    const step = steps[i], row = rows[i]
    if (!row || step.who !== "them") continue
    let next = ""
    for (let j = i + 1; j < steps.length && steps[j].who !== "them"; j++) next += " " + steps[j].text
    next = next.trim()
    const answered = row.got === true
    if (answered || next.split(/\s+/).length >= 12) items.push({ i, t: step.t, question: step.text, modelAnswer: answered ? row.answer : null, candidateSaidNext: next.slice(0, 700) })
  }
  const batches = []
  for (let k = 0; k < items.length; k += 12) batches.push(items.slice(k, k + 12))
  const verdicts = []
  let next = 0
  await Promise.all([0, 1, 2].map(async () => {
    while (next < batches.length) {
      const n = next++
      const reply = await ask(claude, system(), `Q-list of this interview:\n${questions || "(none)"}\n\nITEMS:\n${JSON.stringify(batches[n], null, 1)}`)
      if (reply.error) console.log("judge batch", n, "failed:", reply.error)
      else for (const v of reply.rows) verdicts.push({ ...v, ...items.find((x) => x.i === v.i) })
    }
  }))
  verdicts.sort((a, b) => a.i - b.i)
  fs.writeFileSync(out, JSON.stringify(verdicts, null, 1))
  console.log(`judged ${verdicts.length} of ${items.length}: ${path.basename(out)}`)
}

const jobs = transcripts.map((file) => {
  const name = path.basename(file, ".txt")
  const id = name.replace(/[^\p{L}\p{N}-]+/gu, "_")
  const at = (kind) => path.join(outDir, `${id}.${kind}`)
  const steps = convert(file)
  fs.writeFileSync(at("scenario.json"), JSON.stringify({ scenarios: [{ name, steps }] }))
  console.log(`${name}: ${steps.filter((s) => s.who === "them").length} interviewer lines, ${steps.filter((s) => s.who === "you").length} of yours`)
  return { file, at, steps }
})
if (convertOnly) process.exit(0)

const claude = findClaude()
if (spawnSync("cargo", ["build", "--features", "eval", "--bin", "chat-eval"], { cwd: tauriDir, env, stdio: "inherit" }).status !== 0) process.exit(1)
const binary = path.join(tauriDir, "target", "debug", windows ? "chat-eval.exe" : "chat-eval")

let next = 0
const workers = Math.max(1, Number(env.EVAL_PARALLEL) || 1)
await Promise.all(Array.from({ length: workers }, async () => {
  while (next < jobs.length) {
    const job = jobs[next++]
    await play(binary, job.at("scenario.json"), job.at("answers.json"), job.at("log"))
    const answers = JSON.parse(fs.readFileSync(job.at("answers.json"), "utf8"))
    const errors = answers.at(-1)?.errors
    if (errors) {
      // A limit that ran out looks like silence: such a run says nothing about the prompts.
      console.log(`${path.basename(job.file)}: ${errors} failed requests (${answers.at(-1).lastError}), not judged`)
      continue
    }
    console.log(`${path.basename(job.file)}: played, ${answers.filter((r) => r.got).length} answers`)
    if (!noJudge) await judge(claude, job.steps, answers, questionList(job.file), job.at("judge.json"))
  }
}))
report([outDir])
