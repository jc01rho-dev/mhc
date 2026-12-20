
# Frontend Design Router

Read this file first for any UI work. It routes a request to the right reference files in this directory, holds the `DESIGN.md` gate and the React tooling gate, and hands verification to `/visual-qa`. The reference files carry the design rules; this file decides which to open. The brief, build rules, draft guard, and subtraction step live in the skill's `SKILL.md`; nothing here replaces them.

## The bar

The surface is the deliverable. Correct and tidy is the starting line: the target is what a top-tier product design team would ship, and a render that is clean but visually plain does not pass, whatever the product type. Design stays open for improvement on every pass rather than being decided once and locked. The brief still sets one primary action and a clear priority order, and that hierarchy is what the craft is spent on.

### Where effort goes wrong

The most common failure is spending nearly all attention on build, lint, bundle size, and test gates, then shipping the surface at its floor. Those gates are necessary and say nothing about how the page looks. If the first render only turns up bugs, you are at the **start** of the surface work, not the end: budget the remaining effort for material, colour, depth, and the signature moment.

### Focal object and atmosphere

- **A brand or product hero's focal object reads as a three-dimensional, lit object.** Use a generated bitmap, or CSS/SVG art built with light, shadow, gradient, and depth. Flat geometric shapes standing in for a brand hero are not allowed.
- **The background has depth**: a gradient, a glow, layered light, an atmospheric band, or a real image. Never a single flat fill.
- **Pick the material for the brand.** A dark, glossy brand layers tint, blur, a rim light, sheen, and glow. A bright, playful brand uses gradient fills, soft depth shadows, and a lit focal object. Glass is one option among several; whatever you pick has dimension.
- **Take the mechanisms from `ambience-skill.md`, not from memory**: the atmosphere layer and the headline reveal come from its nearest react-bits pattern and retrofit checklist.

Implementation work loads this ruleset and `../perfection/README.md` together, and both must pass: a beautiful page with a heavy bundle fails, and a perfect score on a generic-looking page fails.

## Two layers, one from each

- **Layer A, taste skills (2 files: `taste-skill.md` and `taste-copywriting.md`):** how to execute and write UI copy. Direction, spacing, motion discipline, anti-slop guardrails, plain factual copy, and responsive verification.
- **Layer B, design systems (153 brand & style files):** what it looks like. Concrete colour, type, and component tokens for named brands (`apple`, `stripe`, `linear.app`, `openai`, `github`, `aside`, …) and aesthetic archetypes (`minimal`, `editorial`, `brutalism`, `warm-editorial`, `trading-terminal`, `premium`, …).

