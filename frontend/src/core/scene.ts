// The 3D view: the map (GPU point sprites, the Live Viewer's styles), the paths, the annotations with an edit gizmo,
// a selection box the cleanup tools act in, click-to-pick on the map, and screenshots (with a labelled grid) for the
// agent. No React here; the UI drives it through methods and listens through callbacks.
import * as THREE from "three"
import { TransformControls } from "three/examples/jsm/controls/TransformControls.js"
import type { OrbitControls } from "three/examples/jsm/controls/OrbitControls.js"
import { applyLook, CUBE_SHADES, FatLines, LabelPool, makePointMaterial, POINT_STYLES, pushBox, setClipBox, type Viewer } from "dimos-react/three"
import { DEFAULT_PALETTE, DEFAULT_PERIOD, otherPalette } from "dimos-react"
import type { Annotations, Box3, Slice } from "./api.ts"
import { ANNOTATION_COLORS, CAMERA_COLORS, zoneColor } from "./colors.ts"
import { Store } from "./store.ts"

// the library's own types, read off what it exports (its three.ts exports these values, not their type names)
export type PointStyle = keyof typeof POINT_STYLES
export type CubeShade = keyof typeof CUBE_SHADES
type PointLook = Parameters<typeof applyLook>[1]

export type Selectable = { kind: "box" | "plane" | "point" | "prism"; id: string } | { kind: "region"; id: "region" }
export type GizmoMode = "translate" | "rotate" | "scale"

export interface MapLook {
    style: PointStyle
    gradient: string
    /** meters of height per color cycle (a repeating palette) */
    period?: number
    /** voxel edge multiplier: 1 = the map's voxel size */
    scale: number
    /** how cube faces are lit */
    shade?: CubeShade
}

const ACCENT = new THREE.Color(ANNOTATION_COLORS.user)
const AGENT = new THREE.Color(ANNOTATION_COLORS.agent)
const SELECTED = new THREE.Color(ANNOTATION_COLORS.selected)
const PREVIEW = new THREE.Color(ANNOTATION_COLORS.removal)
/** dimos's named locations: the Controller's label color */
const NAMED = "#ffd166" // theme-ok: data: named locations keep the Controller's label color

function percentileRange(values: Float32Array, axis: number, low = 0.05, high = 0.95): [number, number] {
    const count = values.length / 3
    if (!count) {
        return [0, 1]
    }
    const step = Math.max(1, Math.floor(count / 20000))
    const sample: number[] = []
    for (let index = 0; index < count; index += step) {
        sample.push(values[index * 3 + axis])
    }
    sample.sort((a, b) => a - b)
    const lo = sample[Math.floor(low * (sample.length - 1))]
    const hi = sample[Math.floor(high * (sample.length - 1))]
    return [lo, hi > lo ? hi : lo + 1]
}

function centroid(polygon: [number, number][]): [number, number] {
    const n = Math.max(1, polygon.length)
    return [polygon.reduce((s, p) => s + p[0], 0) / n, polygon.reduce((s, p) => s + p[1], 0) / n]
}

