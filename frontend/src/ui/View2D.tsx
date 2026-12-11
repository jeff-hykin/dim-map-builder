// The 2D view: a top-down slice of the current voxels with the named points and areas, the polygon annotations, and
// the paint tools' strokes. As the main view it pans (right/middle drag, two fingers, or a left drag / one finger with
// nothing picked) and zooms (wheel, pinch); a left drag or one finger uses the picked tool. Its camera is kept with
// the session; as the minimap it frames the map, shows where the 3D camera is and what it sees, and a click or drag
// there moves the 3D camera.
import { useEffect, useMemo, useRef, useState } from "react"
import { api, type PrismAnnotation, type SavedView, type Slice } from "../core/api.ts"
import { Store, useStore } from "../core/store.ts"
import { columnFloors, computeSlice, floorAt, floorHeightImage, PLAN_STYLE, setPlanTheme, sliceLayers, type FloorModel } from "../core/slice.ts"
import { Card, Hud, Text, useTheme } from "dimos-react"
import { gradientCss } from "dimos-react/three"
import { ANNOTATION_COLORS } from "../core/colors.ts"
import type { Context, View2d } from "./context.ts"
import { modifyTool, planTool, polygonTool } from "./tools.ts"
import { PlanMenu, type PlanMenuAt } from "./PlanMenu.tsx"
import { classifyPress, DoubleTap, pinchView, type PressKind, Touches, zoomAt } from "../core/gestures.ts"

const AREA_COLORS: Record<string, string> = { "no-go": ANNOTATION_COLORS.removal, zone: ANNOTATION_COLORS.agent, slow: ANNOTATION_COLORS.selected }
const PRISM_COLOR = ANNOTATION_COLORS.user
const NO_MAP = new Store({ revision: 0 })
const NO_SLICE = new Store<{ slice: Slice | null }>({ slice: null })
/** a window event: frame the 2D view on the map again */
export const FIT_2D = "map-builder:fit-2d"
/** a window event carrying a saved view: look where it looked */
export const APPLY_2D = "map-builder:apply-2d"
const SELECTED_COLOR = ANNOTATION_COLORS.selected

interface Raster {
    floor: HTMLCanvasElement
    walls: HTMLCanvasElement
    /** the walls' glow (Portal), soft: drawn smoothed under them */
    glow: HTMLCanvasElement | null
    /** world x, y of the raster's lowest corner, meters per pixel, size in pixels */
    origin: [number, number]
    resolution: number
    width: number
    height: number
    /** the world bounds worth framing (the bulk of what's drawn) */
    content: [number, number, number, number] | null
}

/** world bounds of the 2nd–98th percentile of known cells */
function contentBounds(kindAt: (column: number, row: number) => number, width: number, height: number, origin: [number, number], resolution: number): [number, number, number, number] | null {
    const xs: number[] = []
    const ys: number[] = []
    const step = Math.max(1, Math.floor(Math.sqrt((width * height) / 200000)))
    for (let row = 0; row < height; row += step) {
        for (let column = 0; column < width; column += step) {
            if (kindAt(column, row) !== 0) {
                xs.push(origin[0] + column * resolution)
                ys.push(origin[1] + (height - row) * resolution)
            }
        }
    }
    if (xs.length < 20) {
        return null
    }
    const pick = (values: number[], q: number) => values.sort((a, b) => a - b)[Math.floor(q * (values.length - 1))]
    return [pick(xs, 0.02), pick(ys, 0.02), pick(xs, 0.98), pick(ys, 0.98)]
}

/** the storey whose floor is just under height z */
export function storeyAt(floor: FloorModel | null, z: number): number {
    let best = 0
    floor?.storeys.forEach((storey, index) => {
        if (storey.level <= z + 0.5) {
            best = index
        }
    })
    return best
}

function inside(polygon: [number, number][], x: number, y: number) {
    let hit = false
    for (let i = 0, j = polygon.length - 1; i < polygon.length; j = i++) {
        const [xi, yi] = polygon[i]
        const [xj, yj] = polygon[j]
        if (yi > y !== yj > y && x < ((xj - xi) * (y - yi)) / (yj - yi) + xi) {
            hit = !hit
        }
    }
    return hit
}

