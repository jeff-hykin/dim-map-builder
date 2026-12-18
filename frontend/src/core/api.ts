// Client for this app's backend (server/src/api.rs, at ./api: the same endpoints Desktop's agent calls), Desktop's shared recordings (../../gateways/desktop/recordings) and
// Desktop's Dimensional cloud uploads (../../gateways/dimos/cloud/account, ../../gateways/dimos/cloud/uploads).
import type { FloorModel } from "./slice.ts"
// @deno-types="../dim-app/source/events.d.ts"
import { appEvents } from "../dim-app/source/events.js"

export interface DesktopRecording {
    id: string
    name: string
    format: "mcap" | "db"
    size: number
    modified: number
    path: string
    writable: boolean
}

export interface RecordingStream {
    name: string
    type: string
    count: number
    start: number | null
    end: number | null
}

export interface RecordingMetadata extends DesktopRecording {
    start: number | null
    end: number | null
    duration: number | null
    streams: RecordingStream[]
}

export interface Box3 {
    center: [number, number, number]
    size: [number, number, number]
    yaw: number
}

export interface BoxAnnotation {
    id: string
    label: string
    box: Box3
    color?: string | null
    source: string
}

export interface PlaneAnnotation {
    id: string
    label: string
    center: [number, number, number]
    normal: [number, number, number]
    size: [number, number]
    source: string
}

export interface PointAnnotation {
    id: string
    label: string
    position: [number, number, number]
    source: string
}

export interface Floor {
    index: number
    name: string
    z: number
}

/** One of dimos's named locations (written into the recording as /named_locations on Save), in the map frame. */
export interface NamedLocation {
    id: string
    name: string
    position: [number, number, number]
    /** the frame_id the list is written with */
    frame: string
    /** the heading to face on arrival, radians about +z (map frame); null: any */
    yaw?: number | null
}

/** a zone: a polygon drawn on a storey, standing from `base` (the lowest floor inside it) up by `height` (to the
 * height asked for over the highest floor inside it), so a ramp under it is inside it whole */
export interface PrismAnnotation {
    id: string
    label: string
    floor: number
    /** "no-go": navigation stays out; "keep-in": navigation stays inside */
    kind: string
    polygon: [number, number][]
    base: number
    height: number
    source: string
}

/** a 2D map: a saved perspective on the 3D map (a storey, a height band, where it looks) */
export interface SavedView {
    id: string
    name: string
    floor: number
    follow: boolean
    zMin: number
    zMax: number
    center: [number, number] | null
    pixelsPerMeter: number | null
}

/** the slicer's view: map-frame z band, the turn that lines the walls up, and the crop in the turned frame */
export interface Slice {
    zMin: number
    zMax: number
    yaw: number
    xMin: number
    xMax: number
    yMin: number
    yMax: number
}

export interface Annotations {
    boxes: BoxAnnotation[]
    planes: PlaneAnnotation[]
    points: PointAnnotation[]
    floors: Floor[]
    prisms: PrismAnnotation[]
    views: SavedView[]
    slice?: Slice | null
    namedLocations?: NamedLocation[]
}

export interface PlanInfo {
    index: number
    z: number
    resolution: number
    origin: [number, number]
    width: number
    height: number
    free: number
    occupied: number
    unknown: number
}

export interface Progress {
    /** 0..1 over a job made of several steps */
    overall?: number
    stage: string
    stageIndex: number
    stageCount: number
    done: number
    total: number
    note: string
}

export interface Job {
    id: number
    session: string
    kind: "open" | "read" | "build" | "preview" | "save" | "tags" | "tf" | "globalMap" | "colors" | "premap" | "recordedMap"
    state: "running" | "done" | "failed" | "cancelled"
    progress: Progress | null
    fraction: number
    startedAt: number
    elapsed: number
    etaSeconds: number | null
    error: string | null
}

export interface BuildSummary {
    voxelSize: number
    worldFrame: string
    cloudStream: string
    scansUsed: number
    scansSkipped: number
    loops: number
    notes: string[]
    seconds: number
}

export interface BuildOptions {
    cloudStream: string
    worldFrame: string
    voxelSize: number
    maxRange: number
    loopClosure: boolean
    every: number
    tfTolerance: number
}

/** the recording open before the server last started: offered on the empty page, not loaded */
export interface LastSession {
    id: string
    name: string
    recordingId: string
    path: string
    writable: boolean
    stage: string
}