function insidePolygon(polygon: [number, number][], x: number, y: number) {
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

/** dimos-react's point shader with camera colors added: under USE_CAMERA_COLORS a voxel takes its aColor (RGBA, alpha 0
 * = no camera saw it: gray) in place of the palette */
function withCameraColors(material: THREE.ShaderMaterial): THREE.ShaderMaterial {
    const shader = material.vertexShader
        .replace("attribute float aIntensity;", "attribute float aIntensity;\nattribute vec4 aColor;")
        .replace(/(\n\s*vColor = uColorMode == 3[^;]*;)/, "$1\n#ifdef USE_CAMERA_COLORS\n    vColor = aColor.a > 0.5 ? aColor.rgb : vec3(0.35);\n#endif")
    if (!shader.includes("USE_CAMERA_COLORS") || !shader.includes("attribute vec4 aColor")) {
        throw new Error("dimos-react's point shader changed: camera colors can't be added to it (core/scene.ts withCameraColors)")
    }
    material.vertexShader = shader
    return material
}

class PointLayer {
    readonly points: THREE.Points
    readonly geometry = new THREE.BufferGeometry()
    readonly material: THREE.ShaderMaterial
    positions: Float32Array<ArrayBufferLike> = new Float32Array(0)
    /** RGBA per point (camera colors), or null */
    colors: Uint8Array | null = null
    range: [number, number] = [0, 1]

    constructor(viewer: Viewer) {
        this.material = withCameraColors(makePointMaterial(viewer.pixelsPerMeter))
        this.points = new THREE.Points(this.geometry, this.material)
        this.points.frustumCulled = false
        this.points.renderOrder = 1
    }

    set(positions: Float32Array) {
        this.positions = positions
        const count = positions.length / 3
        this.geometry.setAttribute("position", new THREE.BufferAttribute(positions, 3))
        this.geometry.setAttribute("aTime", new THREE.BufferAttribute(new Float32Array(count), 1))
        this.geometry.setAttribute("aIntensity", new THREE.BufferAttribute(new Uint8Array(count), 1, true))
        const colors = this.colors?.length === count * 4 ? this.colors : new Uint8Array(count * 4)
        this.geometry.setAttribute("aColor", new THREE.BufferAttribute(colors, 4, true))
        this.geometry.setDrawRange(0, count)
        this.geometry.computeBoundingSphere()
        this.range = percentileRange(positions, 2)
    }

    look(look: PointLook, cameraColors = false) {
        applyLook(this.material, look, this.range)
        const on = cameraColors && this.colors?.length === (this.positions.length / 3) * 4
        if (on !== "USE_CAMERA_COLORS" in this.material.defines) {
            if (on) {
                this.material.defines.USE_CAMERA_COLORS = ""
            } else {
                delete this.material.defines.USE_CAMERA_COLORS
            }
            this.material.needsUpdate = true
        }
    }
}

export class MapScene {
    readonly viewer: Viewer
    readonly map: PointLayer
    readonly raw: PointLayer
    readonly preview: PointLayer
    voxelSize = 0.05
    look: MapLook = { style: "voxel", gradient: DEFAULT_PALETTE, period: DEFAULT_PERIOD, scale: 1, shade: "soft" }
    #paths: FatLines
    #rawPath: FatLines
    #loops: FatLines
    #boxes: FatLines
    #labels = new LabelPool()
    #annotationGroup = new THREE.Group()
    /** everything in the map frame hangs here; the slicer turns it about z (a view, not an edit) */
    readonly root = new THREE.Group()
    /** the slice shown now (saved, or a draft while the slicer is open) */
    slice: Slice | null = null
    #clipXY = true
    /** the map's positions changed while the 3D view was hidden: its points still show the old ones */
    #mapPending = false
    /** the floor shown alone (its z band), or null for every floor */
    #floorBand: [number, number] | null = null
    #xray = false
    #hidden: THREE.Object3D[] = []
    #annotations: Annotations | null = null
    #pointMeshes = new Map<string, THREE.Mesh>()
    #planeMeshes = new Map<string, THREE.Mesh>()
    /** a node at each zone corner, top and bottom */
    #zoneNodes = new THREE.Points(new THREE.BufferGeometry(), new THREE.PointsMaterial({ size: 7, sizeAttenuation: false, vertexColors: true, depthTest: false }))
    /** the zones' walls and tops, see-through in their kind's color, so a zone reads as a volume among the voxels */
    #zoneFaces = new THREE.Mesh(new THREE.BufferGeometry(), new THREE.MeshBasicMaterial({ vertexColors: true, transparent: true, side: THREE.DoubleSide, depthWrite: false }))
    #gizmo: TransformControls
    #proxy = new THREE.Object3D()
    #selected: Selectable | null = null
    #region: Box3 | null = null
    #regionLines: FatLines
    #dragging = false
    /** the UI's callbacks */
    onSelect: (selection: Selectable | null) => void = () => {}
    onEdit: (selection: Selectable, change: { center: [number, number, number]; size: [number, number, number]; yaw: number; normal?: [number, number, number] }) => void = () => {}
    onPick: ((point: THREE.Vector3, event: PointerEvent) => void) | null = null
    /** a right-click that didn't drag (a right-drag orbits): the map point under it (map frame) and the named location
     * it's on, if any; page coordinates for the menu */
    onContextMenu: ((menu: { x: number; y: number; point: THREE.Vector3 | null; named: string | null }) => void) | null = null
    #namedMeshes = new Map<string, THREE.Mesh>()
    onViewChange: () => void = () => {}
    /** called on every camera move, undebounced (the minimap follows it) */
    readonly cameraListeners = new Set<() => void>()
    /** bumps when the map's points change */
    readonly mapRevision = new Store({ revision: 0 })
    /** whether the map has camera colors (the colors picker offers them then) */
    readonly hasColors = new Store({ value: false })
    /** the slice shown, for the 2D views */
    readonly sliceStore = new Store<{ slice: Slice | null }>({ slice: null })

    /** `viewer`: dimos-react's (Scene3D's onViewer); it follows the Desktop theme itself */
    constructor(viewer: Viewer) {
        this.viewer = viewer
        this.map = new PointLayer(this.viewer)
        this.raw = new PointLayer(this.viewer)
        this.preview = new PointLayer(this.viewer)
        this.preview.points.renderOrder = 3
        const scene = this.viewer.scene
        scene.add(this.root)
        this.root.add(this.map.points, this.raw.points, this.preview.points)
        const resolution = this.viewer.resolution
        this.#paths = new FatLines(resolution, { width: 3, color: 0xff3df2 }) // theme-ok: data: the corrected path's color
        this.#rawPath = new FatLines(resolution, { width: 1.5, color: 0x8a94a6, opacity: 0.7 }) // theme-ok: kept: the themes' muted grays differ from this one in most themes (hackerman green, research near-black), which would recolor the raw path
        this.#loops = new FatLines(resolution, { width: 2, color: 0xffb454 }) // theme-ok: data: loop closures' color
        this.#boxes = new FatLines(resolution, { width: 2.5, vertexColors: true })
        this.#regionLines = new FatLines(resolution, { width: 2, color: 0xffd166, dashed: false }) // theme-ok: data: region boxes use the selected annotation color
        this.root.add(this.#paths.object, this.#rawPath.object, this.#loops.object, this.#boxes.object, this.#regionLines.object, this.#labels.group, this.#annotationGroup)
        this.#zoneFaces.renderOrder = 2
        this.#zoneFaces.frustumCulled = false
        this.root.add(this.#zoneFaces)
        this.#zoneNodes.renderOrder = 7
        this.#zoneNodes.frustumCulled = false
        this.root.add(this.#zoneNodes)

        this.#gizmo = new TransformControls(this.viewer.camera, this.viewer.canvas)
        this.#gizmo.setSize(0.9)
        this.root.add(this.#proxy)
        scene.add(this.#gizmo.getHelper())
        this.#gizmo.addEventListener("dragging-changed", (event) => {
            this.#dragging = !!event.value
            this.viewer.controls.enabled = !event.value
            if (!event.value) {
                this.#commitGizmo()
            }
        })
        this.#gizmo.addEventListener("objectChange", () => {
            this.#previewGizmo()
            this.viewer.requestRender()
        })
        this.#gizmo.addEventListener("change", () => this.viewer.requestRender())

        let downAt: { x: number; y: number } | null = null
        const canvas = this.viewer.canvas
        canvas.addEventListener("pointerdown", (event) => {
            downAt = { x: event.clientX, y: event.clientY }
        })
        canvas.addEventListener("pointerup", (event) => {
            if (!downAt || this.#dragging || Math.hypot(event.clientX - downAt.x, event.clientY - downAt.y) > 4) {
                return
            }
            if (event.button === 2) {
                this.#contextMenu(event.clientX, event.clientY)
                return
            }
            this.#click(event)
        })
        canvas.addEventListener("contextmenu", (event) => {
            event.preventDefault()
            // a touch long-press (a mouse's right-click is its pointerup above, so a right-drag orbit isn't one)
            if ((event as PointerEvent).pointerType === "touch") {
                this.#contextMenu(event.clientX, event.clientY)
            }
        })
        let viewTimer = 0
        this.viewer.controls.addEventListener("change", () => {
            this.#cameraMoved()
            clearTimeout(viewTimer)
            viewTimer = window.setTimeout(() => this.onViewChange(), 350)
        })
    }

    #cameraMoved() {
        for (const listener of this.cameraListeners) {
            listener()
        }
    }

    // ---- data ----

    /** New map voxels. While the 3D view is hidden (2D mode) only the positions change (the 2D views read them) and
     * the 3D points are rebuilt once, when the 3D view shows again: a run of 2D edits costs the 3D view nothing. */
    setMap(positions: Float32Array, voxelSize: number, colors: Uint8Array | null = null) {
        this.voxelSize = voxelSize
        this.map.colors = colors?.length ? colors : null
        this.hasColors.set({ value: !!this.map.colors })
        if (this.viewer.paused) {
            this.map.positions = positions
            this.#mapPending = true
        } else {
            this.map.set(positions)
            this.#mapPending = false
        }
        this.map.points.visible = positions.length > 0
        this.mapRevision.set({ revision: this.mapRevision.get().revision + 1 })
        this.applyLook()
        this.viewer.requestRender()
    }

    /** The 3D view is shown (3D, split) or hidden (2D): hidden, it draws nothing and map changes wait for it. */
    setShown(shown: boolean) {
        if (shown === !this.viewer.paused) {
            return
        }
        this.viewer.paused = !shown
        if (shown && this.#mapPending) {
            this.#mapPending = false
            this.map.set(this.map.positions as Float32Array)
            this.applyLook()
        }
        this.viewer.requestRender()
    }

    setRaw(positions: Float32Array | null, path: Float32Array | null) {
        this.raw.set(positions ?? new Float32Array(0))
        this.raw.points.visible = !!positions?.length
        // the raw scans are a second cloud: a different palette from the map's, so the two read apart
        this.raw.look({ style: "disc", size: 0.08, colorMode: "height", gradient: otherPalette(this.look.gradient === CAMERA_COLORS ? DEFAULT_PALETTE : this.look.gradient), period: this.look.period, axis: 2, rangeMin: null, rangeMax: null, opacity: 1 })
        this.#rawPath.clear()
        if (path) {
            for (let index = 3; index < path.length; index += 3) {
                this.#rawPath.push(path[index - 3], path[index - 2], path[index - 1], path[index], path[index + 1], path[index + 2])
            }
        }
        this.#rawPath.commit()
        this.viewer.requestRender()
    }

    setPaths(paths: { raw?: number[][]; corrected?: number[][]; loops?: number[][][] }) {
        const line = (lines: FatLines, points: number[][] | undefined) => {
            lines.clear()
            for (let index = 1; index < (points?.length ?? 0); index++) {
                const [a, b] = [points![index - 1], points![index]]
                lines.push(a[0], a[1], a[2], b[0], b[1], b[2])
            }
            lines.commit()
        }
        line(this.#paths, paths.corrected)
        this.#loops.clear()
        for (const [a, b] of paths.loops ?? []) {
            this.#loops.push(a[0], a[1], a[2], b[0], b[1], b[2])
        }
        this.#loops.commit()
        if (paths.raw && !this.raw.points.visible) {
            line(this.#rawPath, paths.raw)
        }
        this.viewer.requestRender()
    }

    /** the paths over the voxels (the library's on-top pass), or hidden by what's in front of them (the default) */
    pathsOnTop(on: boolean) {
        for (const lines of [this.#paths, this.#rawPath, this.#loops]) {
            this.viewer.setOnTop(lines.object, on)
        }
    }

    showPaths(show: { corrected: boolean; raw: boolean; loops: boolean }) {
        this.#paths.object.visible = show.corrected
        this.#rawPath.object.visible = show.raw
        this.#loops.object.visible = show.loops
        this.viewer.requestRender()
    }

    setPreview(points: [number, number, number][] | null) {
        const flat = new Float32Array((points?.length ?? 0) * 3)
        points?.forEach((p, index) => flat.set(p, index * 3))
        this.preview.set(flat)
        this.preview.points.visible = flat.length > 0
        this.preview.look({ style: "square", size: this.voxelSize * 1.15, colorMode: "solid", axis: 2, rangeMin: null, rangeMax: null, solid: `#${PREVIEW.getHexString()}`, opacity: 1 })
        this.viewer.requestRender()
    }

    applyLook(look: Partial<MapLook> = {}) {
        this.look = { ...this.look, ...look }
        if (this.#xray) {
            return
        }
        const camera = this.look.gradient === CAMERA_COLORS
        this.map.look({
            style: this.look.style,
            size: this.voxelSize * this.look.scale,
            colorMode: "height",
            gradient: camera ? DEFAULT_PALETTE : this.look.gradient,
            period: this.look.period,
            axis: 2,
            rangeMin: null,
            rangeMax: null,
            opacity: 1,
            cubeShade: this.look.shade ?? "soft",
        }, camera)
        this.viewer.requestRender()
    }

    // ---- annotations ----

    setAnnotations(annotations: Annotations) {
        this.#annotations = annotations
        this.#drawAnnotations()
        // keep the gizmo on its annotation (it may have moved, e.g. undo)
        if (this.#selected && this.#selected.kind !== "region" && !this.#dragging) {
            this.#attach(this.#selected)
        }
    }

    #drawAnnotations() {
        const annotations = this.#annotations
        this.#boxes.clear()
        this.#labels.begin()
        const keepPoints = new Set<string>()
        const keepPlanes = new Set<string>()
        const nodes: number[] = []
        const nodeColors: number[] = []
        const faces: number[] = []
        const faceColors: number[] = []
        // a keep-in zone is usually walked around inside: fainter than a no-go
        const triangle = (a: number[], b: number[], c: number[], color: THREE.Color, alpha: number) => {
            faces.push(...a, ...b, ...c)
            for (let k = 0; k < 3; k++) {
                faceColors.push(color.r, color.g, color.b, alpha)
            }
        }
        if (annotations) {
            for (const item of annotations.boxes) {
                const selected = this.#selected?.kind === "box" && this.#selected.id === item.id
                const color = selected ? SELECTED : item.source === "agent" ? AGENT : ACCENT
                const box = selected && this.#dragging ? this.#proxyBox() : item.box
                const matrix = new THREE.Matrix4().compose(new THREE.Vector3(...box.center), new THREE.Quaternion().setFromAxisAngle(new THREE.Vector3(0, 0, 1), box.yaw ?? 0), new THREE.Vector3(1, 1, 1))
                pushBox(this.#boxes, matrix, { x: box.size[0], y: box.size[1], z: box.size[2] }, color)
                this.#labels.place(item.label || "box", new THREE.Vector3(box.center[0], box.center[1], box.center[2] + box.size[2] / 2 + 0.08), `#${color.getHexString()}`)
            }
            for (const item of annotations.prisms ?? []) {
                const selected = this.#selected?.kind === "prism" && this.#selected.id === item.id
                const color = selected ? SELECTED : new THREE.Color(zoneColor(item.kind))
                const top = selected && this.#dragging ? this.#proxy.position.z : item.base + item.height
                const corners = item.polygon
                // walls, and the top: the polygon triangulated (concave shapes too)
                const alpha = item.kind === "keep-in" ? 0.08 : 0.22
                for (let index = 0; index < corners.length; index++) {
                    const [ax, ay] = corners[index]
                    const [bx, by] = corners[(index + 1) % corners.length]
                    triangle([ax, ay, item.base], [bx, by, item.base], [bx, by, top], color, alpha)
                    triangle([ax, ay, item.base], [bx, by, top], [ax, ay, top], color, alpha)
                }
                for (const [x, y] of corners) {
                    nodes.push(x, y, item.base, x, y, top)
                    nodeColors.push(color.r, color.g, color.b, color.r, color.g, color.b)
                }
                const outline = corners.map(([x, y]) => new THREE.Vector2(x, y))
                for (const [a, b, c] of THREE.ShapeUtils.triangulateShape(outline, [])) {
                    triangle([corners[a][0], corners[a][1], top], [corners[b][0], corners[b][1], top], [corners[c][0], corners[c][1], top], color, alpha)
                }
                for (let index = 0; index < corners.length; index++) {
                    const [ax, ay] = corners[index]
                    const [bx, by] = corners[(index + 1) % corners.length]
                    this.#boxes.push(ax, ay, item.base, bx, by, item.base, color)
                    this.#boxes.push(ax, ay, top, bx, by, top, color)
                    this.#boxes.push(ax, ay, item.base, ax, ay, top, color)
                }
                const [cx, cy] = centroid(corners)
                this.#labels.place(`${item.label || "zone"} · ${item.kind} · ${(top - item.base).toFixed(2)} m`, new THREE.Vector3(cx, cy, top + 0.08), `#${color.getHexString()}`)
            }
            for (const item of annotations.points) {
                keepPoints.add(item.id)
                let mesh = this.#pointMeshes.get(item.id)
                if (!mesh) {
                    mesh = new THREE.Mesh(new THREE.SphereGeometry(0.06, 16, 12), new THREE.MeshBasicMaterial({ color: ACCENT, depthTest: false }))
                    mesh.renderOrder = 6
                    mesh.userData = { kind: "point", id: item.id }
                    this.#pointMeshes.set(item.id, mesh)
                    this.#annotationGroup.add(mesh)
                }
                const selected = this.#selected?.kind === "point" && this.#selected.id === item.id
                ;(mesh.material as THREE.MeshBasicMaterial).color.copy(selected ? SELECTED : item.source === "agent" ? AGENT : ACCENT)
                if (!(selected && this.#dragging)) {
                    mesh.position.set(...item.position)
                }
                this.#labels.place(item.label || "point", mesh.position.clone().add(new THREE.Vector3(0, 0, 0.18)))
            }
            for (const item of annotations.planes) {
                keepPlanes.add(item.id)
                let mesh = this.#planeMeshes.get(item.id)
                if (!mesh) {
                    mesh = new THREE.Mesh(new THREE.PlaneGeometry(1, 1), new THREE.MeshBasicMaterial({ color: ACCENT, transparent: true, opacity: 0.28, side: THREE.DoubleSide, depthWrite: false }))
                    mesh.userData = { kind: "plane", id: item.id }
                    this.#planeMeshes.set(item.id, mesh)
                    this.#annotationGroup.add(mesh)
                }
                const selected = this.#selected?.kind === "plane" && this.#selected.id === item.id
                ;(mesh.material as THREE.MeshBasicMaterial).color.copy(selected ? SELECTED : item.source === "agent" ? AGENT : ACCENT)
                if (!(selected && this.#dragging)) {
                    mesh.position.set(...item.center)
                    mesh.quaternion.setFromUnitVectors(new THREE.Vector3(0, 0, 1), new THREE.Vector3(...item.normal).normalize())
                    mesh.scale.set(item.size[0], item.size[1], 1)
                }
                this.#labels.place(item.label || "plane", mesh.position.clone().add(new THREE.Vector3(0, 0, item.size[1] / 2 + 0.1)))
            }
        }
        // dimos's named locations: a pin and its name each (right-click one to rename or delete it)
        const keepNamed = new Set<string>()
        for (const item of annotations?.namedLocations ?? []) {
            keepNamed.add(item.id)
            let mesh = this.#namedMeshes.get(item.id)
            if (!mesh) {
                mesh = new THREE.Mesh(new THREE.SphereGeometry(0.09, 16, 12), new THREE.MeshBasicMaterial({ color: NAMED, depthTest: false }))
                mesh.renderOrder = 6
                mesh.userData = { kind: "named", id: item.id }
                this.#namedMeshes.set(item.id, mesh)
                this.#annotationGroup.add(mesh)
            }
            // resting on the point (where it stands), not centered on it
            mesh.position.set(item.position[0], item.position[1], item.position[2] + 0.09)
            // its heading on arrival: an arrow along the ground from it
            let arrow = mesh.children[0] as THREE.ArrowHelper | undefined
            if (item.yaw == null) {
                arrow?.removeFromParent()
            } else {
                if (!arrow) {
                    arrow = new THREE.ArrowHelper(new THREE.Vector3(1, 0, 0), new THREE.Vector3(0, 0, -0.07), 0.5, NAMED, 0.14, 0.09)
                    arrow.traverse((part) => {
                        part.renderOrder = 6
                        const material = (part as THREE.Mesh).material as THREE.Material | undefined
                        if (material) {
                            material.depthTest = false
                        }
                    })
                    mesh.add(arrow)
                }
                arrow.setDirection(new THREE.Vector3(Math.cos(item.yaw), Math.sin(item.yaw), 0))
            }
            this.#labels.place(item.name, mesh.position.clone().add(new THREE.Vector3(0, 0, 0.25)), NAMED)
        }
        for (const [id, mesh] of this.#namedMeshes) {
            if (!keepNamed.has(id)) {
                mesh.removeFromParent()
                this.#namedMeshes.delete(id)
            }
        }
        for (const [id, mesh] of this.#pointMeshes) {
            if (!keepPoints.has(id)) {
                mesh.removeFromParent()
                this.#pointMeshes.delete(id)
            }
        }
        for (const [id, mesh] of this.#planeMeshes) {
            if (!keepPlanes.has(id)) {
                mesh.removeFromParent()
                this.#planeMeshes.delete(id)
            }
        }
        this.#boxes.commit()
        const geometry = this.#zoneFaces.geometry
        geometry.setAttribute("position", new THREE.Float32BufferAttribute(faces, 3))
        geometry.setAttribute("color", new THREE.Float32BufferAttribute(faceColors, 4))
        this.#zoneFaces.visible = faces.length > 0
        this.#zoneNodes.geometry.setAttribute("position", new THREE.Float32BufferAttribute(nodes, 3))
        this.#zoneNodes.geometry.setAttribute("color", new THREE.Float32BufferAttribute(nodeColors, 3))
        this.#zoneNodes.visible = nodes.length > 0
        this.#labels.end()
        this.viewer.requestRender()
    }

    // ---- selection + gizmo ----

    get selected() {
        return this.#selected
    }

    select(selection: Selectable | null) {
        this.#selected = selection
        if (selection) {
            this.#attach(selection)
        } else {
            this.#gizmo.detach()
        }
        this.#drawAnnotations()
        this.#drawRegion()
        this.onSelect(selection)
    }

    setGizmoMode(mode: GizmoMode) {
        if (this.#selected?.kind === "prism") {
            return
        }
        this.#gizmo.showZ = true
        this.#gizmo.setMode(mode)
        // boxes and the region only turn about z
        const flat = this.#selected?.kind === "box" || this.#selected?.kind === "region"
        this.#gizmo.showX = !(mode === "rotate" && flat)
        this.#gizmo.showY = !(mode === "rotate" && flat)
        this.viewer.requestRender()
    }

    get gizmoMode(): GizmoMode {
        return this.#gizmo.mode as GizmoMode
    }

    #attach(selection: Selectable) {
        const proxy = this.#proxy
        const annotations = this.#annotations
        let box: Box3 | null = null
        if (selection.kind === "region") {
            box = this.#region
        } else if (selection.kind === "box") {
            box = annotations?.boxes.find((b) => b.id === selection.id)?.box ?? null
        }
        if (box) {
            proxy.position.set(...box.center)
            proxy.quaternion.setFromAxisAngle(new THREE.Vector3(0, 0, 1), box.yaw ?? 0)
            proxy.scale.set(...box.size)
        } else if (selection.kind === "point") {
            const point = annotations?.points.find((p) => p.id === selection.id)
            if (!point) {
                return this.#gizmo.detach()
            }
            proxy.position.set(...point.position)
            proxy.quaternion.identity()
            proxy.scale.set(1, 1, 1)
        } else if (selection.kind === "prism") {
            const prism = annotations?.prisms?.find((p) => p.id === selection.id)
            if (!prism) {
                return this.#gizmo.detach()
            }
            // a handle on the top face: drag it up or down to set the height
            const [cx, cy] = centroid(prism.polygon)
            proxy.position.set(cx, cy, prism.base + prism.height)
            proxy.quaternion.identity()
            proxy.scale.set(1, 1, 1)
            proxy.updateMatrixWorld()
            this.#gizmo.attach(proxy)
            this.#gizmo.setMode("translate")
            this.#gizmo.showX = false
            this.#gizmo.showY = false
            this.#gizmo.showZ = true
            return
        } else if (selection.kind === "plane") {
            const plane = annotations?.planes.find((p) => p.id === selection.id)
            if (!plane) {
                return this.#gizmo.detach()
            }
            proxy.position.set(...plane.center)
            proxy.quaternion.setFromUnitVectors(new THREE.Vector3(0, 0, 1), new THREE.Vector3(...plane.normal).normalize())
            proxy.scale.set(plane.size[0], plane.size[1], 1)
        } else {
            return this.#gizmo.detach()
        }
        proxy.updateMatrixWorld()
        this.#gizmo.attach(proxy)
        this.setGizmoMode(this.gizmoMode)
    }

    #proxyBox(): Box3 {
        const proxy = this.#proxy
        const euler = new THREE.Euler().setFromQuaternion(proxy.quaternion, "ZYX")
        return {
            center: [proxy.position.x, proxy.position.y, proxy.position.z],
            size: [Math.abs(proxy.scale.x), Math.abs(proxy.scale.y), Math.abs(proxy.scale.z)],
            yaw: euler.z,
        }
    }

    #previewGizmo() {
        const selection = this.#selected
        if (!selection) {
            return
        }
        if (selection.kind === "region") {
            this.#region = this.#proxyBox()
            this.#drawRegion()
        } else if (selection.kind === "point") {
            this.#pointMeshes.get(selection.id)?.position.copy(this.#proxy.position)
        } else if (selection.kind === "prism") {
            this.#drawAnnotations()
        } else if (selection.kind === "plane") {
            const mesh = this.#planeMeshes.get(selection.id)
            mesh?.position.copy(this.#proxy.position)
            mesh?.quaternion.copy(this.#proxy.quaternion)
            mesh?.scale.set(this.#proxy.scale.x, this.#proxy.scale.y, 1)
        } else {
            this.#drawAnnotations()
        }
    }

    #commitGizmo() {
        const selection = this.#selected
        if (!selection) {
            return
        }
        const box = this.#proxyBox()
        const normal = new THREE.Vector3(0, 0, 1).applyQuaternion(this.#proxy.quaternion)
        if (selection.kind === "region") {
            this.#region = box
            this.#drawRegion()
        }
        this.onEdit(selection, { ...box, normal: [normal.x, normal.y, normal.z] })
    }

    // ---- the selection region (a box the cleanup tools act in) ----

    get region(): Box3 | null {
        return this.#region
    }

    setRegion(region: Box3 | null) {
        this.#region = region
        this.#drawRegion()
        if (region && this.#selected?.kind === "region") {
            this.#attach(this.#selected)
        }
        if (!region && this.#selected?.kind === "region") {
            this.select(null)
        }
    }

    #drawRegion() {
        this.#regionLines.clear()
        const region = this.#region
        if (region) {
            const matrix = new THREE.Matrix4().compose(new THREE.Vector3(...region.center), new THREE.Quaternion().setFromAxisAngle(new THREE.Vector3(0, 0, 1), region.yaw), new THREE.Vector3(1, 1, 1))
            pushBox(this.#regionLines, matrix, { x: region.size[0], y: region.size[1], z: region.size[2] })
        }
        this.#regionLines.commit()
        this.viewer.requestRender()
    }

    /** A box around what's in view now, a starting point for the region. */
    regionFromView(): Box3 {
        const distance = this.viewer.camera.position.distanceTo(this.viewer.controls.target)
        const target = this.toLocal(this.viewer.controls.target)
        const half = Math.max(0.5, distance * 0.35)
        const z = this.map.range
        return { center: [target.x, target.y, (z[0] + z[1]) / 2], size: [half * 2, half * 2, Math.max(1, z[1] - z[0] + 0.6)], yaw: 0 }
    }

    // ---- picking ----

    #rayAt(x: number, y: number): THREE.Raycaster {
        const rect = this.viewer.canvas.getBoundingClientRect()
        const ray = new THREE.Raycaster()
        ray.setFromCamera(new THREE.Vector2(((x - rect.left) / rect.width) * 2 - 1, -((y - rect.top) / rect.height) * 2 + 1), this.viewer.camera)
        return ray
    }

    #contextMenu(x: number, y: number) {
        const ray = this.#rayAt(x, y)
        const hit = ray.intersectObjects([...this.#namedMeshes.values()], false)[0]
        const named = hit ? (hit.object.userData as { id: string }).id : null
        this.onContextMenu?.({ x, y, named, point: named ? null : this.pickMap(ray.ray.clone().applyMatrix4(this.#rootInverse())) })
    }

    #click(event: PointerEvent) {
        const rect = this.viewer.canvas.getBoundingClientRect()
        const ndc = new THREE.Vector2(((event.clientX - rect.left) / rect.width) * 2 - 1, -((event.clientY - rect.top) / rect.height) * 2 + 1)
        const ray = new THREE.Raycaster()
        ray.setFromCamera(ndc, this.viewer.camera)
        // the map frame's ray (the root may be turned)
        const local = ray.ray.clone().applyMatrix4(this.#rootInverse())
        // annotations first
        const hits = ray.intersectObjects([...this.#pointMeshes.values(), ...this.#planeMeshes.values()], false)
        if (hits.length && !this.onPick) {
            const data = hits[0].object.userData as { kind: "point" | "plane"; id: string }
            this.select({ kind: data.kind, id: data.id })
            return
        }
        if (!this.onPick && this.#annotations) {
            const box = this.#annotations.boxes.find((item) => {
                const b = item.box
                const inverse = new THREE.Matrix4().compose(new THREE.Vector3(...b.center), new THREE.Quaternion().setFromAxisAngle(new THREE.Vector3(0, 0, 1), b.yaw ?? 0), new THREE.Vector3(...b.size)).invert()
                return local.clone().applyMatrix4(inverse).intersectsBox(new THREE.Box3(new THREE.Vector3(-0.5, -0.5, -0.5), new THREE.Vector3(0.5, 0.5, 0.5)))
            })
            if (box) {
                this.select({ kind: "box", id: box.id })
                return
            }
            // a polygon: the ray through its top or bottom face
            const prism = (this.#annotations.prisms ?? []).find((item) =>
                [item.base, item.base + item.height].some((z) => {
                    const hit = local.intersectPlane(new THREE.Plane(new THREE.Vector3(0, 0, 1), -z), new THREE.Vector3())
                    return hit && insidePolygon(item.polygon, hit.x, hit.y)
                }),
            )
            if (prism) {
                this.select({ kind: "prism", id: prism.id })
                return
            }
        }
        const point = this.pickMap(local)
        if (this.onPick) {
            if (point) {
                this.onPick(point, event)
            }
            return
        }
        this.select(null)
    }

    /** The map voxel nearest the camera along `ray` (map frame), within a few voxels of it. */
    pickMap(ray: THREE.Ray): THREE.Vector3 | null {
        const positions = this.map.points.visible ? this.map.positions : this.raw.positions
        const tolerance = Math.max(this.voxelSize * 1.5, 0.05)
        let best: THREE.Vector3 | null = null
        let bestDistance = Infinity
        const p = new THREE.Vector3()
        const origin = ray.origin
        const direction = ray.direction
        // only what's drawn: what the slice's min / max z, its crop or the picked floor hide doesn't take the click
        const shownZ = this.shownZ()
        for (let index = 0; index < positions.length; index += 3) {
            if (!this.#shown(positions[index], positions[index + 1], positions[index + 2], shownZ)) {
                continue
            }
            p.set(positions[index], positions[index + 1], positions[index + 2])
            const along = (p.x - origin.x) * direction.x + (p.y - origin.y) * direction.y + (p.z - origin.z) * direction.z
            if (along <= 0 || along >= bestDistance) {
                continue
            }
            const dx = origin.x + direction.x * along - p.x
            const dy = origin.y + direction.y * along - p.y
            const dz = origin.z + direction.z * along - p.z
            const off = Math.sqrt(dx * dx + dy * dy + dz * dz)
            if (off < tolerance + along * 0.004) {
                bestDistance = along
                best = p.clone()
            }
        }
        return best
    }

    // ---- camera ----

    frameMap() {
        const positions = this.map.points.visible ? this.map.positions : this.raw.positions
        if (!positions.length) {
            return
        }
        // the bulk of the map (2nd–98th percentile per axis): a few far specks don't zoom the view out
        const ranges = [0, 1, 2].map((axis) => percentileRange(positions, axis, 0.02, 0.98))
        const center = this.toWorld(new THREE.Vector3(...ranges.map(([lo, hi]) => (lo + hi) / 2)))
        const size = Math.hypot(...ranges.map(([lo, hi]) => hi - lo))
        // with a slice, the sliced box is what's framed
        const box = this.sliceBox()
        if (box) {
            this.viewer.frame(box.center, Math.max(3, box.size * 0.75))
            return
        }
        this.viewer.frame(center, Math.max(3, size * 0.75))
    }

    topDown() {
        const target = this.viewer.controls.target.clone()
        this.viewer.topDown(target, Math.max(4, this.viewer.camera.position.distanceTo(target)))
    }

    lookAt(target: [number, number, number], distance?: number, topDown = false) {
        const point = this.toWorld(new THREE.Vector3(...target))
        const far = distance ?? Math.max(3, this.viewer.camera.position.distanceTo(this.viewer.controls.target))
        if (topDown) {
            this.viewer.topDown(point, far)
        } else {
            this.viewer.frame(point, far)
        }
    }

    /** Where a map-frame point is on the page (css pixels), for tests and overlays. */
    toPage(x: number, y: number, z: number): [number, number] {
        return this.worldToPage(this.toWorld(new THREE.Vector3(x, y, z)))
    }

    /** Where a world point (the turned frame) is on the page. */
    worldToPage(point: THREE.Vector3): [number, number] {
        const rect = this.viewer.canvas.getBoundingClientRect()
        const v = point.clone().project(this.viewer.camera)
        return [rect.left + ((v.x + 1) / 2) * rect.width, rect.top + ((1 - v.y) / 2) * rect.height]
    }

    // ---- the map frame vs the world (the slicer's turn) ----

    #rootInverse(): THREE.Matrix4 {
        this.root.updateMatrixWorld()
        return this.root.matrixWorld.clone().invert()
    }

    /** map frame → world */
    toWorld(point: THREE.Vector3): THREE.Vector3 {
        this.root.updateMatrixWorld()
        return point.clone().applyMatrix4(this.root.matrixWorld)
    }

    /** world → map frame */
    toLocal(point: THREE.Vector3): THREE.Vector3 {
        return point.clone().applyMatrix4(this.#rootInverse())
    }

    /** The world point under a page pixel on the horizontal plane at `z` (null above the horizon). */
    pageToWorld(px: number, py: number, z: number): THREE.Vector3 | null {
        const rect = this.viewer.canvas.getBoundingClientRect()
        const ndc = new THREE.Vector2(((px - rect.left) / rect.width) * 2 - 1, -((py - rect.top) / rect.height) * 2 + 1)
        const ray = new THREE.Raycaster()
        ray.setFromCamera(ndc, this.viewer.camera)
        return ray.ray.intersectPlane(new THREE.Plane(new THREE.Vector3(0, 0, 1), -z), new THREE.Vector3())
    }

    // ---- the slicer ----

    /** Shows a slice: turns the map by its yaw and clips it to its box (in the turned frame); null shows everything.
     * `clipXY` false keeps x / y unclipped (while the crop is being picked). */
    setSlice(slice: Slice | null, clipXY = true) {
        this.slice = slice
        this.#clipXY = clipXY
        this.root.rotation.z = slice?.yaw ?? 0
        this.root.updateMatrixWorld()
        this.#applyClip()
        const big = 1e9
        // while the crop is being picked the 2D views aren't cropped either
        this.sliceStore.set({ slice: slice && !clipXY ? { ...slice, xMin: -big, xMax: big, yMin: -big, yMax: big } : slice })
    }

    /** Shows only the voxels between `band`'s heights (a floor's band in the floor model), within the slice; null
     * shows every floor again. A view, like the slice. */
    setFloorBand(band: [number, number] | null) {
        if (band?.[0] === this.#floorBand?.[0] && band?.[1] === this.#floorBand?.[1]) {
            return
        }
        this.#floorBand = band
        this.#applyClip()
    }

    get floorBand(): [number, number] | null {
        return this.#floorBand
    }

    /** Puts the orbit target (what zoom and orbit go around) at height `z` (map frame), the camera moved with it, so
     * picking a floor brings the view down (or up) to it: zooming then goes in on that floor, not the one it was on. */
    focusHeight(z: number) {
        const controls = this.viewer.controls
        const at = this.toWorld(this.toLocal(controls.target).setZ(z))
        const delta = at.clone().sub(controls.target)
        if (delta.lengthSq() < 1e-6) {
            return
        }
        controls.target.add(delta)
        this.viewer.camera.position.add(delta)
        controls.update()
        this.viewer.requestRender()
    }

    /** the heights the map is drawn between: the slice's min / max z and the floor band's, intersected */
    shownZ(): [number, number] {
        const slice = this.slice
        const big = 1e9
        return [Math.max(slice ? slice.zMin : -big, this.#floorBand ? this.#floorBand[0] : -big), Math.min(slice ? slice.zMax : big, this.#floorBand ? this.#floorBand[1] : big)]
    }

    /** whether a map-frame point is drawn: inside the shaders' clip box */
    #shown(x: number, y: number, z: number, [zMin, zMax]: [number, number]): boolean {
        const slice = this.slice
        if (z < zMin || z > zMax) {
            return false
        }
        if (!slice || !this.#clipXY) {
            return true
        }
        const [cos, sin] = [Math.cos(slice.yaw ?? 0), Math.sin(slice.yaw ?? 0)]
        const [tx, ty] = [cos * x - sin * y, sin * x + cos * y]
        return tx >= slice.xMin && tx <= slice.xMax && ty >= slice.yMin && ty <= slice.yMax
    }

    /** the shaders' clip box: the slice's (x, y in its turned frame) and the floor band's z, intersected */
    #applyClip() {
        const slice = this.slice
        const clipXY = this.#clipXY
        const big = 1e9
        const [zMin, zMax] = this.shownZ()
        for (const layer of [this.map, this.raw]) {
            setClipBox(layer.material, [slice && clipXY ? slice.xMin : -big, slice && clipXY ? slice.yMin : -big, zMin], [slice && clipXY ? slice.xMax : big, slice && clipXY ? slice.yMax : big, zMax])
        }
        this.viewer.requestRender()
    }

    /** The slice's box in the world: its center and diagonal. */
    sliceBox(): { center: THREE.Vector3; size: number } | null {
        const s = this.slice
        if (!s || s.xMax - s.xMin > 1e6) {
            return null
        }
        const center = new THREE.Vector3((s.xMin + s.xMax) / 2, (s.yMin + s.yMax) / 2, (s.zMin + s.zMax) / 2)
        return { center, size: Math.hypot(s.xMax - s.xMin, s.yMax - s.yMin, s.zMax - s.zMin) }
    }

    /** The voxels' bounds in the frame turned by `yaw` (1st–99th percentile) within a height band: a crop to start from. */
    turnedBounds(yaw: number, zMin = -Infinity, zMax = Infinity): [number, number, number, number] {
        const positions = this.map.positions
        const [c, s] = [Math.cos(yaw), Math.sin(yaw)]
        const xs: number[] = []
        const ys: number[] = []
        const step = Math.max(1, Math.floor(positions.length / 3 / 60000)) * 3
        for (let i = 0; i < positions.length; i += step) {
            const z = positions[i + 2]
            if (z < zMin || z > zMax) {
                continue
            }
            xs.push(c * positions[i] - s * positions[i + 1])
            ys.push(s * positions[i] + c * positions[i + 1])
        }
        if (!xs.length) {
            return [-1, -1, 1, 1]
        }
        const pick = (v: number[], q: number) => v.sort((a, b) => a - b)[Math.floor(q * (v.length - 1))]
        return [pick(xs, 0.01), pick(ys, 0.01), pick(xs, 0.99), pick(ys, 0.99)]
    }

    /** X-ray: every voxel a faint additive square, so seen from above the walls (many voxels deep) glow brightest. */
    setXray(on: boolean) {
        // the x-ray shows the voxels alone: annotations, paths and the gizmo step aside (and come back as they were)
        if (on !== this.#xray) {
            const others = [...this.root.children.filter((child) => child !== this.map.points), this.#gizmo.getHelper()]
            if (on) {
                this.#hidden = others.filter((child) => child.visible)
                this.#hidden.forEach((child) => (child.visible = false))
            } else {
                this.#hidden.forEach((child) => (child.visible = true))
                this.#hidden = []
            }
        }
        this.#xray = on
        const material = this.map.material
        if (on) {
            applyLook(material, { style: "square", size: this.voxelSize * 1.1, colorMode: "solid", axis: 2, rangeMin: null, rangeMax: null, solid: ANNOTATION_COLORS.xray, opacity: 0.09 }, this.map.range)
            material.transparent = true
            material.depthWrite = false
            material.depthTest = false
            material.blending = THREE.AdditiveBlending
            material.needsUpdate = true
        } else {
            material.depthTest = true
            this.applyLook()
        }
        this.viewer.requestRender()
    }

    get xray() {
        return this.#xray
    }

    /** Flies the camera to `position` looking at `target` (world) over `ms`, easing out. */
    flyTo(position: THREE.Vector3, target: THREE.Vector3, ms = 700): Promise<void> {
        const camera = this.viewer.camera
        const controls = this.viewer.controls
        const [p0, t0] = [camera.position.clone(), controls.target.clone()]
        const started = performance.now()
        return new Promise((resolve) => {
            const step = () => {
                const k = Math.min(1, (performance.now() - started) / ms)
                const e = 1 - Math.pow(1 - k, 3)
                camera.position.lerpVectors(p0, position, e)
                controls.target.lerpVectors(t0, target, e)
                camera.lookAt(controls.target)
                controls.update()
                this.viewer.requestRender()
                this.#cameraMoved()
                if (k < 1) {
                    requestAnimationFrame(step)
                } else {
                    this.onViewChange()
                    resolve()
                }
            }
            requestAnimationFrame(step)
        })
    }

    /** A camera that sees a world box [x0, y0, z0]–[x1, y1, z1] whole: from above (`topDown`) or at an angle. */
    viewOf(min: THREE.Vector3, max: THREE.Vector3, topDown: boolean): { position: THREE.Vector3; target: THREE.Vector3 } {
        const target = min.clone().add(max).multiplyScalar(0.5)
        const camera = this.viewer.camera
        const halfFov = THREE.MathUtils.degToRad(camera.fov) / 2
        const extentY = (max.y - min.y) / 2
        const extentX = (max.x - min.x) / 2 / camera.aspect
        const distance = Math.max(3, (Math.max(extentX, extentY) / Math.tan(halfFov)) * 1.15 + (max.z - min.z) / 2)
        const direction = topDown ? new THREE.Vector3(0, -0.001, 1) : new THREE.Vector3(0.35, -1, 0.95)
        return { position: target.clone().add(direction.normalize().multiplyScalar(distance)), target }
    }

    /** Where the camera looks on the horizontal plane at `z`: the camera's x, y, and the view's corners projected onto
     * the plane (a corner above the horizon is cut off at `far` meters). */
    footprint(z: number, far = 40): { camera: [number, number]; target: [number, number]; corners: [number, number][] } {
        const camera = this.viewer.camera
        camera.updateMatrixWorld()
        const corners: [number, number][] = []
        for (const [x, y] of [[-1, -1], [1, -1], [1, 1], [-1, 1]]) {
            const toward = new THREE.Vector3(x, y, 0.5).unproject(camera).sub(camera.position).normalize()
            let distance = toward.z < -1e-4 ? (z - camera.position.z) / toward.z : Infinity
            const flat = Math.hypot(toward.x, toward.y)
            if (!(distance > 0) || distance * flat > far) {
                distance = flat > 1e-6 ? far / flat : 0
            }
            corners.push([camera.position.x + toward.x * distance, camera.position.y + toward.y * distance])
        }
        // in the map frame (the root may be turned)
        const local = (x: number, y: number): [number, number] => {
            const v = this.toLocal(new THREE.Vector3(x, y, z))
            return [v.x, v.y]
        }
        const target = this.viewer.controls.target
        return { camera: local(camera.position.x, camera.position.y), target: local(target.x, target.y), corners: corners.map(([x, y]) => local(x, y)) }
    }

    /** Slides the camera so it looks at (x, y), keeping its height, angle and distance. */
    moveTargetTo(x: number, y: number) {
        const target = this.viewer.controls.target
        const to = this.toWorld(new THREE.Vector3(x, y, target.z))
        const delta = new THREE.Vector3(to.x - target.x, to.y - target.y, 0)
        target.add(delta)
        this.viewer.camera.position.add(delta)
        this.viewer.controls.update()
        this.viewer.requestRender()
        this.#cameraMoved()
        this.onViewChange()
    }

    /** What's reported to the server (and the agent): the camera, its view-projection matrix, the visible bounds. */
    viewState(): Record<string, unknown> {
        const camera = this.viewer.camera
        camera.updateMatrixWorld()
        this.root.updateMatrixWorld()
        // map frame → clip space, through the root's turn
        const viewProjection = new THREE.Matrix4().multiplyMatrices(camera.projectionMatrix, camera.matrixWorldInverse).multiply(this.root.matrixWorld)
        const frustum = new THREE.Frustum().setFromProjectionMatrix(viewProjection)
        const positions = this.map.points.visible ? this.map.positions : this.raw.positions
        const step = Math.max(1, Math.floor(positions.length / 3 / 60000)) * 3
        const min = [Infinity, Infinity, Infinity]
        const max = [-Infinity, -Infinity, -Infinity]
        const p = new THREE.Vector3()
        let seen = 0
        for (let index = 0; index < positions.length; index += step) {
            p.set(positions[index], positions[index + 1], positions[index + 2])
            if (frustum.containsPoint(p)) {
                seen++
                for (let axis = 0; axis < 3; axis++) {
                    min[axis] = Math.min(min[axis], positions[index + axis])
                    max[axis] = Math.max(max[axis], positions[index + axis])
                }
            }
        }
        const round = (v: number) => Math.round(v * 100) / 100
        const target = this.viewer.controls.target
        return {
            camera: {
                position: camera.position.toArray().map(round),
                target: target.toArray().map(round),
                fov: camera.fov,
                aspect: round(camera.aspect),
            },
            viewProjection: viewProjection.toArray(),
            visibleBounds: seen ? { min: min.map(round), max: max.map(round) } : null,
        }
    }

    // ---- screenshots for the agent ----

    /** The 3D view as a PNG data URL; `overlay` draws a labelled 1 m grid, axes and annotation labels on it. */
    capture(options: { overlay?: boolean; topDown?: boolean } = {}): string {
        const viewer = this.viewer
        const renderer = viewer.renderer
        if (!renderer) {
            throw new Error(`no 3D view to capture: ${viewer.webglError ?? "no WebGL"}`)
        }
        if (this.#mapPending) {
            // the agent asked for a picture of the 3D view while it's hidden: it shows the current map
            this.#mapPending = false
            this.map.set(this.map.positions as Float32Array)
            this.applyLook()
        }
        const camera = viewer.camera
        const saved = { position: camera.position.clone(), target: viewer.controls.target.clone() }
        if (options.topDown) {
            const target = viewer.controls.target.clone()
            camera.position.set(target.x, target.y - 0.001, target.z + Math.max(6, saved.position.distanceTo(saved.target)))
            camera.lookAt(target)
        }
        camera.updateMatrixWorld()
        renderer.render(viewer.scene, camera)
        const source = renderer.domElement
        const canvas = document.createElement("canvas")
        canvas.width = source.width
        canvas.height = source.height
        const context = canvas.getContext("2d")!
        context.fillStyle = "#06090f" // theme-ok: the agent's screenshot: the same in every theme
        context.fillRect(0, 0, canvas.width, canvas.height)
        context.drawImage(source, 0, 0)
        if (options.overlay) {
            this.#drawOverlay(context, canvas.width, canvas.height)
        }
        if (options.topDown) {
            camera.position.copy(saved.position)
            camera.lookAt(saved.target)
            viewer.controls.target.copy(saved.target)
            viewer.controls.update()
            viewer.requestRender()
        }
        return canvas.toDataURL("image/png")
    }

    #drawOverlay(context: CanvasRenderingContext2D, width: number, height: number) {
        const camera = this.viewer.camera
        const project = (x: number, y: number, z: number) => {
            const v = this.toWorld(new THREE.Vector3(x, y, z)).project(camera)
            return { x: (v.x + 1) / 2 * width, y: (1 - v.y) / 2 * height, visible: v.z > -1 && v.z < 1 }
        }
        const target = this.viewer.controls.target
        const span = Math.min(30, Math.ceil(camera.position.distanceTo(target) * 1.2))
        const floorZ = this.map.range[0]
        const scale = width / 1200
        context.lineWidth = Math.max(1, scale)
        context.font = `${Math.round(12 * Math.max(1, scale))}px ui-monospace, monospace`
        context.textBaseline = "middle"
        const cx = Math.round(target.x)
        const cy = Math.round(target.y)
        // grid lines every meter on the floor plane, labelled with their coordinate
        for (let offset = -span; offset <= span; offset++) {
            for (const axis of ["x", "y"] as const) {
                const fixed = axis === "x" ? cx + offset : cy + offset
                const a = axis === "x" ? project(fixed, cy - span, floorZ) : project(cx - span, fixed, floorZ)
                const b = axis === "x" ? project(fixed, cy + span, floorZ) : project(cx + span, fixed, floorZ)
                if (!a.visible || !b.visible) {
                    continue
                }
                context.strokeStyle = fixed === 0 ? "rgba(255, 95, 109, 0.85)" : offset % 5 === 0 ? "rgba(122, 240, 168, 0.45)" : "rgba(122, 240, 168, 0.18)" // theme-ok: the agent's screenshot: the same in every theme
                context.beginPath()
                context.moveTo(a.x, a.y)
                context.lineTo(b.x, b.y)
                context.stroke()
                if (Math.abs(offset) % 2 === 0) {
                    const label = axis === "x" ? project(fixed, cy, floorZ) : project(cx, fixed, floorZ)
                    if (label.visible && label.x > 0 && label.x < width && label.y > 0 && label.y < height) {
                        context.fillStyle = "rgba(216, 230, 244, 0.85)" // theme-ok: the agent's screenshot: the same in every theme
                        context.fillText(`${axis}=${fixed}`, label.x + 3, label.y - 7)
                    }
                }
            }
        }
        // axes at the origin
        const origin = project(0, 0, floorZ)
        for (const [dx, dy, dz, color, name] of [[1, 0, 0, "#ff5f6d", "+x"], [0, 1, 0, "#7af0a8", "+y"], [0, 0, 1, "#7fc8f8", "+z"]] as const) { // theme-ok: the agent's screenshot: the same in every theme
            const tip = project(dx, dy, floorZ + dz)
            if (origin.visible && tip.visible) {
                context.strokeStyle = color
                context.lineWidth = 3 * Math.max(1, scale)
                context.beginPath()
                context.moveTo(origin.x, origin.y)
                context.lineTo(tip.x, tip.y)
                context.stroke()
                context.fillStyle = color
                context.fillText(name, tip.x + 4, tip.y)
            }
        }
        // annotation labels with their ids
        const annotations = this.#annotations
        context.fillStyle = "#ffd166" // theme-ok: the agent's screenshot: the same in every theme
        for (const item of annotations?.boxes ?? []) {
            const at = project(item.box.center[0], item.box.center[1], item.box.center[2] + item.box.size[2] / 2)
            if (at.visible) {
                context.fillText(`[${item.label}]`, at.x, at.y - 10)
            }
        }
        for (const item of annotations?.points ?? []) {
            const at = project(...item.position)
            if (at.visible) {
                context.fillText(`• ${item.label}`, at.x, at.y)
            }
        }
        context.fillStyle = "rgba(216, 230, 244, 0.9)" // theme-ok: the agent's screenshot: the same in every theme
        context.fillText(`camera (${camera.position.toArray().map((v) => v.toFixed(1)).join(", ")}) → target (${target.toArray().map((v) => v.toFixed(1)).join(", ")}); grid 1 m on z=${floorZ.toFixed(2)}`, 10, height - 14)
    }
}