/** `aligning`: the slicer's align step uses this view (pan and zoom only, framed the same at any turn) */
export function View2D({ context, kind, aligning = false }: { context: Context; kind: "main" | "minimap"; aligning?: boolean }) {
    const { session, scene, ui, setUi, run, floor } = context
    const minimap = kind === "minimap"
    const host = useRef<HTMLDivElement>(null)
    const canvas = useRef<HTMLCanvasElement>(null)
    const plans = useStore(planTool)
    const polygon = useStore(polygonTool)
    const mapRevision = useStore(scene?.mapRevision ?? NO_MAP).revision
    const [cameraTick, setCameraTick] = useState(0)
    const [planImage, setPlanImage] = useState<Raster | null>(null)
    const [planMenu, setPlanMenu] = useState<PlanMenuAt | null>(null)
    // where a right press went down: a right-drag pans, only a right-click opens the menu
    const rightDown = useRef<[number, number] | null>(null)
    /** the view's camera; persisted for the main view, framed afresh for the minimap */
    const view = useRef<View2d | null>(null)
    const restoredFor = useRef<string | null>(null)
    /** the view frames the map by itself (re-framed on resize) until it's panned or zoomed */
    const autoFit = useRef(true)
    if (!minimap && session && restoredFor.current !== session.id) {
        restoredFor.current = session.id
        view.current = ui.view2d ? { ...ui.view2d } : null
        autoFit.current = !ui.view2d
    }
    const stroke = useRef<{ tool: string; path: [number, number][] } | null>(null)
    /** a press on the view, and a pan in progress (refs: a re-render mid-drag mustn't lose them) */
    const press = useRef<{ x: number; y: number } | null>(null)
    const panning = useRef<{ x: number; y: number; cx: number; cy: number } | null>(null)
    const dragVertex = useRef<{ id: string; index: number; polygon: [number, number][] } | null>(null)
    // a named point being put down: where it stands, and where the drag points it (its heading)
    const placing = useRef<{ from: [number, number]; to: [number, number] } | null>(null)
    /** the pointer pressing (the mouse, or the first finger) and what its press does */
    const primary = useRef<number | null>(null)
    const pressKind = useRef<PressKind>("tool")
    /** the fingers down, a pinch in progress (the camera and the two fingers when it began), double taps */
    const touches = useMemo(() => new Touches(), [])
    const pinch = useRef<{ start: View2d; a: [number, number]; b: [number, number] } | null>(null)
    const doubleTap = useMemo(() => new DoubleTap(), [])
    const lastPointer = useRef("mouse")
    const [, redraw] = useState(0)
    /** the latest render's painter; pointer moves repaint through it once per frame, without a React render */
    const paint = useRef<() => void>(() => {})
    const paintFrame = useRef(0)
    const requestPaint = () => {
        if (!paintFrame.current) {
            paintFrame.current = requestAnimationFrame(() => {
                paintFrame.current = 0
                paint.current()
            })
        }
    }
    // the plan follows the theme (Portal: glowing blueprint, Research: ink on paper); re-raster when it changes
    const { dark } = useTheme()
    const [themeRevision, setThemeRevision] = useState(0)
    useEffect(() => {
        setPlanTheme(dark)
        setThemeRevision((n) => n + 1)
    }, [dark])

    // the slicer's view: the map turned by its yaw, clipped to its box
    const shownSlice = useStore(scene?.sliceStore ?? NO_SLICE).slice
    const yaw = shownSlice?.yaw ?? 0
    const [cosYaw, sinYaw] = [Math.cos(yaw), Math.sin(yaw)]
    // the minimap shows the floor the 3D camera looks at, unless the 3D view shows one floor alone
    const storey = minimap && scene && !ui.floorOnly ? storeyAt(floor, scene.viewer.controls.target.z) : Math.min(ui.planFloor, Math.max(0, (floor?.storeys.length ?? 1) - 1))
    // each column's own walkable floor: once per map version and storey, not per slider move
    const ownFloors = useMemo(() => {
        if (!scene || !floor || !floor.storeys.length) {
            return null
        }
        const started = performance.now()
        const computed = columnFloors(scene.map.positions as Float32Array, floor, storey)
        if (host.current) {
            host.current.dataset.columnFloorMs = (performance.now() - started).toFixed(1)
        }
        return computed
    }, [scene, floor, storey, mapRevision])
    // the slicer's clip as far as it changes which cells are drawn: its turn only matters once it crops x / y (turning
    // alone is a transform at draw time, so the align step's dial doesn't re-raster)
    const cropped = !!shownSlice && shownSlice.xMax - shownSlice.xMin < 1e6
    const clipKey = shownSlice ? (cropped ? JSON.stringify(shownSlice) : `${shownSlice.zMin},${shownSlice.zMax}`) : ""
    const clipRef = useRef(shownSlice)
    clipRef.current = shownSlice
    // the slice raster, recomputed when the map, the floor or the range change
    const slice = useMemo(() => {
        if (!scene || !floor || !floor.storeys.length) {
            return null
        }
        const started = performance.now()
        const range = ui.slice
        const clip = clipRef.current
        const computed = computeSlice(scene.map.positions as Float32Array, floor, storey, range, 0.05, clip && !cropped ? { ...clip, yaw: 0 } : clip, range.follow ? ownFloors : null)
        const layers = sliceLayers(computed, !minimap)
        const kindAt = (column: number, row: number) => computed.cells[(computed.height - 1 - row) * computed.width + column]
        const raster: Raster = { ...layers, origin: computed.origin, resolution: computed.resolution, width: computed.width, height: computed.height, content: contentBounds(kindAt, computed.width, computed.height, computed.origin, computed.resolution) }
        return { raster, milliseconds: performance.now() - started }
    }, [scene, floor, storey, ui.slice.follow, ui.slice.z0, ui.slice.z1, mapRevision, clipKey, ownFloors, themeRevision])

    const heightImage = useMemo(() => (floor && ui.floorOverlay && !minimap ? floorHeightImage(floor, storey) : null), [floor, storey, ui.floorOverlay, minimap])

    const raster = slice?.raster ?? null

    // the minimap follows the 3D camera
    useEffect(() => {
        if (!minimap || !scene) {
            return
        }
        let frame = 0
        const listener = () => {
            cancelAnimationFrame(frame)
            frame = requestAnimationFrame(() => setCameraTick((n) => n + 1))
        }
        scene.cameraListeners.add(listener)
        return () => {
            scene.cameraListeners.delete(listener)
            cancelAnimationFrame(frame)
        }
    }, [minimap, scene])

    const size = () => ({ width: host.current?.clientWidth ?? 1, height: host.current?.clientHeight ?? 1 })
    // the view's camera is in the turned frame (x, y after the slice's yaw); these take and give map-frame x, y
    const turn = (x: number, y: number): [number, number] => [cosYaw * x - sinYaw * y, sinYaw * x + cosYaw * y]
    const unturn = (x: number, y: number): [number, number] => [cosYaw * x + sinYaw * y, -sinYaw * x + cosYaw * y]
    const turnedToScreen = (ax: number, ay: number): [number, number] => {
        const v = view.current!
        const { width, height } = size()
        return [width / 2 + (ax - v.cx) * v.pixelsPerMeter, height / 2 - (ay - v.cy) * v.pixelsPerMeter]
    }
    const screenToTurned = (sx: number, sy: number): [number, number] => {
        const v = view.current!
        const { width, height } = size()
        return [v.cx + (sx - width / 2) / v.pixelsPerMeter, v.cy - (sy - height / 2) / v.pixelsPerMeter]
    }
    const toScreen = (x: number, y: number): [number, number] => turnedToScreen(...turn(x, y))
    const toWorld = (sx: number, sy: number): [number, number] => unturn(...screenToTurned(sx, sy))
    /** draws a map-frame image (row 0 = highest y) with its corner at `origin`, `size` meters, through the turn */
    const drawMapImage = (g: CanvasRenderingContext2D, image: CanvasImageSource, origin: [number, number], size: [number, number], ratio: number) => {
        const v = view.current!
        const { width, height } = size_()
        const k = v.pixelsPerMeter
        g.save()
        // map (x, Y = -y) → screen: turn, scale, flip y, centre
        g.setTransform(
            ratio * k * cosYaw,
            ratio * -k * sinYaw,
            ratio * k * sinYaw,
            ratio * k * cosYaw,
            ratio * (width / 2 - v.cx * k),
            ratio * (height / 2 + v.cy * k),
        )
        g.drawImage(image, origin[0], -(origin[1] + size[1]), size[0], size[1])
        g.restore()
    }
    const size_ = () => size()
    const aligningRef = useRef(aligning)
    aligningRef.current = aligning
    const persist = useMemo(() => {
        let timer = 0
        return () => {
            // the align step's framing is its own: the 2D view's camera is put back after it
            if (minimap || aligningRef.current) {
                return
            }
            clearTimeout(timer)
            timer = window.setTimeout(() => view.current && setUi({ view2d: { ...view.current } }), 300)
        }
    }, [minimap, setUi])

    const prisms: PrismAnnotation[] = (session?.annotations.prisms ?? []).filter((p) => p.floor === storey)
    const selectedPrism = ui.selected?.kind === "prism" ? prisms.find((p) => p.id === ui.selected!.id) ?? null : null

    // draw: a painter over this render's state, run after the render and again (from refs) on pointer moves
    paint.current = () => {
        const element = canvas.current
        const box = host.current
        if (!element || !box) {
            return
        }
        const drawStarted = performance.now()
        const { width, height } = size()
        const ratio = devicePixelRatio || 1
        if (element.width !== Math.round(width * ratio) || element.height !== Math.round(height * ratio)) {
            element.width = Math.round(width * ratio)
            element.height = Math.round(height * ratio)
            element.style.width = `${width}px`
            element.style.height = `${height}px`
        }
        const g = element.getContext("2d")!
        g.setTransform(ratio, 0, 0, ratio, 0, 0)
        g.clearRect(0, 0, width, height)
        if (!session || !raster) {
            g.fillStyle = "#6c778c" // theme-ok: kept: today's gray; the themes' muted text differs by theme (near-black on light ones) and this is drawn on the plan's own floor
            g.font = "13px ui-monospace, monospace"
            g.fillText(!session ? "" : session.stage === "map" ? "loading the map…" : "Generate the map first.", 24, 40)
            return
        }
        if (width < 80 || height < 80) {
            return
        }
        // frame the content until the user moves the view (always, for the minimap)
        if (!view.current || minimap || autoFit.current) {
            autoFit.current = true
            const [cx0, cy0, cx1, cy1] = raster.content ?? [raster.origin[0], raster.origin[1], raster.origin[0] + raster.width * raster.resolution, raster.origin[1] + raster.height * raster.resolution]
            // framed in the turned frame: the crop if there is one, else the content's turned corners (while aligning,
            // the circle around the content, so turning it doesn't zoom the view in and out)
            const corners = [turn(cx0, cy0), turn(cx1, cy0), turn(cx0, cy1), turn(cx1, cy1)]
            const [mx, my] = turn((cx0 + cx1) / 2, (cy0 + cy1) / 2)
            const radius = Math.hypot(cx1 - cx0, cy1 - cy0) / 2
            const [x0, y0, x1, y1] = cropped && shownSlice
                ? [shownSlice.xMin, shownSlice.yMin, shownSlice.xMax, shownSlice.yMax]
                : aligning
                  ? [mx - radius, my - radius, mx + radius, my + radius]
                  : [Math.min(...corners.map((c) => c[0])), Math.min(...corners.map((c) => c[1])), Math.max(...corners.map((c) => c[0])), Math.max(...corners.map((c) => c[1]))]
            const pad = minimap ? 8 : 40
            const pixelsPerMeter = Math.min((width - pad * 2) / Math.max(1, x1 - x0), (height - pad * 2) / Math.max(1, y1 - y0))
            view.current = { cx: (x0 + x1) / 2, cy: (y0 + y1) / 2, pixelsPerMeter }
        }
        const v = view.current!
        const rasterSize: [number, number] = [raster.width * raster.resolution, raster.height * raster.resolution]
        // crisp cells: smoothing only when a cell is smaller than a device pixel (zoomed far out), never to stretch one
        // ("high" resamples on the CPU per frame in a software canvas: tens of ms a pan step; "medium" is enough)
        const smooth = v.pixelsPerMeter * raster.resolution * ratio < 1
        g.imageSmoothingQuality = "medium"
        g.imageSmoothingEnabled = smooth
        drawMapImage(g, raster.floor, raster.origin, rasterSize, ratio)
        if (raster.glow && !minimap) {
            // sampled like the cells (a smoothed full-screen stretch costs ~65 ms a frame in a software canvas)
            drawMapImage(g, raster.glow, raster.origin, rasterSize, ratio)
        }
        drawMapImage(g, raster.walls, raster.origin, rasterSize, ratio)
        if (heightImage && floor) {
            g.globalAlpha = 0.85
            g.imageSmoothingEnabled = false
            drawMapImage(g, heightImage.canvas, floor.origin, [floor.width * floor.cell, floor.height * floor.cell], ratio)
            g.globalAlpha = 1
        }
        // a 1 m grid (5 m when zoomed out), labelled
        if (!minimap) {
            g.strokeStyle = PLAN_STYLE.grid
            g.fillStyle = PLAN_STYLE.gridText
            g.font = "10px ui-monospace, monospace"
            g.lineWidth = 1
            // in the turned frame, so it lines up with the walls once they're aligned
            const [x0, y1] = screenToTurned(0, 0)
            const [x1, y0] = screenToTurned(width, height)
            const step = v.pixelsPerMeter < 12 ? 5 : 1
            for (let x = Math.ceil(x0 / step) * step; x <= x1; x += step) {
                const [sx] = turnedToScreen(x, 0)
                g.beginPath()
                g.moveTo(sx, 0)
                g.lineTo(sx, height)
                g.stroke()
                g.fillText(`${x}`, sx + 2, 66)
            }
            for (let y = Math.ceil(y0 / step) * step; y <= y1; y += step) {
                const [, sy] = turnedToScreen(0, y)
                g.beginPath()
                g.moveTo(0, sy)
                g.lineTo(width, sy)
                g.stroke()
                g.fillText(`${y}`, 2, sy - 2)
            }
        }
        // labels placed greedily: one that would overlap a placed label is skipped
        const placed: [number, number, number, number][] = []
        const label = (text: string, x: number, y: number, color: string) => {
            if (minimap) {
                return
            }
            g.font = "600 12px ui-monospace, monospace"
            const textWidth = g.measureText(text).width
            const rect: [number, number, number, number] = [x - 2, y - 12, x + textWidth + 2, y + 4]
            if (placed.some((p) => rect[0] < p[2] && rect[2] > p[0] && rect[1] < p[3] && rect[3] > p[1])) {
                return
            }
            placed.push(rect)
            g.fillStyle = "rgba(6, 9, 15, 0.72)" // theme-ok: kept: the label chip stays dark under its light text in every theme, as the plan's own look
            g.fillRect(rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1])
            g.fillStyle = color
            g.fillText(text, x, y)
        }
        const pending: (() => void)[] = []
        // a heading: an arrow from a point (map frame) the way it faces
        const heading = (x: number, y: number, yaw: number, color: string) => {
            const [sx, sy] = toScreen(x, y)
            const [tx, ty] = toScreen(x + Math.cos(yaw), y + Math.sin(yaw))
            const angle = Math.atan2(ty - sy, tx - sx)
            const length = minimap ? 10 : 22
            const [ex, ey] = [sx + Math.cos(angle) * length, sy + Math.sin(angle) * length]
            g.strokeStyle = color
            g.fillStyle = color
            g.lineWidth = minimap ? 1.5 : 2.5
            g.beginPath()
            g.moveTo(sx, sy)
            g.lineTo(ex, ey)
            g.stroke()
            g.beginPath()
            g.moveTo(ex + Math.cos(angle) * 4, ey + Math.sin(angle) * 4)
            g.lineTo(ex + Math.cos(angle + 2.4) * 7, ey + Math.sin(angle + 2.4) * 7)
            g.lineTo(ex + Math.cos(angle - 2.4) * 7, ey + Math.sin(angle - 2.4) * 7)
            g.fill()
        }
        const outline = (corners: [number, number][], color: string, fill: boolean, text?: string, dashed = false) => {
            if (!corners.length) {
                return
            }
            g.beginPath()
            corners.forEach(([x, y], index) => {
                const [sx, sy] = toScreen(x, y)
                index ? g.lineTo(sx, sy) : g.moveTo(sx, sy)
            })
            if (fill) {
                g.closePath()
                g.fillStyle = `${color}38`
                g.fill()
            }
            g.setLineDash(dashed ? [6, 4] : [])
            g.strokeStyle = color
            g.lineWidth = minimap ? 1.2 : 2
            g.stroke()
            g.setLineDash([])
            if (text) {
                const cx = corners.reduce((s, c) => s + c[0], 0) / corners.length
                const cy = corners.reduce((s, c) => s + c[1], 0) / corners.length
                const [sx, sy] = toScreen(cx, cy)
                g.font = "600 12px ui-monospace, monospace"
                pending.push(() => label(text, sx - g.measureText(text).width / 2, sy, color))
            }
        }
        for (const area of session.annotations.areas.filter((a) => a.floor === storey)) {
            const color = AREA_COLORS[area.kind] ?? ANNOTATION_COLORS.user
            outline(area.polygon, color, true, `${area.name}${area.kind === "no-go" ? " ⛔" : ""}`)
        }
        for (const prism of prisms) {
            const selected = selectedPrism?.id === prism.id
            const corners = dragVertex.current?.id === prism.id ? dragVertex.current.polygon : prism.polygon
            outline(corners, selected ? SELECTED_COLOR : prism.source === "agent" ? ANNOTATION_COLORS.agent : PRISM_COLOR, true, `${prism.label} · ${prism.height.toFixed(2)} m`)
            if (selected && !minimap) {
                for (const [x, y] of corners) {
                    const [sx, sy] = toScreen(x, y)
                    g.fillStyle = SELECTED_COLOR
                    g.fillRect(sx - 4, sy - 4, 8, 8)
                }
            }
        }
        const drafts: [string, [number, number][], [number, number] | null][] = [
            [AREA_COLORS[plans.kind] ?? ANNOTATION_COLORS.user, plans.draft, plans.hover],
            [PRISM_COLOR, polygon.draft, polygon.hover],
        ]
        for (const [color, draft, hover] of drafts) {
            if (draft.length) {
                outline(hover ? [...draft, hover] : draft, color, false, undefined, true)
                for (const [x, y] of draft) {
                    const [sx, sy] = toScreen(x, y)
                    g.fillStyle = ANNOTATION_COLORS.selected
                    g.fillRect(sx - 3, sy - 3, 6, 6)
                }
            }
        }
        for (const point of (session.annotations.namedLocations ?? []).filter((l) => storeyAt(floor, l.position[2]) === storey)) {
            const [sx, sy] = toScreen(point.position[0], point.position[1])
            if (point.yaw != null) {
                heading(point.position[0], point.position[1], point.yaw, ANNOTATION_COLORS.user)
            }
            g.fillStyle = ANNOTATION_COLORS.user
            g.beginPath()
            g.arc(sx, sy, minimap ? 3 : 6, 0, Math.PI * 2)
            g.fill()
            g.strokeStyle = "#06090f" // theme-ok: kept: the point's outline matches the label chips, the same in every theme
            g.lineWidth = 2
            g.stroke()
            label(point.name, sx + 9, sy + 4, "#d8e6f4") // theme-ok: kept: light text on the dark label chip in every theme (the themes' text color is dark on light themes)
        }
        // the named point being put down, pointing where it's dragged
        const draft = placing.current
        if (draft) {
            const [sx, sy] = toScreen(...draft.from)
            const [ex, ey] = toScreen(...draft.to)
            if (Math.hypot(ex - sx, ey - sy) > 5) {
                heading(draft.from[0], draft.from[1], Math.atan2(draft.to[1] - draft.from[1], draft.to[0] - draft.from[0]), ANNOTATION_COLORS.selected)
            }
            g.fillStyle = ANNOTATION_COLORS.selected
            g.beginPath()
            g.arc(sx, sy, 6, 0, Math.PI * 2)
            g.fill()
        }
        for (const draw of pending) {
            draw()
        }
        // the Modify stroke in progress
        const active = stroke.current
        if (active && active.path.length) {
            const state = modifyTool.get()
            const radius = active.tool === "erase" ? state.radius : active.tool === "fill_floor" ? state.fillRadius : active.tool === "straighten" ? state.band / 2 : state.width / 2
            g.strokeStyle = active.tool === "erase" ? "rgba(255, 95, 109, 0.9)" : active.tool === "fill_floor" ? "rgba(110, 180, 255, 0.95)" : active.tool === "straighten" ? "rgba(255, 209, 102, 0.95)" : "rgba(122, 240, 168, 0.95)" // theme-ok: data: tool cursors use the annotation colors
            g.fillStyle = active.tool === "erase" ? "rgba(255, 95, 109, 0.25)" : active.tool === "fill_floor" ? "rgba(110, 180, 255, 0.25)" : active.tool === "straighten" ? "rgba(255, 209, 102, 0.18)" : "rgba(122, 240, 168, 0.3)" // theme-ok: data: tool cursors use the annotation colors
            g.lineCap = "round"
            g.lineJoin = "round"
            g.lineWidth = Math.max(2, radius * 2 * v.pixelsPerMeter)
            g.beginPath()
            active.path.forEach(([x, y], index) => {
                const [sx, sy] = toScreen(x, y)
                index ? g.lineTo(sx, sy) : g.moveTo(sx, sy)
            })
            if (active.path.length === 1) {
                const [sx, sy] = toScreen(active.path[0][0], active.path[0][1])
                g.lineTo(sx + 0.01, sy)
            }
            g.strokeStyle = g.fillStyle
            g.stroke()
            g.lineWidth = 1.5
            g.strokeStyle = active.tool === "erase" ? ANNOTATION_COLORS.removal : active.tool === "straighten" ? ANNOTATION_COLORS.selected : ANNOTATION_COLORS.user
            g.stroke()
            g.lineCap = "butt"
        }
        // the 3D camera on the minimap, like a game's player marker: a chevron where the camera stands pointing the way
        // it looks, with a short view-cone wedge (fixed on screen); off the map it sits on the edge, pointing out to it
        if (minimap && scene) {
            const { camera, target } = scene.footprint(0)
            const lens = scene.viewer.camera
            const halfFov = Math.min(1.3, Math.atan(Math.tan(((lens.fov * Math.PI) / 180) / 2) * lens.aspect))
            const [rx, ry] = toScreen(camera[0], camera[1])
            const [sx, sy] = toScreen(target[0], target[1])
            const angle = Math.atan2(sy - ry, sx - rx)
            const margin = 16
            const px = Math.min(width - margin, Math.max(margin, rx))
            const py = Math.min(height - margin, Math.max(margin, ry))
            const offMap = px !== rx || py !== ry
            const accent = "122, 240, 168"
            const [tx, ty] = toScreen(target[0], target[1])
            if (!offMap) {
                g.strokeStyle = `rgba(${accent}, 0.55)`
                g.lineWidth = 1.2
                g.beginPath()
                g.arc(tx, ty, 3.5, 0, Math.PI * 2)
                g.stroke()
            }
            g.save()
            g.translate(px, py)
            g.rotate(angle)
            const reach = 74
            const cone = g.createRadialGradient(0, 0, 6, 0, 0, reach)
            cone.addColorStop(0, `rgba(${accent}, 0.42)`)
            cone.addColorStop(1, `rgba(${accent}, 0)`)
            g.fillStyle = cone
            g.beginPath()
            g.moveTo(0, 0)
            g.arc(0, 0, reach, -halfFov, halfFov)
            g.closePath()
            g.fill()
            g.shadowColor = `rgba(${accent}, 0.9)`
            g.shadowBlur = 12
            g.fillStyle = `rgb(${accent})`
            g.globalAlpha = offMap ? 0.75 : 1
            g.beginPath()
            g.moveTo(12, 0)
            g.lineTo(-8, -8.5)
            g.lineTo(-3.5, 0)
            g.lineTo(-8, 8.5)
            g.closePath()
            g.fill()
            g.shadowBlur = 0
            g.strokeStyle = "#06090f" // theme-ok: kept: the camera marker's outline matches the label chips, the same in every theme
            g.lineWidth = 1.5
            g.stroke()
            g.restore()
            if (offMap) {
                // a small pointer on the edge, toward where the camera really is
                const away = Math.atan2(ry - py, rx - px)
                g.save()
                g.translate(px + Math.cos(away) * 11, py + Math.sin(away) * 11)
                g.rotate(away)
                g.fillStyle = `rgba(${accent}, 0.9)`
                g.beginPath()
                g.moveTo(5, 0)
                g.lineTo(-3, -4)
                g.lineTo(-3, 4)
                g.closePath()
                g.fill()
                g.restore()
            }
        }
        if (host.current && slice) {
            host.current.dataset.sliceMs = slice.milliseconds.toFixed(1)
            host.current.dataset.drawMs = (performance.now() - drawStarted).toFixed(1)
            host.current.dataset.storey = String(storey)
        }
    }
    useEffect(() => paint.current())
    // the slicer's align step frames the map afresh; leaving it puts the 2D view's camera back
    const beforeAlign = useRef<{ view: View2d | null; autoFit: boolean } | null>(null)
    useEffect(() => {
        if (minimap) {
            return
        }
        if (aligning) {
            beforeAlign.current = { view: view.current ? { ...view.current } : null, autoFit: autoFit.current }
            autoFit.current = true
        } else if (beforeAlign.current) {
            view.current = beforeAlign.current.view
            autoFit.current = beforeAlign.current.autoFit
            beforeAlign.current = null
        }
        requestPaint()
    }, [aligning, minimap])
    useEffect(() => () => cancelAnimationFrame(paintFrame.current), [])

    // input
    useEffect(() => {
        const element = canvas.current
        if (!element || !session || !scene) {
            return
        }
        const local = (event: MouseEvent) => {
            const rect = element.getBoundingClientRect()
            return [event.clientX - rect.left, event.clientY - rect.top] as const
        }
        const current = () => context
        // which tool a left press uses here
        const tool = (): string => {
            if (minimap) {
                return "camera"
            }
            if (aligning) {
                return "select"
            }
            const picked = current().ui.tool
            if (picked === "places") {
                return `plan-${planTool.get().tool}`
            }
            return ["erase", "brush", "line", "straighten", "fill_floor", "polygon"].includes(picked) ? picked : "select"
        }
        const finishPolygon = (draftOf: "plan" | "prism") => {
            if (draftOf === "plan") {
                const state = planTool.get()
                if (state.draft.length >= 3) {
                    run(api.add(session.id, { type: "area", floor: storey, name: state.name.trim() || (state.kind === "no-go" ? "No-go" : "Area"), kind: state.kind, polygon: state.draft }), "Area added (⌘Z to undo)")
                }
                planTool.update({ draft: [] })
            } else {
                const state = polygonTool.get()
                if (state.draft.length >= 3) {
                    run(api.add(session.id, { type: "prism", floor: storey, label: state.label.trim() || "area", polygon: state.draft, height: state.height }), "Polygon added (⌘Z to undo)").then((created) => {
                        if (created) {
                            current().refresh().then(() => scene.select({ kind: "prism", id: created.id }))
                        }
                    })
                }
                polygonTool.update({ draft: [], hover: null })
            }
        }
        const sendStroke = async (done: { tool: string; path: [number, number][] }) => {
            const state = modifyTool.get()
            const range = current().ui.slice
            const reach = state.fullColumn ? { fullColumn: true } : { zEnd: range.z1, relative: range.follow }
            let body: Record<string, unknown>
            if (done.tool === "erase") {
                body = { tool: "erase", floor: storey, path: done.path, radius: state.radius, ...reach }
            } else if (done.tool === "fill_floor") {
                body = { tool: "fill_floor", floor: storey, path: done.path, radius: state.fillRadius }
            } else if (done.tool === "brush" || done.tool === "line") {
                body = { tool: "draw", floor: storey, path: done.tool === "line" ? [done.path[0], done.path[done.path.length - 1]] : done.path, width: state.width, height: state.height }
            } else {
                const [from, to] = [done.path[0], done.path[done.path.length - 1]]
                if (Math.hypot(to[0] - from[0], to[1] - from[1]) < 0.2) {
                    return
                }
                body = { tool: "straighten", floor: storey, from, to, width: state.band, thickness: state.thickness, ...reach }
            }
            modifyTool.update({ busy: true })
            const result = await run(api.modify(session.id, body), (r) => `${r.label}: ${r.changed.toLocaleString()} voxels changed${r.detail ? `, ${r.detail}` : ""} (⌘Z undoes)`)
            modifyTool.update({ busy: false })
            // the edit shows now, not when (or if) the session event arrives
            if (result?.changed) {
                await current().refresh()
            }
        }
        /** drops whatever the press started (a stroke, a corner drag, a pan) without applying it */
        const cancelPress = () => {
            press.current = null
            panning.current = null
            dragVertex.current = null
            primary.current = null
            if (stroke.current) {
                stroke.current = null
                requestPaint()
            }
        }
        // pointer events, not mouse events: a finger drag sends no mousemove (only a tap gets mouse events, afterwards)
        const down = (event: PointerEvent) => {
            const [x, y] = local(event)
            lastPointer.current = event.pointerType
            if (event.button === 2) {
                rightDown.current = [x, y]
            }
            const kind = classifyPress(event.pointerType, event.button, touches.count)
            if (event.pointerType === "touch") {
                touches.down(event.pointerId, [x, y])
            }
            if (kind === "ignore") {
                return
            }
            if (kind === "pinch") {
                // a second finger: what the first one started is dropped, and the two pan and zoom the view
                cancelPress()
                const pair = touches.pair()
                if (!minimap && pair && view.current) {
                    pinch.current = { start: { ...view.current }, a: pair[0], b: pair[1] }
                }
                return
            }
            primary.current = event.pointerId
            pressKind.current = kind
            const at = toWorld(x, y)
            press.current = { x, y }
            if (minimap && kind === "tool") {
                scene.moveTargetTo(at[0], at[1])
                panning.current = null
                return
            }
            const which = tool()
            if (kind === "pan" || (which === "select" && !selectedPrism)) {
                panning.current = { x, y, cx: view.current!.cx, cy: view.current!.cy }
            }
            if (kind !== "tool") {
                return
            }
            if (which === "plan-point") {
                placing.current = { from: at, to: at }
                requestPaint()
            } else if (["erase", "brush", "line", "straighten", "fill_floor"].includes(which)) {
                stroke.current = { tool: which, path: [at] }
                requestPaint()
            } else if (which === "select" && selectedPrism) {
                // grab a corner of the selected polygon (a finger gets a bigger target), else pan
                const reach = event.pointerType === "touch" ? 22 : 9
                const hit = selectedPrism.polygon.findIndex(([px, py]) => {
                    const [sx, sy] = toScreen(px, py)
                    return Math.hypot(sx - x, sy - y) < reach
                })
                if (hit >= 0) {
                    dragVertex.current = { id: selectedPrism.id, index: hit, polygon: selectedPrism.polygon.map((c) => [...c] as [number, number]) }
                } else {
                    panning.current = { x, y, cx: view.current!.cx, cy: view.current!.cy }
                }
            }
        }
        const move = (event: PointerEvent) => {
            const [x, y] = local(event)
            if (touches.move(event.pointerId, [x, y]) && pinch.current) {
                const pair = touches.pair()
                if (pair) {
                    const { width, height } = size()
                    autoFit.current = false
                    view.current = pinchView(pinch.current.start, pinch.current.a, pinch.current.b, pair[0], pair[1], width, height)
                    requestPaint()
                    persist()
                }
                return
            }
            const pressed = primary.current === event.pointerId
            if (minimap) {
                if (pressed && press.current && pressKind.current === "tool") {
                    const at = toWorld(x, y)
                    scene.moveTargetTo(at[0], at[1])
                }
                return
            }
            const at = toWorld(x, y)
            if (pressed && dragVertex.current) {
                dragVertex.current.polygon[dragVertex.current.index] = at
                requestPaint()
                return
            }
            if (pressed && placing.current) {
                placing.current.to = at
                requestPaint()
                return
            }
            if (pressed && stroke.current) {
                const path = stroke.current.path
                if (stroke.current.tool === "line" || stroke.current.tool === "straighten") {
                    stroke.current.path = [path[0], at]
                } else {
                    const last = path[path.length - 1]
                    const tool = stroke.current.tool
                    const spacing = Math.max(0.02, (tool === "erase" ? modifyTool.get().radius : tool === "fill_floor" ? modifyTool.get().fillRadius : modifyTool.get().width) / 3)
                    if (Math.hypot(at[0] - last[0], at[1] - last[1]) >= spacing) {
                        path.push(at)
                    }
                }
                requestPaint()
                return
            }
            if (pressed && panning.current) {
                autoFit.current = false
                const v = view.current!
                v.cx = panning.current.cx - (x - panning.current.x) / v.pixelsPerMeter
                v.cy = panning.current.cy + (y - panning.current.y) / v.pixelsPerMeter
                requestPaint()
                persist()
            } else if (pressed || (primary.current === null && event.pointerType === "mouse")) {
                if (planTool.get().tool === "area" && current().ui.tool === "places") {
                    planTool.update({ hover: at })
                } else if (current().ui.tool === "polygon") {
                    polygonTool.update({ hover: at })
                }
            }
        }
        const up = (event: PointerEvent) => {
            touches.up(event.pointerId)
            if (pinch.current) {
                // the fingers lifting after a pinch do nothing
                if (touches.count < 2) {
                    pinch.current = null
                }
                return
            }
            if (event.pointerId !== primary.current || !press.current) {
                return
            }
            const [x, y] = local(event)
            const moved = Math.hypot(x - press.current.x, y - press.current.y)
            const kind = pressKind.current
            press.current = null
            panning.current = null
            primary.current = null
            if (minimap || kind !== "tool") {
                return
            }
            if (dragVertex.current) {
                const done = dragVertex.current
                dragVertex.current = null
                if (moved > 2) {
                    run(api.patch(session.id, done.id, { polygon: done.polygon }))
                }
                redraw((n) => n + 1)
                return
            }
            if (stroke.current) {
                const done = stroke.current
                stroke.current = null
                sendStroke(done).finally(() => redraw((n) => n + 1))
                return
            }
            if (placing.current) {
                // a click puts it down with no heading, a drag points it where the drag went
                const { from, to } = placing.current
                placing.current = null
                const yaw = moved > (event.pointerType === "touch" ? 10 : 5) ? Math.atan2(to[1] - from[1], to[0] - from[0]) : null
                // what the plan draws there: its floor, and what's in the slice's range over it, inside the 3D slice's min / max z
                const clip = clipRef.current
                const [zMin, zMax] = [clip?.zMin ?? -1e9, clip?.zMax ?? 1e9]
                const range = current().ui.slice
                const ground = range.follow && floor ? floorAt(floor, storey, from[0], from[1]) ?? 0 : 0
                const shown = { surfaces: [Math.max(zMin, ground + range.z0), Math.min(zMax, ground + range.z1)], floor: [zMin, zMax] }
                run(api.add(session.id, { type: "namedLocation", floor: storey, name: planTool.get().name.trim() || "Spot", position: from, shown, yaw }), "Named point added, standing on what's there (⌘Z to undo)").finally(() => redraw((n) => n + 1))
                return
            }
            if (moved > (event.pointerType === "touch" ? 10 : 5)) {
                return
            }
            const at = toWorld(x, y)
            const which = tool()
            if (which === "plan-area") {
                planTool.update({ draft: [...planTool.get().draft, at] })
            } else if (which === "polygon") {
                polygonTool.update({ draft: [...polygonTool.get().draft, at] })
            } else if (which === "select") {
                const hit = [...prisms].reverse().find((p) => inside(p.polygon, at[0], at[1]))
                scene.select(hit ? { kind: "prism", id: hit.id } : null)
            }
            // a finger's double tap closes a polygon / area, as a double-click does
            if (event.pointerType !== "mouse" && doubleTap.tap([x, y], event.timeStamp)) {
                finishDraft()
            }
        }
        const cancel = (event: PointerEvent) => {
            touches.up(event.pointerId)
            if (touches.count < 2) {
                pinch.current = null
            }
            if (event.pointerId === primary.current) {
                cancelPress()
            }
        }
        const wheel = (event: WheelEvent) => {
            event.preventDefault()
            if (minimap) {
                return
            }
            const { width, height } = size()
            autoFit.current = false
            view.current = zoomAt(view.current!, local(event), Math.exp(-event.deltaY * 0.0015), width, height)
            requestPaint()
            persist()
        }
        const key = (event: KeyboardEvent) => {
            if (minimap || (event.target as HTMLElement).closest?.("input, textarea, select")) {
                return
            }
            const plan = planTool.get()
            const poly = polygonTool.get()
            if (event.key === "Enter" && current().ui.tool === "polygon") {
                finishPolygon("prism")
            } else if (event.key === "Enter" && plan.tool === "area" && current().ui.tool === "places") {
                finishPolygon("plan")
            } else if (event.key === "Escape" && (plan.draft.length || poly.draft.length || stroke.current)) {
                // a drawing in progress is cancelled first; the next Esc puts the tool down (App)
                event.stopPropagation()
                planTool.update({ draft: [] })
                polygonTool.update({ draft: [], hover: null })
                stroke.current = null
                redraw((n) => n + 1)
            } else if (event.key === "Backspace" && (plan.draft.length || poly.draft.length)) {
                event.stopPropagation()
                if (poly.draft.length) {
                    polygonTool.update({ draft: poly.draft.slice(0, -1) })
                } else {
                    planTool.update({ draft: plan.draft.slice(0, -1) })
                }
            }
        }
        const finishDraft = () => {
            if (current().ui.tool === "polygon") {
                finishPolygon("prism")
            } else if (planTool.get().tool === "area" && current().ui.tool === "places") {
                finishPolygon("plan")
            }
        }
        // a double tap is handled above; the dblclick a browser may send after it isn't a second one
        const double = () => lastPointer.current === "mouse" && finishDraft()
        // right-click on a named point or an area on this storey: rename or delete it there
        const menu = (event: MouseEvent) => {
            event.preventDefault()
            const [x, y] = local(event)
            const pressed = rightDown.current
            rightDown.current = null
            if (minimap || (pressed && Math.hypot(x - pressed[0], y - pressed[1]) > 5)) {
                return
            }
            const annotations = current().session?.annotations
            if (!annotations) {
                return
            }
            const near = (px: number, py: number) => {
                const [sx, sy] = toScreen(px, py)
                return Math.hypot(sx - x, sy - y) < 10
            }
            const point = (annotations.namedLocations ?? []).find((l) => storeyAt(floor, l.position[2]) === storey && near(l.position[0], l.position[1]))
            if (point) {
                setPlanMenu({ x: event.clientX, y: event.clientY, id: point.id, name: point.name, kind: "named point" })
                return
            }
            const at = toWorld(x, y)
            const area = [...annotations.areas].reverse().find((a) => a.floor === storey && inside(a.polygon, at[0], at[1]))
            if (area) {
                setPlanMenu({ x: event.clientX, y: event.clientY, id: area.id, name: area.name, kind: "area" })
            }
        }
        element.addEventListener("pointerdown", down)
        window.addEventListener("pointermove", move)
        window.addEventListener("pointerup", up)
        window.addEventListener("pointercancel", cancel)
        element.addEventListener("wheel", wheel, { passive: false })
        element.addEventListener("dblclick", double)
        element.addEventListener("contextmenu", menu)
        window.addEventListener("keydown", key, true)
        return () => {
            element.removeEventListener("pointerdown", down)
            window.removeEventListener("pointermove", move)
            window.removeEventListener("pointerup", up)
            window.removeEventListener("pointercancel", cancel)
            element.removeEventListener("wheel", wheel)
            element.removeEventListener("dblclick", double)
            element.removeEventListener("contextmenu", menu)
            window.removeEventListener("keydown", key, true)
        }
    })

    useEffect(() => {
        if (minimap) {
            return
        }
        const fit = () => {
            view.current = null
            autoFit.current = true
            redraw((n) => n + 1)
            setUi({ view2d: null })
        }
        // a saved view brings its own camera
        const apply = (event: Event) => {
            const saved = (event as CustomEvent<SavedView>).detail
            if (saved.center && saved.pixelsPerMeter) {
                view.current = { cx: saved.center[0], cy: saved.center[1], pixelsPerMeter: saved.pixelsPerMeter }
                autoFit.current = false
                persist()
                redraw((n) => n + 1)
            }
        }
        window.addEventListener(FIT_2D, fit)
        window.addEventListener(APPLY_2D, apply)
        return () => {
            window.removeEventListener(FIT_2D, fit)
            window.removeEventListener(APPLY_2D, apply)
        }
    }, [minimap, setUi, persist])

    useEffect(() => {
        const box = host.current
        if (!box) {
            return
        }
        const observer = new ResizeObserver(() => paint.current())
        observer.observe(box)
        // a screen of another density: the canvas's backing store follows devicePixelRatio
        let query = matchMedia(`(resolution: ${devicePixelRatio}dppx)`)
        const densityChanged = () => {
            query.removeEventListener("change", densityChanged)
            query = matchMedia(`(resolution: ${devicePixelRatio}dppx)`)
            query.addEventListener("change", densityChanged)
            paint.current()
        }
        query.addEventListener("change", densityChanged)
        return () => {
            observer.disconnect()
            query.removeEventListener("change", densityChanged)
        }
    }, [])

    const cursor = minimap ? "pointer" : !aligning && ["erase", "brush", "line", "straighten", "fill_floor", "polygon", "places"].includes(ui.tool) ? "crosshair" : "grab"
    void cameraTick
    return (
        <div className={minimap ? "minimap-view" : "plan-view"} ref={host} data-view2d={kind} style={{ cursor }}>
            <canvas ref={canvas} />
            {planMenu && session && <PlanMenu menu={planMenu} sessionId={session.id} run={run} onClose={() => setPlanMenu(null)} />}
            {heightImage && !minimap && (
                <Hud position="bottom-left">
                    <Card glass padded={false} style={{ flexDirection: "row", alignItems: "center", gap: 8, padding: "4px 8px" }}>
                        <Text small>floor height {heightImage.range[0].toFixed(2)} … {heightImage.range[1].toFixed(2)} m</Text>
                        <span aria-hidden="true" style={{ display: "inline-block", width: 120, height: 8, background: gradientCss("turbo") }} />
                    </Card>
                </Hud>
            )}
        </div>
    )
}