/** one of a recording's maps, as `api.maps` lists them */
export interface MapInfo {
    name: string
    /** when it was last saved into the recording, or null (generated but never saved) */
    savedAt: number | null
    saved: boolean
}

export interface RecordingMaps {
    maps: MapInfo[]
    /** the name a new map of this recording would get */
    default: string
    /** an .mcap with no index: its maps can't be listed without reading all of it */
    unindexed: boolean
}

export interface Session {
    id: string
    recordingId: string
    recordingPath: string
    writable: boolean
    /** when it isn't writable: the shell command that makes it so (chown / chmod) */
    writeFix?: string | null
    name: string
    /** what the map is saved under inside the recording: its streams go under it and its tf frame is `map/<name>` */
    mapName: string
    stage: "raw" | "map"
    build: BuildSummary | null
    buildOptions: BuildOptions | null
    transform: { translation: [number, number, number]; rotation: [number, number, number, number] }
    annotations: Annotations
    plans: PlanInfo[]
    view: Record<string, unknown> | null
    revision: number
    savedRevision: number
    savedAt: number | null
    history: string[]
    undoLabel: string | null
    redoLabel: string | null
    unsaved: boolean
    voxels: number
    mapVersion: number
    totalVoxels: number
    voxelSize: number | null
    bounds: [[number, number, number], [number, number, number]] | null
    job: Job | null
    /** why Generate runs dimSLAM over the recording first (a lidar + IMU and no odometry), or null */
    odometryPending: string | null
    /** the recording's own global_map cloud stream (its newest message can be the map, skipping Generate), or null */
    recordedMap: string | null
}

export type Region = { kind: "all" } | { kind: "view"; matrix: number[] } | ({ kind: "box" } & Box3)

export interface OpResult {
    label: string
    changed: number
    remaining: number
    preview?: [number, number, number][]
    /** a word on how it went (fill floor: the plane it filled on) */
    detail?: string
}

const here = (path: string) => new URL(path, location.href).href

async function call<T>(path: string, init?: RequestInit): Promise<T> {
    const response = await fetch(here(path), { headers: { "content-type": "application/json" }, ...init })
    const body = await response.json().catch(() => ({}))
    if (!response.ok) {
        throw new Error(body.error ?? `${response.status} ${response.statusText}`)
    }
    return body as T
}

const json = (body: unknown): RequestInit => ({ method: "POST", body: JSON.stringify(body) })

/** Desktop's shared recordings folder (docs/api.md in dimos-desktop). */
export const recordings = {
    list: () => call<{ dir: string; extraDirs: string[]; recordings: DesktopRecording[] }>("../../gateways/desktop/recordings"),
    /** a free path in Desktop's main recordings folder for a new file */
    create: (name: string, format: "db" | "mcap") => call<{ id: string; path: string }>("../../gateways/desktop/recordings", json({ name, format })),
    metadata: (id: string) => call<RecordingMetadata>(`../../gateways/desktop/recordings/${id.split("/").map(encodeURIComponent).join("/")}`),
}

export interface BrowseEntry {
    name: string
    path: string
    isDir: boolean
    size: number
    modified: number
    /** it and its folder take writes (the Generate steps and Save write into the recording) */
    writable: boolean
}

/** any folder on this machine (GET api/browse): a browser can't hand over a file's path, so the server lists them */
export const files = {
    /** `dir` empty = $HOME; a recording's path lists its folder with it `selected` */
    browse: (dir = "") => call<{ dir: string; parent: string | null; home: string; selected: string | null; entries: BrowseEntry[] }>(`api/browse?dir=${encodeURIComponent(dir)}`),
}

/** Dimensional cloud login (Desktop's dimos server, docs/api.md in dimos-desktop) */
export interface CloudAccount {
    loggedIn: boolean
    email: string | null
    scopes: string[] | null
    source: "env" | "stored" | null
    cloudUrl: string
    error: string | null
}

export type UploadState = "queued" | "uploading" | "done" | "failed" | "cancelled"

export interface Upload {
    id: string
    path: string
    name: string
    size: number
    robotId: string | null
    kind: string | null
    state: UploadState
    phase: string | null
    bytesDone: number
    bytesTotal: number
    rateBps: number | null
    etaSeconds: number | null
    uploadId: string | null
    skipped: boolean
    notice: string | null
    error: string | null
    errorCode: null | "not_logged_in" | "network" | "quota" | "file_missing" | "failed"
    log: string | null
    createdAt: number
    startedAt: number | null
    finishedAt: number | null
}

