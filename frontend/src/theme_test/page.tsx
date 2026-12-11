// theme-test.html's page, in its frame (main.tsx): the real page (App) over fixed sample data, one view per ?section=<name> (default: split). Each
// section is a server-side UI state (view mode, open tool) and, for a dialog or a panel, the click that opens it once the
// map is in. The stubs load first, so the app never reaches a server, a robot or the network.
import { backend, loseConnection } from "./stubs.ts"
import * as fixtures from "./fixtures.ts"
import { createRoot } from "react-dom/client"
import { AppProvider, toast } from "dimos-react"
import "../styles.css"
import { App } from "../App.tsx"
import type { UiState } from "../ui/context.ts"
import type { Session } from "../core/api.ts"

interface Section {
    ui?: Partial<UiState>
    session?: Partial<Session> | null
    /** clicks, in order, once each target is on the page */
    clicks?: string[]
    after?: () => void
}

/** the 3D camera: the whole floor in view, from further back on a phone's narrow view */
const CAMERA = innerWidth < 760 ? { position: [6, -6, 26], target: [6, 4, 0] } : { position: [6, -6.5, 10.5], target: [6, 4, 0] }

export const SECTIONS: Record<string, Section> = {
    view3d: { ui: { mode: "3d" } },
    split: { ui: { mode: "split" } },
    plan2d: { ui: { mode: "2d" } },
    "plan2d-heights": { ui: { mode: "2d", floorOverlay: true } },
    "tool-clean": { ui: { mode: "3d", paletteOpen: true, tool: "clean" } },
    "tool-annotate": { ui: { mode: "3d", paletteOpen: true, tool: "annotate", selected: { kind: "box", id: "box1" } } },
    "tool-places": { ui: { mode: "2d", paletteOpen: true, tool: "places" } },
    "tool-polygon": { ui: { mode: "2d", paletteOpen: true, tool: "polygon" } },
    "tool-erase": { ui: { mode: "2d", paletteOpen: true, tool: "erase" } },
    "tool-views": { ui: { mode: "2d", paletteOpen: true, tool: "views" } },
    slicer: { ui: { mode: "3d" }, clicks: ['[data-orb="slicer"]'] },
    generate: { ui: { mode: "3d" }, clicks: ['[data-orb="generate"]'] },
    "generate-steps": { ui: { mode: "3d" }, clicks: ['[data-orb="generate"]', '[data-details] [aria-expanded="false"]'] },
    open: { ui: { mode: "3d" }, clicks: ['[data-action="open"]'] },
    save: { ui: { mode: "3d" }, clicks: ['[data-action="save-menu"]'] },
    "save-readonly": { ui: { mode: "3d" }, session: { writable: false, writeFix: "sudo chown demo /Users/demo/.dimos/recordings/office_walk.db" }, clicks: ['[data-action="save-menu"]'] },
    "share-menu": { ui: { mode: "3d" }, clicks: ['[data-action="share-menu"]'] },
    share: { ui: { mode: "3d" }, clicks: ['[data-action="share-menu"]', '[role="menuitem"]'] },
    uploads: { ui: { mode: "3d" }, clicks: ['[data-action="uploads-panel"]'] },
    job: { ui: { mode: "3d" }, session: { job: fixtures.RUNNING_JOB } },
    disconnected: { ui: { mode: "3d" }, after: loseConnection },
    toasts: {
        ui: { mode: "3d" },
        after: () => {
            toast({ message: "Map generated", tone: "info", durationMs: 1e9 })
            toast({ message: "Erased 1,204 voxels", tone: "ok", durationMs: 1e9 })
            toast({ message: "build failed: the recording has no lidar stream", tone: "danger", durationMs: 1e9 })
        },
    },
    drop: {
        ui: { mode: "3d" },
        after: () => {
            const transfer = new DataTransfer()
            transfer.items.add(new File(["x"], "office_walk.db"))
            window.dispatchEvent(new DragEvent("dragover", { dataTransfer: transfer, bubbles: true, cancelable: true }))
        },
    },
    empty: { session: null },
}

const name = new URLSearchParams(location.search).get("section") ?? "split"
const section = SECTIONS[name] ?? SECTIONS.split
backend.session = section.session === null ? null : fixtures.session({ ...section.session, view: { camera: CAMERA, ui: section.ui ?? {} } })
document.documentElement.dataset.themeTestSection = name

/** clicks each selector once it's on the page (the map loads first), then runs `after` */
function drive() {
    const clicks = [...(section.clicks ?? [])]
    let settled = false
    const step = () => {
        // the map is in when the edit orb is enabled (or there's no session to wait for)
        const ready = backend.session === null || document.querySelector('[data-orb="edit"]:not([disabled])')
        if (!ready) {
            return
        }
        // camera flights (the slicer's fly-out) land at once: nothing moves on this page
        const scene = (window as unknown as { mapBuilderScene?: { flyTo: (p: unknown, t: unknown, ms?: number) => Promise<void>; instant?: boolean } }).mapBuilderScene
        if (scene && !scene.instant) {
            const flyTo = scene.flyTo.bind(scene)
            scene.flyTo = (position, target) => flyTo(position, target, 1)
            scene.instant = true
        }
        const next = clicks[0]
        if (next) {
            const target = document.querySelector<HTMLElement>(next)
            if (target) {
                clicks.shift()
                target.click()
            }
            return
        }
        if (!settled) {
            settled = true
            section.after?.()
            clearInterval(timer)
            // drawn: two frames after the last change; the shooter reads the flag on the top page (main.tsx's frame)
            requestAnimationFrame(() => requestAnimationFrame(() => {
                for (const root of new Set([document.documentElement, parent.document.documentElement])) {
                    root.dataset.themeTestReady = "1"
                }
            }))
        }
    }
    const timer = setInterval(step, 50)
}

// the 3D view's stats chip counts frames and milliseconds: pinned to one reading so two shots match
const STATS = `60 fps · ${Math.round(fixtures.VOXEL_COUNT / 1000)}k pts · 4.0 ms`
new MutationObserver(() => {
    for (const stats of document.querySelectorAll<HTMLElement>(".dr-scene-stats")) {
        if (stats.textContent !== STATS) {
            stats.textContent = STATS
        }
    }
}).observe(document.body, { subtree: true, childList: true, characterData: true })

createRoot(document.getElementById("root")!).render(
    <AppProvider toastPosition="bottom">
        <App />
    </AppProvider>,
)
drive()
