# Contributing

Thanks for helping make Meetingly better.

## Setup

```bash
cd app
npm install
npm run fetch:asr   # speech engine for your platform
npm run dev
```

## Before you open a pull request

- `npm run typecheck` and `npm test` pass in `app/`.
- Keep changes focused: one fix or feature per pull request.
- Match the style around your change. State lives in the Rust process; windows only call `window.api`.
- Never commit keys or tokens. The app talks straight to the user's own
  endpoint with a key kept encrypted on their computer.

## Project layout

- `app/src-tauri/` Rust process: transcription, chat, suggestions, meetings, windows, IPC
- `app/src/` renderer: the toolbar and the panel
- `app/shared/` types and the typed IPC contract
