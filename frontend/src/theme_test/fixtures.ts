// Fixed sample data for theme-test.html: a two-room floor (voxels, floor model, paths), a session over it with one of
// each annotation, the recordings, maps, generate status and uploads. Nothing here is random or reads a clock.
import type { Annotations, DesktopRecording, GenerateStatus, Job, RecordingMaps, RecordingMetadata, Session, Upload } from "../core/api.ts"
import type { FloorModel } from "../core/slice.ts"
// each step's defaults as the app's server (v0.3.16) answers them (GET api/sessions/{id}/generate)
import DEFAULTS from "./generate_defaults.json" with { type: "json" }

/** the page's clock (seconds): every "saved 3 h ago" is measured from here */
export const NOW_SECONDS = 1_795_000_000
/** the usual map voxel (the 2D view rasters at 5 cm) */
export const VOXEL = 0.05

/** 12 m × 8 m, two rooms and a hall: floor, outer walls, two inner walls with doorways, a table and a shelf */
export function mapPoints(): Float32Array {
    const out: number[] = []
    // voxel centers (a map's points sit mid-cell, so the 2D raster bins each into one cell)
    const add = (x: number, y: number, z: number) => out.push(+(x + VOXEL / 2).toFixed(3), +(y + VOXEL / 2).toFixed(3), +(z + VOXEL / 2).toFixed(3))
    const [width, depth, wallHeight] = [12, 8, 2.4]
    const steps = (from: number, to: number) => {
        const list: number[] = []
        for (let i = Math.round(from / VOXEL); i <= Math.round(to / VOXEL); i++) {
            list.push(i * VOXEL)
        }
        return list
    }
    for (const x of steps(0, width)) {
        for (const y of steps(0, depth)) {
            add(x, y, 0)
        }
    }
    const wall = (x0: number, y0: number, x1: number, y1: number, doors: [number, number][] = []) => {
        const length = Math.hypot(x1 - x0, y1 - y0)
        for (const along of steps(0, length)) {
            if (doors.some(([a, b]) => along >= a - 1e-6 && along <= b + 1e-6)) {
                continue
            }
            const x = x0 + ((x1 - x0) * along) / length
            const y = y0 + ((y1 - y0) * along) / length
            for (const z of steps(VOXEL, wallHeight)) {
                add(x, y, z)
            }
        }
    }
    wall(0, 0, width, 0)
    wall(width, 0, width, depth)
    wall(width, depth, 0, depth)
    wall(0, depth, 0, 0, [[3, 4.2]])
    wall(5, 0, 5, depth, [[2, 3.2]])
    wall(5, 5, width, 5, [[3.5, 4.7]])
    // a table (top) and a shelf (block)
    for (const x of steps(7.5, 9.1)) {
        for (const y of steps(1.5, 2.5)) {
            add(x, y, 0.8)
        }
    }
    for (const x of steps(1, 1.4)) {
        for (const y of steps(5.5, 7.5)) {
            for (const z of steps(VOXEL, 1.6)) {
                if (x < 1.05 || x > 1.35 || y < 5.55 || y > 7.45 || z > 1.55) {
                    add(x, y, z)
                }
            }
        }
    }
    return new Float32Array(out)
}

export const MAP_POINTS = mapPoints()
export const VOXEL_COUNT = MAP_POINTS.length / 3

export const FLOOR_MODEL: FloorModel = (() => {
    const [cell, width, height] = [0.5, 26, 18]
    const count = width * height
    const inside = (index: number) => {
        const [column, row] = [index % width, Math.floor(index / width)]
        return column >= 1 && column <= 24 && row >= 1 && row <= 16
    }
    return {
        mapVersion: 1,
        cell,
        origin: [-0.5, -0.5],
        width,
        height,
        storeys: [{ level: 0, band: [-0.5, 2.6], heights: Array.from({ length: count }, (_, i) => (inside(i) ? 0 : null)), measured: Array.from({ length: count }, (_, i) => (inside(i) && i % 7 !== 0 ? 1 : 0)) }],
    }
})()

