# Weftra Studio

The browser interface of Weftra: flow editor, component palette, playground, run log, settings,
knowledge bases and admin. React 19, TypeScript, React Flow, Zustand and TanStack Query, with hand
written CSS. It talks only to the Weftra server on the same origin.

```bash
npm ci
npm run dev        # http://localhost:3000, proxies /api to http://127.0.0.1:7860
npm test           # unit tests (vitest)
npm run build      # type check + production build into dist/
```

The server serves the build with `--static-dir weftra/web/dist`.
