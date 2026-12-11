// theme-test.html's stand-ins, installed before the app's modules run: a fixed clock and random, this page's own storage
// (the app's saved panels never leak in or out; Desktop's skin choice stays real), a zenoh connection that
// never connects anywhere, and a fetch that answers this app's API and Desktop's gateways from fixtures.ts. Anything
// else (the bundle's own files, share-viewer.js) goes to the real fetch.
import * as fixtures from "./fixtures.ts"
import type { Session } from "../core/api.ts"

// ---- clock and random ----
const RealDate = Date
const fixedMs = fixtures.NOW_SECONDS * 1000
class FixedDate extends RealDate {
    constructor(...args: unknown[]) {
        // deno-lint-ignore no-explicit-any
        super(...((args.length ? args : [fixedMs]) as [any]))
    }
    static override now() {
        return fixedMs
    }
}
globalThis.Date = FixedDate as DateConstructor
let seed = 0x2f6b1e
Math.random = () => {
    seed = (seed + 0x6d2b79f5) | 0
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed)
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
}

// ---- storage: Desktop's skin choice is real, the rest is this page's own ----
const SHARED = new Set(["dimos.theme", "portal.theme", "portal.corners"])
const own = new Map<string, string>()
const real = { get: Storage.prototype.getItem, set: Storage.prototype.setItem, remove: Storage.prototype.removeItem }
Storage.prototype.getItem = function (key: string) {
    return this !== localStorage || SHARED.has(key) ? real.get.call(this, key) : own.get(key) ?? null
}
Storage.prototype.setItem = function (key: string, value: string) {
    if (this !== localStorage || SHARED.has(key)) {
        real.set.call(this, key, value)
    } else {
        own.set(key, String(value))
    }
}
Storage.prototype.removeItem = function (key: string) {
    if (this !== localStorage || SHARED.has(key)) {
        real.remove.call(this, key)
    } else {
        own.delete(key)
    }
}

// ---- zenoh: connected, silent ----
const stateListeners = new Set<(state: string) => void>()
const fakeZenoh = new Proxy(
    {
        state: "connected",
        onState(listener: (state: string) => void) {
            stateListeners.add(listener)
            return () => stateListeners.delete(listener)
        },
    } as Record<string | symbol, unknown>,
    {
        get(target, prop) {
            if (prop in target) {
                return target[prop]
            }
            if (prop === "then") {
                return undefined
            }
            // subscribe*, onReconnect, publish*, close, query: do nothing (a subscription's unsubscribe too)
            return () => () => {}
        },
    },
)
;(globalThis as Record<symbol, unknown>)[Symbol.for("dim-app.zenoh")] = fakeZenoh

/** the connection drops (the "server isn't answering" alert) */
export function loseConnection() {
    ;(fakeZenoh as { state: string }).state = "lost"
    for (const listener of stateListeners) {
        listener("lost")
    }
}

// ---- fetch ----
export const backend: { session: Session | null } = { session: fixtures.session() }

const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } })
const realFetch = globalThis.fetch.bind(globalThis)

globalThis.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(input instanceof Request ? input.url : String(input), location.href)
    const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase()
    const path = url.pathname
    const api = /\/api\/(.*)$/.exec(path)?.[1]
    const gateway = /\/gateways\/(.*)$/.exec(path)?.[1]
    if (api !== undefined) {
        const session = backend.session
        if (api === "state") {
            return json({ active: session?.id ?? null, session, last: { id: "s0", name: "warehouse_loop.mcap", recordingId: "warehouse_loop.mcap", path: fixtures.RECORDINGS[1].path, writable: true, stage: "map" }, recordingsDir: "/Users/demo/.dimos/recordings" })
        }
        if (api === "maps") {
            return json(fixtures.MAPS)
        }
        if (api === "build-defaults") {
            return json(session?.buildOptions ?? {})
        }
        if (api === "browse") {
            return json({ dir: "/Users/demo/.dimos/recordings", parent: "/Users/demo/.dimos", home: "/Users/demo", selected: null, entries: fixtures.RECORDINGS.map((r) => ({ name: r.name, path: r.path, isDir: false, size: r.size, modified: r.modified, writable: r.writable })) })
        }
        const sessionPath = /^sessions\/[^/]+\/?(.*)$/.exec(api)
        if (sessionPath && session) {
            const rest = sessionPath[1]
            if (method !== "GET") {
                return json({})
            }
            switch (rest) {
                case "":
                    return json(session)
                case "points.bin":
                    return new Response(fixtures.MAP_POINTS.slice().buffer)
                case "paths":
                    return json(fixtures.PATHS)
                case "floor":
                    return json(fixtures.FLOOR_MODEL)
                case "generate":
                    return json(fixtures.GENERATE_STATUS)
                case "alignment":
                    return json({ yaw: 0 })
            }
        }
        return method === "GET" ? json({ error: "not in the theme test" }, 404) : json({})
    }
    if (gateway !== undefined) {
        if (gateway === "desktop/recordings") {
            return json({ dir: "/Users/demo/.dimos/recordings", extraDirs: [], recordings: fixtures.RECORDINGS })
        }
        if (gateway.startsWith("desktop/recordings/")) {
            return json(fixtures.METADATA)
        }
        if (gateway === "dimos/cloud/account") {
            return json({ loggedIn: true, email: "demo@example.com", scopes: ["upload"], source: "stored", cloudUrl: "https://cloud.example.com", error: null })
        }
        if (gateway === "dimos/cloud/uploads") {
            return json({ uploads: fixtures.UPLOADS, waitingForLogin: false })
        }
        return method === "GET" ? json({ error: "not in the theme test" }, 404) : json({})
    }
    return realFetch(input, init)
}