export const TOO_OLD_DESKTOP = "Uploading needs a newer dimOS Desktop (one with cloud uploads: the jeff/desktop_uploads branch or later)."

/** Desktop's own endpoints; a 404 / 405 means a Desktop from before they existed */
async function desktop<T>(path: string, init?: RequestInit): Promise<T> {
    const response = await fetch(here(path), { headers: { "content-type": "application/json" }, ...init })
    const body = await response.json().catch(() => ({}))
    if (response.status === 404 || response.status === 405) {
        throw new Error(TOO_OLD_DESKTOP)
    }
    if (!response.ok) {
        throw new Error(body.error ?? `${response.status} ${response.statusText}`)
    }
    return body as T
}

export const cloud = {
    account: () => desktop<CloudAccount>("../../gateways/dimos/cloud/account"),
}

/** Desktop's upload queue (GET, and what DELETE answers); its byPath (every file uploaded before) isn't used here */
export type UploadQueue = { uploads: Upload[]; waitingForLogin: boolean }

export const uploads = {
    list: () => desktop<UploadQueue>("../../gateways/dimos/cloud/uploads"),
    /** cancels a queued / running one, removes a finished one */
    remove: (id: string) => desktop<UploadQueue>(`../../gateways/dimos/cloud/uploads?id=${encodeURIComponent(id)}`, { method: "DELETE" }),
    retry: (id: string) => desktop<Upload>("../../gateways/dimos/cloud/uploads", { method: "POST", body: JSON.stringify({ retry: id }) }),
    clearFinished: () => desktop<UploadQueue>("../../gateways/dimos/cloud/uploads", { method: "DELETE" }),
}

/** a cloud stream the tf correction could follow (server: mapping::frames::CloudChoice) */
export interface CloudChoice {
    stream: string
    frame: string
    count: number
    inTf: boolean
    isRoot: boolean
    dynamic: boolean
    depth: number
    treeSize: number
    mapLike: boolean
}

export interface FrameNode {
    name: string
    parent: string | null
    dynamic: boolean
    depth: number
    root: string
    treeSize: number
    children: string[]
}

export interface TfPlan {
    cloudStream: string
    cloudFrame: string
    sensorFrame: string
    compensate: boolean
    parent: string
    odometryChild: string
    grandparent: string
    grandparentExists: boolean
    notes: string[]
}

/** GET api/sessions/{id}/generate: what the recording has for each generation step, the defaults, what ran last */
export interface GenerateStatus {
    format: "db" | "mcap"
    /** step 0, dimSLAM: offered (needed) for a lidar + IMU with no odometry whose lidar nothing in tf moves */
    odometry: {
        inputs: { lidar: string; imu: string } | null
        lidarFrame: string | null
        needed: boolean
        record: { at: number; lidar: string; imu: string; parent: string; child: string; poses: number; clouds: number; pathLength: number; startToEnd: number; notes: string[] } | null
    }
    tags: {
        images: { name: string; count: number }[]
        camera: string | null
        cameraInfo: { stream: string; frame: string; width: number; height: number } | null
        problem: string | null
        raw: number
        grouped: number
        markers: { id: number; sightings: number }[]
        record: { at: number; options: Record<string, any>; raw: number; grouped: number; images: number; markers: number[]; cameraStream: string } | null
        defaults: Record<string, any>
        /** every dictionary the detector knows, by OpenCV name: AprilTag families, then ArUco */
        dictionaries?: string[]
    }
    tf: {
        analysis: { frames: FrameNode[]; roots: string[]; clouds: CloudChoice[]; defaultCloud: string | null; edges: { parent: string; child: string; fixed: boolean; samples: number }[] }
        plan: TfPlan | null
        planProblem: string | null
        corrected: boolean
        stale: boolean
        record: { at: number; options: Record<string, any>; plan: TfPlan; samples: number; report: Record<string, any> } | null
        defaults: Record<string, any>
        highQuality: boolean
    }
    globalMap: {
        present: boolean
        lcmPath: string
        lcmExists: boolean
        rrdPath: string
        rrdExists: boolean
        stale: boolean
        record: { at: number; points: number; voxelSize: number; worldFrame: string; lcmPath: string; rrdPath: string | null } | null
        defaults: Record<string, any>
        rrdStreams: { name: string; enabled: boolean; hz: number }[]
    }
    /** camera colors on the map's voxels, after loop closure */
    colors: {
        /** the color camera the step would use (one with CameraInfo), null when the recording has none */
        camera: string | null
        stale: boolean
        record: { at: number; options: Record<string, any>; report: { cameraStream: string; cameraFrame: string; worldFrame: string; frames: number; skipped: number; colored: number; voxels: number }; tfAt: number | null } | null
        defaults: Record<string, any>
    }
    /** step 4: the GSC premap (keyframes, pose graph, scan context, landmarks under the map's name) */
    premap: {
        present: boolean
        stale: boolean
        record: { at: number; options: Record<string, any>; cloudStream: string; odometryStream: string; frame: string; worldFrame: string; scans: number; keyframes: number; unplaced: number; odometryEdges: number; loopEdges: number; landmarks: number; maxRangeM: number; scansFrom?: string; calibration?: string; calibrationOk?: boolean } | null
        defaults: Record<string, any>
        odometryStreams: string[]
    }
}