const corrected: number[][] = [
    [1.5, 1.5, 0.3], [3, 1.4, 0.3], [4.2, 2.6, 0.3], [5, 2.6, 0.3], [6.5, 2.6, 0.3], [8.5, 3.6, 0.3], [10.5, 3, 0.3],
    [10.8, 1.2, 0.3], [9, 0.8, 0.3], [9, 4.2, 0.3], [9.1, 5.4, 0.3], [9.5, 6.8, 0.3], [7, 6.7, 0.3], [6, 4.5, 0.3],
    [5, 2.6, 0.3], [3, 3.6, 0.3], [2.5, 6, 0.3], [1.6, 3.6, 0.3], [1.5, 1.6, 0.3],
]
export const PATHS = {
    corrected,
    raw: corrected.map(([x, y, z], i) => [x + i * 0.02, y - i * 0.015, z]),
    loops: [[[1.5, 1.6, 0.3], [1.5, 1.5, 0.3]], [[5, 2.6, 0.3], [5, 2.6, 0.3]], [[9, 0.8, 0.3], [9, 4.2, 0.3]]],
}

export const ANNOTATIONS: Annotations = {
    boxes: [
        { id: "box1", label: "table", box: { center: [8.3, 2, 0.4], size: [1.7, 1.1, 0.85], yaw: 0 }, source: "user" },
        { id: "box2", label: "shelf", box: { center: [1.2, 6.5, 0.8], size: [0.5, 2.1, 1.65], yaw: 0 }, source: "agent" },
    ],
    planes: [{ id: "plane1", label: "door", center: [5, 2.6, 1], normal: [1, 0, 0], size: [1.2, 2], source: "user" }],
    points: [{ id: "point1", label: "charger", position: [11.5, 7.5, 0.1], source: "agent" }],
    floors: [{ index: 0, name: "Ground floor", z: 0 }],
    prisms: [
        { id: "prism1", label: "couch", floor: 0, kind: "no-go", polygon: [[6.2, 6], [8.4, 6], [8.4, 7.4], [6.2, 7.4]], base: 0, height: 0.9, source: "user" },
        { id: "prism2", label: "Kitchen", floor: 0, kind: "keep-in", polygon: [[5.3, 0.3], [11.7, 0.3], [11.7, 4.7], [5.3, 4.7]], base: 0, height: 2, source: "user" },
        { id: "prism3", label: "Stairwell", floor: 0, kind: "no-go", polygon: [[0.3, 0.3], [2.2, 0.3], [2.2, 2.4], [0.3, 2.4]], base: 0, height: 2, source: "user" },
    ],
    views: [
        { id: "view1", name: "Whole floor", floor: 0, follow: true, zMin: 0.1, zMax: 1.8, center: [6, 4], pixelsPerMeter: 40 },
        { id: "view2", name: "Kitchen close-up", floor: 0, follow: false, zMin: 0.2, zMax: 1.2, center: [8.5, 2.5], pixelsPerMeter: 90 },
    ],
    slice: null,
    namedLocations: [
        { id: "loc1", name: "front door", position: [0.4, 3.6, 0], frame: "map", yaw: 0 },
        { id: "loc2", name: "fridge", position: [11.2, 4.2, 0], frame: "map", yaw: 3.1 },
    ],
}

export const RUNNING_JOB: Job = {
    id: 7,
    session: "s1",
    kind: "build",
    state: "running",
    progress: { overall: 0.62, stage: "ray-tracing scans", stageIndex: 2, stageCount: 4, done: 1240, total: 2000, note: "front lidar" },
    fraction: 0.62,
    startedAt: NOW_SECONDS - 95,
    elapsed: 95,
    etaSeconds: 58,
    error: null,
}

