# Theme inventory (dim-map-builder)

Where the Map Editor's page uses colors and other themed values, before Desktop's theme overhaul. Classes:

- **a**: already reads a Desktop theme token (named).
- **b**: hardcoded, should come from the theme (proposed token).
- **c**: legitimately fixed (data colors, brand, images, the agent's screenshots).

Paths are under `frontend/` unless they start with `docs/` or the repo root. Most of the page is
[dimos-react](https://github.com/dimensionalOS/dimos-react) (v0.3.14) components (TopBar, Segmented, Fab, Panel, Card,
Modal, Badge, Alert, Button, Toolbar, Scene3D, SceneControls, SceneStats, toasts...): those read Desktop's tokens
inside dimos-react and are inventoried there, not here. Below are the app's own values, plus the `tone`/`variant`
choices it passes to dimos-react (those pick a token: `info` → `--info`, `warn` → `--warn`, `danger` → `--danger`,
`ok` → `--ok`, `primary` → `--primary`).

Found along the way: `--dr-primary`, `--dr-bg`, `--dr-text` (styles.css) and `--surface-2` (ReadOnlyAlert) are not
defined by Desktop's `/theme.css` or by dimos-react, so their fallbacks always win. dimos-react's 3D view also reads
`--scene-floor`, `--scene-wall`, `--scene-wall-rim`, which `/theme.css` does not define.

## Page shell (index.html, styles.css)

| Value | Where | Class | Token |
|---|---|---|---|
| first-paint page color `var(--bg, #05070d)`, `color-scheme: dark` | index.html:9-10 | a | `--bg` (fallback = Portal's bg, off Desktop) |
| 2D pane backdrop `var(--scene-bg, var(--bg))` | src/styles.css:8 | a | `--scene-bg` |
| 2D pane's left edge `box-shadow: -1px 0 0 var(--border)` | src/styles.css:9 | a | `--border` |
| split divider hover stripe `linear-gradient(... var(--primary) ...)` | src/styles.css:14 | a | `--primary` |
| minimap frame `border-radius: var(--radius-lg)`, `border: 1px solid var(--border)` | src/styles.css:18 | a | `--radius-lg`, `--border` |
| drop overlay border `var(--dr-primary, #4c8dff)` (undefined var) | src/styles.css:28 | b | `--primary` |
| drop overlay `border-radius: 14px` | src/styles.css:29 | b | `--radius-xl` |
| drop overlay scrim `color-mix(var(--dr-bg, #000) 70%, transparent)` (undefined var) | src/styles.css:30 | b | `--scrim` |
| drop overlay text `var(--dr-text, #fff)` (undefined var) | src/styles.css:31 | b | `--fg` |
| app icon (radial tile #0f2e12→#07070f, glyph #e8ff7a→#2ee87a, white sheen/rim/scanlines, #fffaf0 core) | icon.svg, public/icon.svg | c | brand (P3: icon.* vars) |

## Top bar (App.tsx)

| Value | Where | Class | Token |
|---|---|---|---|
| Save button `variant` primary when unsaved, default when saved | src/App.tsx:80 | a | `--primary` |
| Uploads button `variant="danger"` when one failed, info `Badge` count, warn icon | src/App.tsx:103, 115 | a | `--danger`, `--info` |
| ShareMenu button, Menu (dimos-react) | src/ui/SharePanel.tsx:10-19 | a | dimos-react |

## Orbs, hints, alerts over the view (App.tsx)

| Value | Where | Class | Token |
|---|---|---|---|
| Generate orb `tone="info"`, Slicer orb `tone="warn"` | src/App.tsx:156, 166 | a | `--info`, `--warn` |
| "Recommended: slice your map" `Badge tone="warn"` | src/App.tsx:181 | a | `--warn` |
| backend-down `Alert tone="danger"` | src/App.tsx:246 | a | `--danger` |
| edit palette (`Toolbar floating vertical`), tool `Panel glass` | src/App.tsx:191, 205 | a | dimos-react |

## 3D view (core/scene.ts, core/colors.ts; on dimos-react's Scene3D)

| Value | Where | Class | Token |
|---|---|---|---|
| scene background, grid, view cube, labels' chips | dimos-react Scene3D | a | `--scene-bg`, `--scene-grid`, `--scene-grid-major` (dimos-react) |
| voxel colors: repeating palette / ramps by height (`DEFAULT_PALETTE`, `GRADIENTS`) | src/ui/context.ts:75, scene.ts:322 | c | data (height) |
| raw scans: the other palette, by height | src/core/scene.ts:259 | c | data |
| annotation: yours `#7af0a8` | src/core/colors.ts:5 (scene.ts:32) | c | data (same in every skin on purpose: the agent's screenshots); could be `--cat-*` |
| annotation: the agent's `#7fc8f8` | src/core/colors.ts:7 (scene.ts:33) | c | data |
| annotation: selected / crop / straighten band `#ffd166` | src/core/colors.ts:9 (scene.ts:34) | c | data |
| annotation: removal / no-go / erasing `#ff5f6d` (cleanup preview voxels) | src/core/colors.ts:11 (scene.ts:35, 310) | c | data |
| x-ray voxels `#5fd0ff` at opacity 0.09 | src/core/colors.ts:13, scene.ts:933 | c | data |
| named locations `#ffd166` (the Controller's label color) | src/core/scene.ts:37, 417 | c | data |
| corrected path `0xff3df2`, width 3 | src/core/scene.ts:162 | c | data |
| raw path `0x8a94a6` at opacity 0.7 | src/core/scene.ts:163 | b | `--muted-fg` |
| loop closures `0xffb454` | src/core/scene.ts:164 | c | data |
| region box lines `0xffd166` | src/core/scene.ts:166 | c | data (= selected) |
| plane annotation fill opacity 0.28 | src/core/scene.ts:396 | c | data |
| agent capture background `#06090f` | src/core/scene.ts:1093 | c | the agent's screenshot (skin-independent) |
| capture overlay grid `rgba(255,95,109,.85)` / `rgba(122,240,168,.45/.18)`, text `rgba(216,230,244,.85/.9)`, axes `#ff5f6d #7af0a8 #7fc8f8`, items `#ffd166`, `12px ui-monospace` | src/core/scene.ts:1120-1177 | c | the agent's screenshot |

## 2D plan and minimap (ui/View2D.tsx, core/slice.ts)

| Value | Where | Class | Token |
|---|---|---|---|
| plan look by skin darkness (`useTheme().dark`) → `setPlanTheme` | src/ui/View2D.tsx:137-140 | a | `color-scheme` (dark/light) |
| dark plan: floor `rgb(21,33,50)`, wall rim `rgb(130,212,255)`, wall body `rgb(38,78,122)`, glow `rgba(80,170,255,.45)` 2 cells, grid `rgba(140,180,230,.07)`, grid text `rgba(140,180,230,.5)` | src/core/slice.ts:193-201 | b | `--scene-floor`, `--scene-wall-rim`, `--scene-wall` (dimos-react reads these; /theme.css lacks them), `--scene-grid`, `--glow-accent` |
| light plan: floor `rgb(234,233,226)`, rim `rgb(41,60,228)`, body `rgb(168,178,238)`, grid `rgba(32,33,31,.08)`, text `rgba(32,33,31,.5)` | src/core/slice.ts:203-209 | b | same tokens, light skins |
| "Generate the map first." placeholder `#6c778c`, `13px ui-monospace` | src/ui/View2D.tsx:276-277 | b | `--muted-fg`, `--mono` |
| grid labels `10px ui-monospace` | src/ui/View2D.tsx:325 | b | `--mono` |
| floor heights overlay: turbo ramp, alpha 0.85 | src/core/slice.ts:307, View2D.tsx:316 | c | data |
| floor heights legend `gradientCss("turbo")` | src/ui/View2D.tsx:1025 | c | data |
| label chip `rgba(6,9,15,.72)`, `600 12px ui-monospace` | src/ui/View2D.tsx:354, 361 | b | `--hud` (or `--scrim`), `--mono` |
| areas by kind: no-go `#ff5f6d`, zone `#7fc8f8`, slow `#ffd166`, other `#7af0a8` | src/ui/View2D.tsx:18, 415 | c | data |
| polygons (prisms) `#7af0a8` / agent `#7fc8f8` / selected `#ffd166` | src/ui/View2D.tsx:19, 26, 421 | c | data |
| outline fill = color + alpha `38` (22%), dashed `[6,4]` drafts | src/ui/View2D.tsx:398, 401 | c | data |
| named point `#7af0a8`, outline `#06090f`, label `#d8e6f4` | src/ui/View2D.tsx:449-456 | b (outline, label) / c (fill) | outline `--bg`, label `--fg` |
| brush / erase / fill / straighten cursor `rgba(255,95,109,.9/.25)`, `rgba(110,180,255,.95/.25)`, `rgba(255,209,102,.95/.18)`, `rgba(122,240,168,.95/.3)` | src/ui/View2D.tsx:479-480 | c | data (tool colors = annotation colors; fill_floor's blue is its own) |
| camera marker on the minimap: accent `rgb(122,240,168)` cone gradient .42→0, glow `.9` blur 12, outline `#06090f` | src/ui/View2D.tsx:513-557 | b | `--primary` (it's the "you are here" UI, not data), outline `--bg` |
| plan context menu (`Card`, `Button variant` primary/danger) | src/ui/PlanMenu.tsx | a | dimos-react |

## Panels (tool panels, modals)

| Value | Where | Class | Token |
|---|---|---|---|
| annotation rows' status dot `tone` agent → info, yours → ok | src/ui/AnnotatePanel.tsx:76, PolygonPanel.tsx, rows.tsx | a | `--info`, `--ok` |
| place rows: no-go → danger, else ok | src/ui/PlacesPanel.tsx:73 | a | `--danger`, `--ok` |
| Clean panel buttons primary / danger / ghost | src/ui/CleanPanel.tsx | a | `--primary`, `--danger` |
| Slicer card border `color-mix(var(--warn) 45%, transparent)` | src/ui/SlicerWizard.tsx:162 | a | `--warn` |
| Slicer align grid `color-mix(var(--ok) 18% / 40%)` | src/ui/SlicerWizard.tsx:242, 246 | a | `--ok` |
| Slicer crop shade `color-mix(var(--bg) 55%)`, body `color-mix(var(--warn) 4%)`, stroke `var(--warn)`, handles `var(--warn)` / `var(--bg)` | src/ui/SlicerWizard.tsx:314-322 | a | `--bg`, `--warn` |
| Generate: "corrected map" card border `color-mix(var(--ok) 55%)` | src/ui/GenerateModal.tsx:416 | a | `--ok` |
| Generate: warn / danger `Alert`s and `Badge`s | src/ui/GenerateModal.tsx | a | `--warn`, `--danger` |
| read-only fix command: `background: var(--surface-2, rgba(127,127,127,.12))` (undefined var), `borderRadius: 4`, `ui-monospace, monospace` 12px | src/ui/ReadOnlyAlert.tsx:21 | b | `--code-bg`, `--radius-sm`, `--mono` |
| JobCard: progress, danger error text / Cancel | src/ui/JobCard.tsx | a | dimos-react, `--danger` |
| Save panel: unsaved badge tone, primary/danger buttons | src/ui/SavePanel.tsx | a | `--warn`/`--ok`, `--primary`, `--danger` |
| Share panel: ok size badge, danger alert | src/ui/SharePanel.tsx | a | `--ok`, `--danger` |
| Uploads: finished card dimmed `opacity: 0.85` | src/ui/UploadsPanel.tsx:53 | c | state dim, not a color |
| Uploads: state badges warn/danger, primary / danger buttons | src/ui/UploadsPanel.tsx | a | `--warn`, `--danger`, `--primary` |
| Open panel: warn text (read-only / no lidar), primary buttons | src/ui/OpenPanel.tsx | a | `--warn`, `--primary` |

## Shared map export (share/)

| Value | Where | Class | Token |
|---|---|---|---|
| exported page `background: #05070d; color-scheme: dark` | src/share/pack.ts:195 | b | `--scene-bg` resolved at export (the file opens off Desktop) |
| shared viewer voxels: the page's look (palette by height) | src/share/viewer.tsx:46 | c | data |

## Counts

Counted per row above (a row = one value or one tight group of the same value; a row marked with two classes counts
once in each).

| Class | Rows |
|---|---|
| a (reads a token) | 28 |
| b (hardcoded, should be a token) | 14 |
| c (fixed: data, brand, agent screenshots) | 24 |

## theme-test.html

`frontend/theme-test.html` (built to `dist/theme-test.html`, served at `/apps/dim-map-builder/theme-test.html`) is the
real page (`App`) over fixed sample data (`src/theme_test/`): a 12 × 8 m two-room map (5 cm voxels), its floor model,
paths, one of each annotation, recordings, maps, Generate's status (with the server's v0.3.16 defaults) and uploads.
`fetch` and zenoh are stubbed (no backend, robot or network), the clock and `Math.random` are fixed, the app's own
localStorage is the page's own (Desktop's skin choice stays real), the stats chip is
pinned, camera flights land at once, and animations and transitions are off. Desktop shows apps framed, so the page
frames itself (no own title, as in Desktop). `?skin=<id>` picks the skin; `?section=<name>` picks the view
(default `split`):

| Section | Shows |
|---|---|
| `view3d` | 3D view: voxels, paths, boxes, plane, points, named locations, labels, view cube, scene controls, stats; top bar; orbs; slice hint |
| `split` | 3D beside the 2D minimap (camera marker), split divider |
| `plan2d` | 2D plan (dark blueprint / light paper by skin): walls, floor, grid, areas, polygon, named points; slice bar; frame button |
| `plan2d-heights` | 2D plan with the floor-heights overlay (turbo) and its legend |
| `tool-clean` | edit palette + Clean up panel (3D) |
| `tool-annotate` | Boxes, planes and points panel, a box selected |
| `tool-places` | Named points and areas panel (2D) |
| `tool-polygon` | Polygon panel (2D) |
| `tool-erase` | Erase (modify) panel (2D) |
| `tool-views` | Saved 2D views panel |
| `slicer` | Slicer wizard, height step |
| `generate` | Regenerate dialog, closed details |
| `generate-steps` | Regenerate dialog with the steps listed |
| `open` | Pick a recording dialog (recordings list, map picker) |
| `save` | Save into the recording dialog |
| `save-readonly` | Save dialog on a read-only recording (warn alert, fix command) |
| `share-menu` | Share menu open |
| `share` | Share as HTML dialog |
| `uploads` | Uploads panel (uploading, queued, done, failed) |
| `job` | a running build: job card at the top, Generate orb busy |
| `disconnected` | the backend-down alert |
| `toasts` | info, ok and danger toasts |
| `drop` | a recording dragged over the page |
| `empty` | no recording open: the empty state |