export const api = {
    state: () => call<{ active: string | null; session: Session | null; last: LastSession | null; recordingsDir: string }>("api/state"),
    /** which maps a recording already holds, for the map picker (before opening it) */
    maps: (path: string) => call<RecordingMaps>(`api/maps?path=${encodeURIComponent(path)}`),
    /** `map`: which of the recording's maps to open; a name it has none under starts a new one */
    open: (recording: { id: string; path: string; name: string; writable?: boolean; map?: string }) => call<Session>("api/open", json(recording)),
    session: (id: string) => call<Session>(`api/sessions/${id}`),
    discard: (id: string) => call(`api/sessions/${id}`, { method: "DELETE" }),
    points: async (id: string): Promise<Float32Array> => {
        const response = await fetch(here(`api/sessions/${id}/points.bin`))
        if (!response.ok) {
            throw new Error(`map: ${response.status}`)
        }
        return new Float32Array(await response.arrayBuffer())
    },
    /** RGBA per voxel of points() (camera colors; alpha 0 = no frame saw it), empty when the map has none */
    colors: async (id: string): Promise<Uint8Array> => {
        const response = await fetch(here(`api/sessions/${id}/colors.bin`))
        if (!response.ok) {
            throw new Error(`map colors: ${response.status}`)
        }
        return new Uint8Array(await response.arrayBuffer())
    },
    paths: (id: string) => call<{ raw?: number[][]; corrected?: number[][]; loops?: number[][][] }>(`api/sessions/${id}/paths`),
    /** null while the preview is still being made (a job is running for it) */
    preview: async (id: string): Promise<{ points: Float32Array; path: Float32Array } | null> => {
        const response = await fetch(here(`api/sessions/${id}/preview.bin`))
        if (response.status === 202) {
            return null
        }
        if (!response.ok) {
            throw new Error((await response.json().catch(() => ({}))).error ?? `preview: ${response.status}`)
        }
        const buffer = await response.arrayBuffer()
        const header = new Uint32Array(buffer, 0, 2)
        return { points: new Float32Array(buffer, 8, header[0] * 3), path: new Float32Array(buffer, 8 + header[0] * 12, header[1] * 3) }
    },
    buildDefaults: () => call<Record<string, any>>("api/build-defaults"),
    build: (id: string, options: Partial<BuildOptions>) => call<{ job: Job }>(`api/sessions/${id}/build`, json(options)),
    cancel: (id: string) => call(`api/sessions/${id}/job`, { method: "DELETE" }),
    /** streams a dropped file into `path` (a free path Desktop handed out) */
    importFile: async (path: string, file: File) => {
        const response = await fetch(here(`api/import?path=${encodeURIComponent(path)}`), { method: "PUT", body: file })
        const body = await response.json().catch(() => ({}))
        if (!response.ok) {
            throw new Error(body.error ?? `import: ${response.status}`)
        }
        return body as { path: string; size: number }
    },
    /** null while a job reads what the steps need (an "open" job, a "read" job or the preview's tf stage): load again
     * when it finishes (or the preview moves on to the scans) */
    generateStatus: async (id: string): Promise<GenerateStatus | null> => {
        const response = await fetch(here(`api/sessions/${id}/generate`))
        const body = await response.json().catch(() => ({}))
        if (!response.ok) {
            throw new Error(body.error ?? `${response.status} ${response.statusText}`)
        }
        return response.status === 202 ? null : (body as GenerateStatus)
    },
    generateOdometry: (id: string) => call<{ job: Job }>(`api/sessions/${id}/generate/odometry`, json({})),
    generateTags: (id: string, options: Record<string, unknown>) => call<{ job: Job }>(`api/sessions/${id}/generate/tags`, json(options)),
    generateTf: (id: string, options: Record<string, unknown>) => call<{ job: Job }>(`api/sessions/${id}/generate/tf`, json(options)),
    generateGlobal: (id: string, options: Record<string, unknown>) => call<{ job: Job }>(`api/sessions/${id}/generate/global-map`, json(options)),
    generateColors: (id: string, options: Record<string, unknown>) => call<{ job: Job }>(`api/sessions/${id}/generate/colors`, json(options)),
    generatePremap: (id: string, options: Record<string, unknown>) => call<{ job: Job }>(`api/sessions/${id}/generate/premap`, json(options)),
    useRecordedMap: (id: string, options: { stream?: string; voxelSize?: number } = {}) => call<{ job: Job }>(`api/sessions/${id}/generate/recorded-map`, json(options)),
    op: (id: string, op: string, region: Region, params: Record<string, unknown> = {}, preview = false) =>
        call<OpResult>(`api/sessions/${id}/op`, json({ op, region, params, preview })),
    modify: (id: string, body: Record<string, unknown>) => call<OpResult>(`api/sessions/${id}/modify`, json(body)),
    /** the name the map is saved under; a plain identifier (a letter, then letters, digits and underscores) */
    setMapName: (id: string, name: string) => call<{ mapName: string }>(`api/sessions/${id}/map-name`, { method: "PUT", body: JSON.stringify({ name }) }),
    setSlice: (id: string, slice: Slice | null) => call(`api/sessions/${id}/slice`, { method: "PUT", body: JSON.stringify(slice) }),
    alignment: (id: string) => call<{ yaw: number | null }>(`api/sessions/${id}/alignment`),
    floor: (id: string) => call<FloorModel>(`api/sessions/${id}/floor`),
    rotate: (id: string, degrees: number) => call(`api/sessions/${id}/transform`, json({ kind: "rotate", degrees })),
    level: (id: string) => call(`api/sessions/${id}/transform`, json({ kind: "level" })),
    add: (id: string, annotation: Record<string, unknown>) => call<{ id: string }>(`api/sessions/${id}/annotations`, json(annotation)),
    patch: (id: string, annotation: string, patch: Record<string, unknown>) =>
        call(`api/sessions/${id}/annotations/${annotation}`, { method: "PATCH", body: JSON.stringify(patch) }),
    remove: (id: string, annotation: string) => call(`api/sessions/${id}/annotations/${annotation}`, { method: "DELETE" }),
    fitBox: (id: string, box: Box3) => call<{ box: Box3; voxels: number }>(`api/sessions/${id}/fit-box`, json({ box })),
    plans: (id: string, multiFloor: boolean) => call<{ floors: Floor[] }>(`api/sessions/${id}/plans`, json({ multiFloor })),
    planUrl: (id: string, index: number, revision: number) => here(`api/sessions/${id}/plans/${index}.png?r=${revision}`),
    undo: (id: string) => call<{ undone: string | null }>(`api/sessions/${id}/undo`, { method: "POST" }),
    redo: (id: string) => call<{ redone: string | null }>(`api/sessions/${id}/redo`, { method: "POST" }),
    view: (id: string, view: Record<string, unknown>) => call(`api/sessions/${id}/view`, { method: "PUT", body: JSON.stringify(view) }),
    save: (id: string) => call<{ job: Job }>(`api/sessions/${id}/save`, { method: "POST" }),
    /** queues the recording in Desktop's upload queue; with saveFirst and unsaved edits, after a save job */
    upload: (id: string, saveFirst: boolean) => call<{ upload?: Upload; job?: Job }>(`api/sessions/${id}/upload`, json({ saveFirst })),
    deliverCapture: (request: number, dataUrl: string) => fetch(here(`api/captures/${request}`), { method: "POST", body: dataUrl }),
}

/** Server events: job progress, session changes, capture / camera requests from the agent. */
export function events(onEvent: (event: Record<string, any>) => void): () => void {
    return appEvents(onEvent, {
        onOpen: () => onEvent({ type: "connected" }),
        onClose: () => onEvent({ type: "disconnected" }),
    })
}
