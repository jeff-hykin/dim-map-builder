// Pure planning and validation helpers for the Generate modal's "Add corrected tf" step.
// Mirrors crates/mapping/src/correct.rs (`plan`) so the UI never proposes or submits a colliding
// root edge such as `world -> world` when the recording's odometry tree is already rooted at `world`.
import type { CloudChoice, FrameNode } from "./api.ts"

export interface CorrectedEdge {
    parent: string
    grandparent: string
    defaultGrandparent: string
    exists: boolean
    collides: boolean
}

export function normalizeFrame(name: string): string {
    return name.trim().replace(/^\/+/, "")
}

function inFrameTree(frames: FrameNode[], root: string, name: string): boolean {
    return frames.some((frame) => frame.root === root && frame.name === name)
}

/**
 * Picks the default frame name to insert above `parent` when `parent` has no parent yet.
 * Preserves `"world"` whenever `"world"` is not already in `parent`'s frame tree (the standard
 * `odom -> ...` case), and falls back to `${parent.name}_corrected` (then `_2`, `_3`, ...)
 * when `"world"` would collide with an existing frame in `parent`'s tree.
 */
export function defaultGrandparentFor(frames: FrameNode[], parent: FrameNode): string {
    if (!inFrameTree(frames, parent.root, "world")) {
        return "world"
    }
    const base = `${parent.name}_corrected`
    if (!inFrameTree(frames, parent.root, base)) {
        return base
    }
    for (let suffix = 2;; suffix++) {
        const candidate = `${base}_${suffix}`
        if (!inFrameTree(frames, parent.root, candidate)) {
            return candidate
        }
    }
}

/**
 * The edge a correction of `sensor` would write (mirrors crates/mapping/src/correct.rs `plan`
 * for the modal's live preview and request payload).
 */
export function edgeFor(frames: FrameNode[], sensor: string, grandparentName: string): CorrectedEdge | null {
    const byName = new Map(frames.map((f) => [f.name, f]))
    let at = byName.get(normalizeFrame(sensor))
    for (let guard = 0; at && guard < frames.length; guard++) {
        if (!at.parent) {
            return null
        }
        if (at.dynamic) {
            const parent = byName.get(at.parent)
            if (!parent) {
                return null
            }
            if (parent.parent) {
                return {
                    parent: parent.name,
                    grandparent: parent.parent,
                    defaultGrandparent: parent.parent,
                    exists: true,
                    collides: false,
                }
            }
            const defaultGrandparent = defaultGrandparentFor(frames, parent)
            const wanted = normalizeFrame(grandparentName)
            const grandparent = wanted || defaultGrandparent
            return {
                parent: parent.name,
                grandparent,
                defaultGrandparent,
                exists: false,
                collides: inFrameTree(frames, parent.root, grandparent),
            }
        }
        at = byName.get(at.parent)
    }
    return null
}

/**
 * The `grandparent` field to send to `generate/tf` or `generate/global-map`.
 * Always sends the resolved non-colliding name when adding a new root above `parent`, so the server
 * does not fall back from an empty string to `"world"` on a `world`-rooted recording.
 */
export function resolveTfGrandparent(edge: CorrectedEdge | null, configured: string | undefined): string {
    if (edge && !edge.exists) {
        return edge.grandparent
    }
    return configured ? normalizeFrame(configured) : ""
}

/**
 * Human-readable blocker when "Add corrected tf" cannot run with the current options, or null.
 * When `withOdometry` is true, dimSLAM creates `odom -> <root>` before correction runs, so a
 * missing cloud/edge before dimSLAM is not a blocker.
 */
export function tfRunProblem(params: {
    cloud: CloudChoice | undefined
    sensor: string
    edge: CorrectedEdge | null
    withOdometry: boolean
}): string | null {
    const { cloud, sensor, edge, withOdometry } = params
    if (edge && !edge.exists && edge.collides) {
        return `${edge.grandparent} is already in ${edge.parent}'s tree: pick another name for the frame above ${edge.parent}.`
    }
    if (withOdometry) {
        return null
    }
    if (!cloud) {
        return "No point cloud stream is placed in tf."
    }
    const sensorName = normalizeFrame(sensor)
    if (cloud.isRoot && !sensorName) {
        return `${cloud.stream} is in ${cloud.frame}, the root of its tree: pick the sensor's own frame or uncheck Add corrected tf.`
    }
    if (!edge) {
        return `Nothing moves ${sensorName || cloud.frame}: every edge above it is static.`
    }
    return null
}

/**
 * Whether opening Generate on a recording requires user action in Step 2 ("Add corrected tf"),
 * e.g. selecting a sensor frame for a root-frame cloud or unchecking correction.
 */
export function needsTfInputOnOpen(params: {
    useCorrectedTf: boolean
    tfCorrected: boolean
    odometryNeeded: boolean
    cloud: CloudChoice | undefined
    sensorFrame: string
    frames: FrameNode[]
    grandparent: string | undefined
}): boolean {
    const { useCorrectedTf, tfCorrected, odometryNeeded, cloud, sensorFrame, frames, grandparent } = params
    if (!useCorrectedTf || tfCorrected || odometryNeeded) {
        return false
    }
    const sensor = cloud?.isRoot ? sensorFrame : cloud?.frame ?? ""
    const edge = sensor ? edgeFor(frames, sensor, grandparent ?? "") : null
    return tfRunProblem({ cloud, sensor, edge, withOdometry: false }) !== null
}