export function session(patch: Partial<Session> = {}): Session {
    return {
        id: "s1",
        recordingId: "office_walk.db",
        recordingPath: "/Users/demo/.dimos/recordings/office_walk.db",
        writable: true,
        writeFix: null,
        name: "office_walk.db",
        mapName: "office",
        stage: "map",
        build: { voxelSize: VOXEL, worldFrame: "world", cloudStream: "lidar", scansUsed: 1980, scansSkipped: 20, loops: 3, notes: [], seconds: 41.5 },
        buildOptions: { cloudStream: "lidar", worldFrame: "world", voxelSize: VOXEL, maxRange: 12, loopClosure: true, every: 1, tfTolerance: 0.05 },
        transform: { translation: [0, 0, 0], rotation: [0, 0, 0, 1] },
        annotations: ANNOTATIONS,
        plans: [],
        view: null,
        revision: 4,
        savedRevision: 2,
        savedAt: NOW_SECONDS - 3 * 3600,
        history: ["generate the map", "erase", "add a box"],
        undoLabel: "add a box",
        redoLabel: null,
        unsaved: true,
        voxels: VOXEL_COUNT,
        mapVersion: 1,
        totalVoxels: VOXEL_COUNT,
        voxelSize: VOXEL,
        bounds: [[0, 0, 0], [12, 8, 2.4]],
        job: null,
        odometryPending: null,
        recordedMap: null,
        ...patch,
    }
}

export const RECORDINGS: DesktopRecording[] = [
    { id: "office_walk.db", name: "office_walk.db", format: "db", size: 1_840_000_000, modified: NOW_SECONDS - 3 * 3600, path: "/Users/demo/.dimos/recordings/office_walk.db", writable: true },
    { id: "warehouse_loop.mcap", name: "warehouse_loop.mcap", format: "mcap", size: 6_420_000_000, modified: NOW_SECONDS - 2 * 86400, path: "/Users/demo/.dimos/recordings/warehouse_loop.mcap", writable: true },
    { id: "lab_stairs.db", name: "lab_stairs.db", format: "db", size: 912_000_000, modified: NOW_SECONDS - 9 * 86400, path: "/Users/demo/.dimos/recordings/lab_stairs.db", writable: false },
]

export const METADATA: RecordingMetadata = {
    ...RECORDINGS[0],
    start: NOW_SECONDS - 4 * 3600,
    end: NOW_SECONDS - 4 * 3600 + 612,
    duration: 612,
    streams: [
        { name: "lidar", type: "sensor_msgs.PointCloud2", count: 6120, start: null, end: null },
        { name: "odom", type: "nav_msgs.Odometry", count: 30600, start: null, end: null },
        { name: "tf", type: "tf2_msgs.TFMessage", count: 61200, start: null, end: null },
        { name: "color_image", type: "sensor_msgs.Image", count: 9180, start: null, end: null },
    ],
}

export const MAPS: RecordingMaps = {
    maps: [{ name: "office", savedAt: NOW_SECONDS - 3 * 3600, saved: true }, { name: "office_v2", savedAt: null, saved: false }],
    default: "office",
    unindexed: false,
}

