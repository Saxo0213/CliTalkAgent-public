# CliTalkAgent Design System — MASTER

> The single source of truth for UI styling. Category: **data-dense developer
> dashboard**; style: **Swiss / minimal / accessible**. The implementation is
> `web/app.css` `:root` — this doc governs it; do NOT invent new ad-hoc colors.

## 1. Tokens (canonical — already in app.css `:root`, light + dark)

- **Surfaces**: `--bg-0` (app) → `--bg-1` (panel) → `--bg-2` (card/raised) →
  `--bg-3` (inset). Borders: `--border`, `--border-strong`, `--border-soft`.
- **Text**: `--text-0` (primary) → `--text-1` → `--text-2` → `--text-3` (muted).
- **Accent**: `--accent` (#3b7df0) + `--accent-soft`. **Providers**: `--claude`,
  `--codex`.
- **Status** (use semantically, never raw hex): `--ok`/`--ok-soft` (connected,
  success), `--warn`/`--warn-soft` (needs attention, restart-required),
  `--err`/`--err-soft` (failed, disconnected), `--think`/`--think-soft`,
  `--tool` (tool activity).
- **Shape**: radii `--r-lg` (14px cards/modals), `--r-sm` (6px inputs/buttons);
  shadows `--shadow-sm`, `--shadow-md`. **Mono**: `--font-mono` (terminal/code only).

**Rule**: any new color must map to an existing token. If a genuinely new token is
needed, add it to BOTH light and dark `:root` blocks (never a bare hex in a rule).

## 2. Acceptance checklist (pre-delivery gate — every UI PR must pass)

- [ ] No emoji-as-icon — use inline SVG (Heroicons/Lucide style), `currentColor`.
- [ ] `cursor: pointer` on every clickable; disabled = `not-allowed` + dimmed.
- [ ] Hover + focus states with `transition` 150–300ms.
- [ ] Visible **focus ring** for keyboard nav (`:focus-visible`, `--accent`).
- [ ] Text contrast ≥ 4.5:1 (light AND dark).
- [ ] `@media (prefers-reduced-motion: reduce)` neutralizes transitions.
- [ ] Responsive sanity at 768 / 1024 / 1440 (the app is desktop-first; modals
      must not overflow at 768).
- [ ] Works in both themes (the app toggles `:root` dark).

## 3. Component vocabulary (for the settings/tools/db overhaul)

- **Tabs** (settings shell): horizontal tab strip; active = `--text-0` +
  `--accent` underline; inactive = `--text-2`; remembers last tab. Panel below.
- **Status pill**: small rounded chip, `--ok-soft`/`--warn-soft`/`--err-soft`
  bg + matching text; dot + label ("Connected" / "Needs login" / "Error").
- **Card** (`settings-section`): `--bg-2`, `--border`, `--r-lg`, `--shadow-sm`;
  `<h3>` title in `--text-1`; body rows.
- **Input / select**: `--bg-1`, `--border` → `--border-strong` on focus,
  `--r-sm`; label `--text-2`; inline validation message in `--err`.
- **Button**: primary = `--accent` bg / white text; secondary = `--bg-3` /
  `--text-1`; danger = `--err`. One consistent label set (Save / Cancel / Test).
- **Dirty-state + restart banner**: a sticky bar — unsaved changes (`--warn-soft`)
  / restart-required (`--warn` with a Restart button). Persists across close/open.
- **Scope tooltip** (DB view): a label/tooltip stating the data shown is "your
  (operator) memory + shared", not the whole table.

## 4. Anti-patterns (reject in review)

- Bright/neon colors, gradients-for-decoration, emoji icons, raw hex in rules,
  modal-in-modal where a tab/section would do, silent saves (always confirm /
  show dirty state), opaque async (login/test must show status).
