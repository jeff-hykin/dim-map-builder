// deno test frontend/src/core/generate_test.ts: Generate modal's corrected-tf edge defaults and validation.
import { deepStrictEqual, ok, strictEqual } from "node:assert"
import type { CloudChoice, FrameNode } from "./api.ts"
import { defaultGrandparentFor, edgeFor, needsTfInputOnOpen, resolveTfGrandparent, tfRunProblem } from "./generate.ts"

const node = (name: string, parent: string | null, root: string, dynamic: boolean, depth: number, children: string[] = []): FrameNode => ({
    name,
    parent,
    root,
    dynamic,
    depth,
    treeSize: 2,
    children,
})

const cloud = (overrides: Partial<CloudChoice> & { stream: string; frame: string }): CloudChoice => ({
    count: 10,
    inTf: true,
    isRoot: false,
    dynamic: true,
    depth: 1,
    treeSize: 2,
    mapLike: false,
    ...overrides,
})

Deno.test("odom-rooted recordings keep world -> odom as the default corrected edge", () => {
    const frames = [
        node("odom", null, "odom", false, 0, ["mid360_link"]),
        node("mid360_link", "odom", "odom", true, 1, ["camera"]),
        node("camera", "mid360_link", "odom", false, 2),
    ]
    const edge = edgeFor(frames, "mid360_link", "")
    deepStrictEqual(edge, {
        parent: "odom",
        grandparent: "world",
        defaultGrandparent: "world",
        exists: false,
        collides: false,
    })
    strictEqual(resolveTfGrandparent(edge, undefined), "world")
    strictEqual(tfRunProblem({ cloud: cloud({ stream: "lidar", frame: "mid360_link" }), sensor: "mid360_link", edge, withOdometry: false }), null)
    strictEqual(
        needsTfInputOnOpen({
            useCorrectedTf: true,
            tfCorrected: false,
            odometryNeeded: false,
            cloud: cloud({ stream: "lidar", frame: "mid360_link" }),
            sensorFrame: "",
            frames,
            grandparent: undefined,
        }),
        false,
    )
})

Deno.test("existing two-level trees replace the existing edge above odometry without adding a root", () => {
    const frames = [
        node("world", null, "world", false, 0, ["odom"]),
        node("odom", "world", "world", true, 1, ["base_link"]),
        node("base_link", "odom", "world", true, 2),
    ]
    const edge = edgeFor(frames, "base_link", "")
    deepStrictEqual(edge, {
        parent: "odom",
        grandparent: "world",
        defaultGrandparent: "world",
        exists: true,
        collides: false,
    })
    strictEqual(resolveTfGrandparent(edge, undefined), "")
})

Deno.test("world-rooted recordings propose world_corrected -> world instead of colliding world -> world", () => {
    const frames = [
        node("world", null, "world", false, 0, ["base_link"]),
        node("base_link", "world", "world", true, 1, ["lidar_link"]),
        node("lidar_link", "base_link", "world", false, 2),
    ]
    // non-root lidar under world -> base_link
    const edge = edgeFor(frames, "lidar_link", "")
    deepStrictEqual(edge, {
        parent: "world",
        grandparent: "world_corrected",
        defaultGrandparent: "world_corrected",
        exists: false,
        collides: false,
    })
    strictEqual(resolveTfGrandparent(edge, undefined), "world_corrected")
    strictEqual(resolveTfGrandparent(edge, ""), "world_corrected")
    strictEqual(resolveTfGrandparent(edge, "  ///  "), "world_corrected")
    strictEqual(
        needsTfInputOnOpen({
            useCorrectedTf: true,
            tfCorrected: false,
            odometryNeeded: false,
            cloud: cloud({ stream: "lidar", frame: "lidar_link", depth: 2 }),
            sensorFrame: "",
            frames,
            grandparent: undefined,
        }),
        false,
    )
})