`_INDEX.md` lists all 156 Layer 0/A/B references with mood-to-system mappings and stacking rules; read it when routing is not obvious. Most non-trivial tasks load `taste-skill.md` plus one Layer B design system (and `taste-copywriting.md` whenever copy is authored or revised). For a brand or style outside the bundled set, combine `dribbble.md` + `lazyweb.md` or check the upstream nexu-io/open-design library (https://github.com/nexu-io/open-design); this file keeps routing discipline, the `DESIGN.md` gate, and execution quality.

## Phase 0: Design System Gate (before routing, before any UI code)

Look for `DESIGN.md`, `design-system.md`, or `design-tokens.md` at the project root, then `docs/`, then `src/`.

**It exists: read all of it and follow it.** Every colour, font size, spacing value, and component pattern you produce references a token from it. A token you need and cannot find is added to `DESIGN.md` first, then used. Update it before implementation whenever the work needs a new token, primitive, state, motion rule, accessibility constraint, accepted debt, or fidelity requirement. Never introduce raw hex codes, arbitrary px values, or an ad-hoc component that bypasses the system. A layout or structure change is not covered by the existing file: it gets a `Layout:` line (`SKILL.md` Brief step) before the code.

**It does not exist: read `design-system-architecture.md` for the structure, then take the branch:**

1. **Greenfield, no concrete reference.** Research is a build step with named deliverables, not exploration to budget: run the lanes in parallel (as concurrent subagents via `task`, a `team_*` team, or a `workflow` when the harness offers them) and open `DESIGN.md` with `## 0. Research Log`, one line per lane. A lane with no line did not run; skip a lane only when its tool or network is unavailable, and name the skip there.
   - *Embedded references:* shortlist 2-3 plausible Layer B candidates from `_INDEX.md`, then read `taste-skill.md` and ONE Layer B reference in full, every line (they are 200-500 lines; a sliced read produces the flattened token set this gate exists to prevent). Log the shortlist, the pick, and why.
   - *Dribbble real-world visual inspiration:* read `dribbble.md` FIRST, query by product category + aesthetic mood, open and visually inspect 3-5 top shots via the `browser` skill (never judge from titles alone), and extract concrete visual principles (hierarchy, whitespace rhythm, color balance, surface elevation, card proportions, typography contrast) into `DESIGN.md` tokens — filtering out non-functional eye-candy and never copying proprietary assets.
   - *Lazyweb real-product screens:* read `lazyweb.md` FIRST and run its recipe verbatim; it mints its own anonymous token, so never improvise curl calls against the host. Log the queries, how many screens you actually viewed, and the layout grammar taken, never pixel copies. When the harness has the user's own Mobbin MCP connected, run its `search_screens`, `search_flows`, or `search_sections` in this lane too; never reach Mobbin any other way (`component-catalogs.md` section 2). For every reference keep the product name and URL, write what you saw apart from what you recommend, and treat a recurring pattern as a convention, not proof. If the findings lean on one product, widen the set before you build.
   - *StyleGallery:* read `stylegallery.md`, fetch the pattern whose primary spatial problem matches the screen, write the `Layout:` line, and log the pattern and its scroll owner.
   - *Imagen concept drafts:* generate 2-3 drafts, each seeded with the loaded Layer A + Layer B tokens (palette, type, material); pick the strongest and treat it as the reference-fidelity contract. Log the paths and the pick.

   **Commit a direction** before extracting tokens, in 1-2 sentences: the atmosphere, the signature material, the colour story, the one moment a visitor remembers. For an expressive brief, sketch 2-3 genuinely different directions and take the **boldest** one the loaded references can defend; never average them, the average is the generic default. The reference's distinctive material survives extraction, each decision naming its source: the actual elevation recipe (the layers that make a surface read as glass, not a single blur), a multi-stop perceptual colour ramp (not one hex at varied opacity), explicit display, body, and mono faces, one signature interaction. If your `DESIGN.md` could describe any generic dark SaaS, you flattened the reference; redo it.

   Synthesize the lanes into `DESIGN.md`. Sources are material, not mood labels: extract tokens, layout grammar, component anatomy, interaction states, motion, and taste decisions, then recombine them into project-specific primitives. Inventory the content blocks and give each a job (hook, explain, prove, compare, convert, navigate, retain), then order sections by the visitor's decision path, not by visual symmetry. Never freestyle past the selected references; never copy logos, trademarked assets, or brand-specific copy.
2. **Concrete reference supplied.** For a static image (screenshot, mockup, Figma export, Stitch or imagen output), inspect the image directly and extract its exact tokens, layout geometry, copy, spacing, states, and responsive intent into `DESIGN.md`; for a live site, run `clone-from-url.md`. Then implement reusable primitives against that contract. `/visual-qa` reference-fidelity mode is the finish: pixel comparison plus proof that the code is an extensible design system, not a screenshot-matched one-off.
3. **Existing UI with implicit patterns or components.** Extract the colours, typography, spacing, primitives, states, and motion already in use into `DESIGN.md` before changing UI code.
4. **Existing UI with no `DESIGN.md` and no reusable component layer.** STOP and ask one focused question: preserve the current look with copy-nearby styling, or extract `DESIGN.md` plus reusable components first? Do not silently choose the cheaper path or the larger refactor. With copy-nearby styling the brief and the `Layout:` line live in the change description.

**Small-change rule (nearest sibling).** A small change (a fix, a new control, a restyled component, a copy or spacing change) on a surface with no `DESIGN.md` copies the nearest styled sibling: no extraction, no question, with the brief and any `Layout:` line in the change description. Branches 3 and 4 apply to a new screen or flow. When there is no styled sibling to copy, it is not a small change: take branch 3 or 4.

**Primitive Showcase Gate (required, no exceptions).** No product screen until `DESIGN.md` section 5 names the reusable primitives and their states, and each primitive plus required state passes mobile/tablet/desktop visual QA in a component showcase or equivalent state harness. Skipping it ships ad-hoc-styled screens and re-enters the redesign loop.

`DESIGN.md` is the implementation contract: tokens, type, spacing, primitives, motion, responsive behaviour, accessibility constraints, and accepted debt are named there before code uses them, and verified with real `/visual-qa` evidence. Decisions, evidence, and unresolved debt go to `/review-work` for significant work.

## Phase 0.5: React Dev Tooling Gate (React projects, on by default)

If `react` is in `package.json`, three dev-only tools are installed before any UI implementation, a small change included; the user opts out, not in. Grep the entry file (`app/layout.tsx`, `pages/_document.tsx`, `src/main.tsx`, `src/index.tsx`, `app/root.tsx`) for `react-grab` and `react-scan`, and `package.json` plus the skills directory for `react-doctor`.

Missing: run from the project root, then read `react-dev-tooling-skill.md` for per-framework manual snippets, the `*_DISABLE_REACT_DEVTOOLS` flag pattern, and the production-leak check.

```bash
npx grab@latest init                    # react-grab: UI element -> AI source context
npx react-doctor@latest install         # react-doctor: agent-skill install + static scan
npx react-scan@latest init              # react-scan: render highlighter
```

Present: open the entry file and confirm each tool sits behind `NODE_ENV === 'development'` or `import.meta.env.DEV`; fix the gate before proceeding. Skip only when the project is not React, the user said "no extra dev dependencies", or it is a React library with no entry file (react-doctor's static scan still applies).

## Routing: pick the design system and operating references

Run in order and stack matching mechanics/research files onto `taste-skill.md` + one Layer B design system.

1. **The user named a brand or site** ("make it look like Linear", "Stripe-style buttons", "Aside-style browser agent", a screenshot of a known brand site). Find it under Layer B in `_INDEX.md`, load `<brand>.md` as the token source of truth, and pair it with `taste-skill.md` for execution discipline. A brand not in the index: fall through to step 2 plus `dribbble.md` / `lazyweb.md`.
2. **Ambition, then mood.** Operational (internal tool, dashboard, admin, report, "just make it usable") is the default and takes `taste-skill.md` plus one operational Layer B system (`default.md`, `shadcn.md`, `dashboard.md`, `linear.app.md`, `vercel.md`, or a shortlisted fit from `_INDEX.md`). Expressive only when the brief says so — then map the words to a Layer B style system + optional operating reference:

   | The brief says | Load (with `taste-skill.md`) |
   |---|---|
   | "minimal", "clean", "Notion-like", "Linear-like", "editorial", "boring is good" | `minimal.md`, `clean.md`, `editorial.md`, `warm-editorial.md`, `notion.md`, or `linear.app.md` |
   | "brutalist", "raw", "Swiss", "experimental", "industrial", "anti-design", "unstyled" | `brutalism.md`, `neobrutalism.md`, `nike.md`, or `bugatti.md` |
   | "premium", "luxury", "calm", "elegant", "spa", "boutique", "glossy", "glassy", "liquid glass", "startup-grade", "make it beautiful" | `premium.md`, `luxury.md`, `elegant.md`, `refined.md`, `glassmorphism.md`, or a high-craft brand (`supabase.md`, `linear.app.md`, `vercel.md`, `stripe.md`) |
   | "Awwwards-level", "wow factor", "magnetic", "scroll-triggered", "cinematic", "make it crazy" | `dramatic.md`, `expressive.md`, `storytelling.md`, or `runwayml.md` + `ambience-skill.md` + `dribbble.md` |
3. **Redesign of existing UI** ("fix the design", "this looks bad", "improve the UI", "the spacing is off", an existing screenshot or codebase with a request for visual upgrades). Run `grounding.md` and audit first, then upgrade with `taste-skill.md` (stack a Layer B system and `dribbble.md` if the user wants a fresh visual direction). Fix the before/after cases and capture `before` (`SKILL.md` Brief step) before the first edit. A marketing or landing page also gets a research report before the first edit: gather 3 or more shipped/high-craft examples from the same category (the Dribbble + Lazyweb lanes, the user's Mobbin MCP, or the hero, one content section, and the footer of sites the user admires), then write four parts into the change description (the PR body, or the reply to the user when there is no PR): where the current page reads generic, element by element; the patterns the strongest examples share, each with its product and URL; the direction in one sentence; every change with its reason. When the user is in the loop, show the report and build after they approve it.
4. **Copywriting or microcopy** (hero claims, product descriptions, button labels, errors, empty states, dashboard captions). Stack `taste-copywriting.md` alongside `taste-skill.md`.
5. **Visual inspiration, infographics, diagrams, or mood calibration.** Add `dribbble.md` (browse and visually inspect 3-5 top shots via `browser` skill) alongside `lazyweb.md` and `_INDEX.md`.
6. **App shell, not a scroll-the-page site** (dashboard, settings, inbox, list-detail, split panes, fixed sidebar + scrolling body), or a layout that breaks when content gets long, empty, or unbroken. Add `layout-skill.md` (scroll ownership, the two silently-failing CSS contracts, named primitives, container-vs-viewport, content stress) and fetch the pattern through `stylegallery.md`. Skip for a pure scroll-the-document marketing page.
7. **Interaction or motion** (micro-interactions, transitions, gestures, hover/press/focus feedback, loading/success/error morphs, "make it feel alive"). Add `interaction-skill.md`: nearest beui.dev pattern, real source through its curl recipe, mechanism adapted to `DESIGN.md`.
8. **Ambience, when the brief asks** (animated, shader, particle, or grid background; split, blur, shimmer, typewriter, count-up, scramble, or marquee text; scroll chapters; spotlight, tilt, glare, or glowing-border cards). Add `ambience-skill.md`: nearest react-bits pattern, real source, retrofit checklist. One atmosphere per hero; cursor effects stay quarantined to expressive marketing briefs that explicitly ask for them.

### Stacking

- Pick **one** Layer B design system at a time as the token source of truth (never average two conflicting palettes or type scales).
- `taste-skill.md` is the execution baseline; `taste-copywriting.md` stacks whenever writing or refining copy.
- `layout-skill.md`, `interaction-skill.md`, `ambience-skill.md`, `dribbble.md`, `lazyweb.md`, `stylegallery.md`, and `component-catalogs.md` stack freely: mechanics or research, never conflicting token systems.
- Layer B is orthogonal to Layer A: any design system with `taste-skill.md`. Layer B supplies the tokens; Layer A drives the execution.

## Execution checklist after routing

1. `DESIGN.md` was read or created in Phase 0 (or, under the small-change rule, the styled sibling was copied); the screen brief (`SKILL.md`) is written.
2. Verify dependencies in `package.json`; never assume `framer-motion`, `gsap`, `lucide-react`, or `tailwindcss` (and which version). If missing, output the install command first.
3. Tailwind version lock: v4 uses `@tailwindcss/postcss` or the Vite plugin, never `tailwindcss` in `postcss.config.js`; v3 uses different config syntax. Pick from what is installed.
4. Full-height heroes use `min-h-[100dvh]`, never `h-screen` (iOS Safari jumps).
5. Next.js: motion, state, and portals live in a `'use client'` leaf, never at the page level.
6. Match the project's existing patterns FIRST: CSS Modules stay CSS Modules, styled-components stay styled-components. The references guide style, not infrastructure.
7. Every token traces to `DESIGN.md`; a pattern used 2+ times is documented back into section 5.
8. No emoji anywhere: code, markup, alt text, or visible UI. Icons come from one SVG set.
9. The hero focal object and background follow the focal-object doctrine above: dimensional, lit, never one flat fill.
10. No generic-default drift (expressive briefs): the declared fonts actually load, with no silent fallback to Inter or system fonts; elevated surfaces use the declared multi-layer recipe, not a lone `backdrop-filter: blur`; colour comes from ramp stops, not one tint at varied opacity. Grep the shipped styles for all three before QA.
11. `check-accent-stripes.ts` exits 0 (required) and `check-draft-guard.ts` is clean (the broader `SKILL.md` draft guard) before Phase Final.

## Anti-patterns

- Loading nothing and freestyling: purple-blue gradients, rounded-2xl everywhere, three feature cards, Inter, lorem ipsum. The references exist to prevent this.
- Ignoring the named brand: "Linear-style" that does not match Linear's purple, tight spacing, and mono accents is a routing failure.
- Applying a Layer B verbatim to a project that is not that brand: extract the tokens, apply them to the project's content, never copy logos or trademarked imagery.
- Judging Dribbble or Lazyweb references from titles alone without opening and visually inspecting the rendered screenshots.
- `as any` or `@ts-ignore` to make a borrowed component fit: adapt it cleanly.
- Flattening a lit or layered surface into a single fill to save bytes or time.
- **Coloured edge bars and accent outlines.** A box (card, callout, alert, stat tile, list row, testimonial), rounded or square, never gets a coloured stripe along one side. That includes a thick coloured left border, a Tailwind left-border utility in an accent colour, a coloured pseudo-element bar pinned to one edge, an inset shadow used as a stripe, and a hard-stop gradient or gradient border-image running down one side. A rounded card also never wears an accent-coloured outline 2px or thicker, whether a border or a ring, and an accent underline under a heading, tab, or link is the same tell. It does not matter whether the mark is decoration or a selected/active/focused state. Use a tonal surface, accent-coloured heading or eyebrow text, a leading glyph, or spacing for identity, and alpha washes of one ink or a check glyph for state. Still allowed: keyboard `focus-visible` rings, validation states on inputs, neutral 1px hairlines and dividers, table rules, and a blockquote's neutral rule. `check-accent-stripes.ts` enforces this.

## Phase Final: Design QA (after implementation)

The verification authority is `/visual-qa`, not a checklist here. Run it with the screen brief, the `Layout:` line, the required-content list, and, for a changed surface, the `before` set, so it judges the brief, the layout contract, required content, and the before/after pair alongside its platform-guideline checklist on its full capture matrix. Its loop is bounded (its own step sets the round budget), and the round only counts as passed when its dual-reviewer gate clears on fresh evidence. A concrete reference or clone runs reference-fidelity mode.

Defects and flatness count equally, for every brief, not only expressive ones: a bug-free render that reads generic next to the loaded reference is not done. Within the budget, a flatness finding earns another round just as a defect does. Raise the material layering, give the colour a real perceptual ramp (several stops, OKLCH-style), render the hero's focal object as a lit, dimensional thing (a generated bitmap or real light, shadow, and depth; never flat geometric primitives), and add one signature moment, then re-check.

Report done only when visual QA passed on fresh evidence **and** nothing on the surface is still at minimum-effort quality. If the round budget runs out first, report what is still flat or broken as open debt (and record it in `DESIGN.md` accepted debt only if the user accepts it), never as done.

## Final notes

- References are long (200-500 lines). Load two or three, never ten.
- State in one sentence which files you loaded and why.
- If the user pushes back on a routing choice, switch references without arguing.
- If the request is still unclear after two reads, ask one focused either/or question before loading anything.