export const GENERATE_STATUS: GenerateStatus = {
    format: "db",
    odometry: { inputs: null, lidarFrame: "lidar", needed: false, record: null },
    tags: {
        images: [{ name: "color_image", count: 9180 }],
        camera: "color_image",
        cameraInfo: { stream: "camera_info", frame: "camera_optical", width: 1280, height: 720 },
        problem: null,
        raw: 214,
        grouped: 6,
        markers: [{ id: 3, sightings: 51 }, { id: 7, sightings: 38 }, { id: 12, sightings: 22 }],
        record: { at: NOW_SECONDS - 3 * 3600, options: {}, raw: 214, grouped: 6, images: 9180, markers: [3, 7, 12], cameraStream: "color_image" },
        defaults: DEFAULTS.tags,
        dictionaries: DEFAULTS.dictionaries,
    },
    tf: {
        analysis: {
            frames: [
                { name: "world", parent: null, dynamic: false, depth: 0, root: "world", treeSize: 4, children: ["odom"] },
                { name: "odom", parent: "world", dynamic: false, depth: 1, root: "world", treeSize: 4, children: ["base_link"] },
                { name: "base_link", parent: "odom", dynamic: true, depth: 2, root: "world", treeSize: 4, children: ["lidar"] },
                { name: "lidar", parent: "base_link", dynamic: false, depth: 3, root: "world", treeSize: 4, children: [] },
            ],
            roots: ["world"],
            clouds: [{ stream: "lidar", frame: "lidar", count: 6120, inTf: true, isRoot: false, dynamic: false, depth: 3, treeSize: 4, mapLike: false }],
            defaultCloud: "lidar",
            edges: [{ parent: "world", child: "odom", fixed: true, samples: 1 }, { parent: "odom", child: "base_link", fixed: false, samples: 30600 }, { parent: "base_link", child: "lidar", fixed: true, samples: 1 }],
        },
        plan: { cloudStream: "lidar", cloudFrame: "lidar", sensorFrame: "lidar", compensate: false, parent: "world", odometryChild: "base_link", grandparent: "world", grandparentExists: true, notes: [] },
        planProblem: null,
        corrected: true,
        stale: false,
        record: null,
        defaults: DEFAULTS.tf,
        highQuality: false,
    },
    globalMap: {
        present: true,
        lcmPath: "office_walk.global_map.lcm",
        lcmExists: true,
        rrdPath: "office_walk.rrd",
        rrdExists: false,
        stale: false,
        record: { at: NOW_SECONDS - 3 * 3600, points: VOXEL_COUNT, voxelSize: VOXEL, worldFrame: "world", lcmPath: "office_walk.global_map.lcm", rrdPath: null },
        defaults: DEFAULTS.globalMap,
        rrdStreams: [{ name: "lidar", enabled: true, hz: 2 }, { name: "color_image", enabled: false, hz: 1 }],
    },
    colors: { camera: "color_image", stale: false, record: null, defaults: { cameraStream: "", cameraInfoStream: "", every: 3, maxRange: 6, minRange: 0.3 } },
    premap: { present: false, stale: false, record: null, defaults: DEFAULTS.premap, odometryStreams: ["odom"] },
}

const upload = (patch: Partial<Upload>): Upload => ({
    id: "u0",
    path: "/Users/demo/.dimos/recordings/office_walk.db",
    name: "office_walk.db",
    size: 1_840_000_000,
    robotId: "go2-office",
    kind: "recording",
    state: "queued",
    phase: null,
    bytesDone: 0,
    bytesTotal: 0,
    rateBps: null,
    etaSeconds: null,
    uploadId: null,
    skipped: false,
    notice: null,
    error: null,
    errorCode: null,
    log: null,
    createdAt: NOW_SECONDS - 600,
    startedAt: null,
    finishedAt: null,
    ...patch,
})

export const UPLOADS: Upload[] = [
    upload({ id: "u1", state: "uploading", phase: "upload", bytesDone: 772_800_000, bytesTotal: 1_840_000_000, rateBps: 18_400_000, etaSeconds: 58, startedAt: NOW_SECONDS - 42 }),
    upload({ id: "u2", name: "warehouse_loop.mcap", path: "/Users/demo/.dimos/recordings/warehouse_loop.mcap", size: 6_420_000_000 }),
    upload({ id: "u3", name: "lab_stairs.db", path: "/Users/demo/.dimos/recordings/lab_stairs.db", state: "done", bytesDone: 912_000_000, bytesTotal: 912_000_000, finishedAt: NOW_SECONDS - 3600 }),
    upload({ id: "u4", name: "yard.db", path: "/Users/demo/.dimos/recordings/yard.db", state: "failed", error: "The connection to the cloud dropped", errorCode: "network", finishedAt: NOW_SECONDS - 7200 }),
]