Deno.test("world-rooted recordings still respect explicit non-colliding names and reject colliding ones", () => {
    const frames = [
        node("world", null, "world", false, 0, ["base_link"]),
        node("base_link", "world", "world", true, 1),
    ]
    const custom = edgeFor(frames, "base_link", "/survey")
    deepStrictEqual(custom, {
        parent: "world",
        grandparent: "survey",
        defaultGrandparent: "world_corrected",
        exists: false,
        collides: false,
    })
    strictEqual(resolveTfGrandparent(custom, "/survey"), "survey")

    for (const bad of ["world", "/world", " world ", "base_link", "/base_link"]) {
        const colliding = edgeFor(frames, "base_link", bad)
        ok(colliding && colliding.collides, `expected ${bad} to collide with world's tree`)
        const problem = tfRunProblem({ cloud: cloud({ stream: "lidar", frame: "base_link" }), sensor: "base_link", edge: colliding, withOdometry: false })
        ok(problem && problem.includes("already in world's tree"), `expected collision message for ${bad}: ${problem}`)
    }
})

Deno.test("fallback grandparent skips already-taken corrected names in the same tree", () => {
    const frames = [
        node("world", null, "world", false, 0, ["base_link", "world_corrected", "world_corrected_2"]),
        node("base_link", "world", "world", true, 1),
        node("world_corrected", "world", "world", false, 1),
        node("world_corrected_2", "world", "world", false, 1),
    ]
    strictEqual(defaultGrandparentFor(frames, frames[0]), "world_corrected_3")
    strictEqual(edgeFor(frames, "base_link", "")?.grandparent, "world_corrected_3")
})

Deno.test("world in a separate disconnected tree does not block world -> odom", () => {
    const frames = [
        node("odom", null, "odom", false, 0, ["base_link"]),
        node("base_link", "odom", "odom", true, 1),
        node("world", null, "world", false, 0, ["marker"]),
        node("marker", "world", "world", false, 1),
    ]
    const edge = edgeFor(frames, "base_link", "")
    strictEqual(edge?.grandparent, "world")
    strictEqual(edge?.collides, false)
})

Deno.test("root-frame world clouds require sensor selection when correction is on, then resolve cleanly", () => {
    const frames = [
        node("world", null, "world", false, 0, ["base_link"]),
        node("base_link", "world", "world", true, 1),
    ]
    const rootCloud = cloud({ stream: "lidar", frame: "world", isRoot: true, depth: 0 })

    // Before picking sensorFrame: surfaces input requirement instead of submitting an invalid job
    strictEqual(
        needsTfInputOnOpen({
            useCorrectedTf: true,
            tfCorrected: false,
            odometryNeeded: false,
            cloud: rootCloud,
            sensorFrame: "",
            frames,
            grandparent: undefined,
        }),
        true,
    )
    const missingSensor = tfRunProblem({ cloud: rootCloud, sensor: "", edge: null, withOdometry: false })
    ok(missingSensor && missingSensor.includes("root of its tree"))

    // After picking base_link: proposes world_corrected -> world and clears the blocker
    const edge = edgeFor(frames, "base_link", "")
    strictEqual(edge?.grandparent, "world_corrected")
    strictEqual(edge?.collides, false)
    strictEqual(tfRunProblem({ cloud: rootCloud, sensor: "base_link", edge, withOdometry: false }), null)
    strictEqual(resolveTfGrandparent(edge, undefined), "world_corrected")
})

Deno.test("dimSLAM odometry step is not blocked before odometry exists", () => {
    const frames = [node("lidar_link", null, "lidar_link", false, 0)]
    const staticCloud = cloud({ stream: "lidar", frame: "lidar_link", isRoot: true, dynamic: false, depth: 0 })
    strictEqual(tfRunProblem({ cloud: staticCloud, sensor: "", edge: null, withOdometry: true }), null)
    strictEqual(tfRunProblem({ cloud: undefined, sensor: "", edge: null, withOdometry: true }), null)
    strictEqual(
        needsTfInputOnOpen({
            useCorrectedTf: true,
            tfCorrected: false,
            odometryNeeded: true,
            cloud: staticCloud,
            sensorFrame: "",
            frames,
            grandparent: undefined,
        }),
        false,
    )
})
