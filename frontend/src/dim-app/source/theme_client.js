// The theme a page shows, picked per browser and followed live: Desktop's ui/src/dim-app/theme_client.ts as plain JS.
import { resolveTheme } from "./theme_resolve.js"

export const THEME_KEY = "dimos.theme"
export const DEFAULT_KEY = "dimos.theme.default"
export const LEGACY_KEY = "portal.theme"
const MIGRATED_KEY = "dimos.theme.migrated"
export const THEME_MESSAGE = "dimos-theme"
export const PREVIEW_STYLE = "dimos-theme-preview"
export const BASE_THEME = "portal"
/** A theme id: the file name of a built-in (Desktop's ui/themes/<id>.yaml) or a custom theme (<dimos home>/themes/<id>.yaml). */
export const THEME_ID = /^[a-z0-9-]+$/
const THEMES_API = "/gateways/desktop/themes"

/** @typedef {Pick<Storage, "getItem" | "setItem" | "removeItem">} Store */
/** @typedef {{ type: "dimos-theme", id?: string, preview?: string | null, version?: string | number }} ThemeMessage */
/** @typedef {{ id: string, preview: string | null, version: string | number | null }} ThemeState */
/** @typedef {import("./theme_resolve.js").Resolved} Resolved */
/** @typedef {{ id: string, name: string, dark: boolean, css: string, values: Record<string, Resolved> }} Theme */
/** @typedef {{ id: string, name: string, dark: boolean, vars: Record<string, string> }} VarsAnswer */

/** @returns {Store | null} */
const local = () => {
    try {
        return globalThis.localStorage ?? null
    } catch {
        return null
    }
}
const read = (store, key) => {
    try {
        return store?.getItem(key) ?? null
    } catch {
        return null
    }
}
const write = (store, key, value) => {
    try {
        if (value === null) {
            store?.removeItem(key)
        } else if (store?.getItem(key) !== value) {
            store?.setItem(key, value)
        }
    } catch {
        // storage unavailable: this page only
    }
}
/** Whether this page is one of Desktop's apps (served at /apps/<name>/, so Desktop's /theme.css and themes API are there). */
export function onDesktop() {
    return globalThis.location?.pathname.startsWith("/apps/") ?? false
}

const valid = (id) => (id && THEME_ID.test(id) ? id : null)

/** This browser's own pick, or null (it follows the device's default); the old per-device "portal.theme" is adopted once. */
export function chosenTheme(store = local()) {
    const id = valid(read(store, THEME_KEY))
    if (id || read(store, MIGRATED_KEY)) {
        return id
    }
    write(store, MIGRATED_KEY, "1")
    const old = read(store, LEGACY_KEY)
    // phosphor was renamed hackerman
    const migrated = valid(old === "phosphor" ? "hackerman" : old)
    write(store, THEME_KEY, migrated)
    return migrated
}

/** The device's default for new web users as last heard (null before this browser ever asked). */
export function cachedDefault(store = local()) {
    return valid(read(store, DEFAULT_KEY))
}

/** The theme this browser shows: its pick, else the device's default, else Portal. */
export function themeInEffect(store = local()) {
    return chosenTheme(store) ?? cachedDefault(store) ?? BASE_THEME
}

/** Saves this browser's pick (null: follow the device's default again) and shows it; never written to the device. */
export function chooseTheme(id, store = local()) {
    write(store, MIGRATED_KEY, "1")
    write(store, THEME_KEY, valid(id))
    const shown = themeInEffect(store)
    applyThemeId(shown, store)
    show({ ...state, id: shown })
    return shown
}

/** Remembers the device's default (GET /gateways/desktop/themes) for the next first paint; true when it changed. */
export function rememberDefault(id, store = local()) {
    const changed = cachedDefault(store) !== valid(id)
    write(store, DEFAULT_KEY, valid(id))
    return changed
}

/** html[data-skin] (the theme's block in /theme.css), and "portal.theme" kept equal to it for older SDKs. */
export function applyThemeId(id, store = local(), doc = globalThis.document) {
    const root = doc?.documentElement
    if (root && root.dataset.skin !== id) {
        root.dataset.skin = id
    }
    write(store, LEGACY_KEY, id)
}

/** A preview's CSS (the tweaker's unsaved values): html:root ties html[data-skin] and comes later, so it wins. */
export function previewCss(vars) {
    const lines = Object.entries(vars).filter(([name]) => name.startsWith("--dimos-desktop--")).map(([name, value]) =>
        `    ${name}: ${value};`
    )
    const dark = vars["--dimos-desktop--mode--dark"]
    if (dark !== undefined) {
        lines.unshift(`    color-scheme: ${dark.trim() === "0" ? "light" : "dark"};`)
    }
    return `html:root {\n${lines.join("\n")}\n}\n`
}

/** Puts a preview's CSS last in <head> (null removes it). */
export function applyPreview(css, doc = globalThis.document) {
    if (!doc) {
        return
    }
    let style = doc.getElementById(PREVIEW_STYLE)
    if (css === null) {
        style?.remove()
        return
    }
    if (!style) {
        style = doc.createElement("style")
        style.id = PREVIEW_STYLE
    }
    if (style.textContent !== css) {
        style.textContent = css
    }
    // always last, so it wins ties with stylesheets added later
    if (doc.head.lastElementChild !== style) {
        doc.head.append(style)
    }
}

/** Fetches /theme.css again (a custom theme changed); the old link goes once the new one has loaded, so nothing flashes. */
export function reloadThemeCss(version, doc = globalThis.document) {
    for (const link of Array.from(doc?.querySelectorAll?.('link[rel~="stylesheet"]') ?? [])) {
        const url = new URL(link.href, doc.baseURI)
        // Desktop's /theme.css (or /gateways/desktop/theme.css), not /shell/theme.css
        if (
            !/^(\/gateways\/desktop)?\/theme\.css$/.test(url.pathname) || url.searchParams.get("v") === String(version)
        ) {
            continue
        }
        url.searchParams.set("v", String(version))
        const fresh = link.cloneNode()
        fresh.href = url.pathname + url.search
        fresh.onload = fresh.onerror = () => link.remove()
        link.after(fresh)
    }
}

/** @returns {data is ThemeMessage} */
export function isThemeMessage(data) {
    return !!data && typeof data === "object" && data.type === THEME_MESSAGE
}

/** The state after a message from the shell (pure: what to show). @returns {ThemeState} */
export function nextState(current, message) {
    return {
        id: valid(message.id ?? null) ?? current.id,
        preview: message.preview === undefined ? current.preview : message.preview,
        version: message.version ?? current.version,
    }
}

/** @type {ThemeState} */
let state = { id: BASE_THEME, preview: null, version: null }
/** @type {Set<(state: ThemeState) => void>} */
const listeners = new Set()
let following = null

function show(next) {
    const changed = next.id !== state.id || next.preview !== state.preview || next.version !== state.version
    if (next.version !== null && next.version !== state.version) {
        reloadThemeCss(next.version)
    }
    state = next
    applyThemeId(next.id)
    applyPreview(next.preview)
    if (changed) {
        for (const listener of listeners) {
            try {
                listener(state)
            } catch (error) {
                console.error(error)
            }
        }
    }
}

/** Asks the device for its default for new web users (a page opened outside the shell; the shell does this for its frames). */
async function askDefault() {
    try {
        const response = await fetch(THEMES_API)
        const list = response.ok ? await response.json() : null
        if (list?.default && rememberDefault(list.default) && !chosenTheme()) {
            show({ ...state, id: themeInEffect() })
        }
    } catch {
        // a Desktop without the themes API: the cached default (or Portal)
    }
}

/** Starts following the theme on this page (idempotent): applies it now, then every change; returns its off. */
export function followTheme() {
    // off Desktop: Portal, with nothing to follow
    if (following || !globalThis.addEventListener || !onDesktop()) {
        return following ?? (() => {})
    }
    state = { ...state, id: themeInEffect() }
    applyThemeId(state.id)
    const onStorage = (event) => {
        if (event.key === null || event.key === THEME_KEY || event.key === DEFAULT_KEY) {
            show({ ...state, id: themeInEffect() })
        }
    }
    const onMessage = (event) => {
        // only the page that frames this one (the shell), or this page itself
        if (isThemeMessage(event.data) && (event.source === globalThis.parent || event.source === globalThis.self)) {
            show(nextState(state, event.data))
        }
    }
    addEventListener("storage", onStorage)
    addEventListener("message", onMessage)
    if (globalThis.parent && globalThis.parent !== globalThis.self) {
        // framed: the shell answers with what's in effect (the tweaker's preview, a newer theme list)
        try {
            globalThis.parent.postMessage({ type: "dimos-theme-hello" }, "*")
        } catch {
            // no parent to ask
        }
    } else {
        askDefault()
    }
    following = () => {
        removeEventListener("storage", onStorage)
        removeEventListener("message", onMessage)
        following = null
    }
    return following
}

/** What the page shows now. */
export const themeState = () => state

/** Calls `listener(state)` on every change of the theme in effect (its id, the tweaker's preview, the list); returns its off. */
export function onThemeState(listener) {
    followTheme()
    listeners.add(listener)
    return () => listeners.delete(listener)
}

/** A theme's merged variables (base + extends chain + its own) as the device declares them. @returns {Promise<VarsAnswer>} */
export async function fetchThemeVars(id, origin = globalThis.location?.origin ?? "") {
    const response = await fetch(`${origin}${THEMES_API}/${encodeURIComponent(id)}/vars`)
    if (!response.ok) {
        throw new Error(`theme ${id}: ${response.status}`)
    }
    return await response.json()
}

/** Variables declared as `--a: v` lines in a preview's CSS. */
export function varsOfCss(css) {
    return Object.fromEntries(
        [...css.matchAll(/(--dimos-desktop--[a-z0-9-]+)\s*:\s*([^;]+);/g)].map((match) => [match[1], match[2].trim()]),
    )
}

/** The theme as data: its declared variables as CSS text and every value worked out (theme_resolve.js). @returns {Theme} */
export function themeOf(answer, overrides = {}) {
    const vars = { ...answer.vars, ...overrides }
    const dark = "--dimos-desktop--mode--dark" in overrides
        ? overrides["--dimos-desktop--mode--dark"].trim() !== "0"
        : answer.dark
    return {
        id: answer.id,
        name: answer.name,
        dark,
        css: `:root {\n${Object.entries(vars).map(([name, value]) => `    ${name}: ${value};`).join("\n")}\n}\n`,
        values: resolveTheme(vars).values,
    }
}

/** Off Desktop or on one without the themes API: the variables the page's own stylesheets give it. @returns {VarsAnswer} */
export function pageVars(id, doc = globalThis.document) {
    if (!doc) {
        return { id, name: id, dark: true, vars: {} }
    }
    const style = getComputedStyle(doc.documentElement)
    const names = Array.from(style).filter((name) => name.startsWith("--dimos-desktop--"))
    const vars = Object.fromEntries(
        names.map((name) => [name, style.getPropertyValue(name).trim()]).filter(([, value]) => value),
    )
    return { id, name: id, dark: style.colorScheme.trim() !== "light", vars }
}

/** Calls `callback({id, name, dark, css, values})` now and on every theme change; returns its off. @param {(theme: Theme) => void} callback */
export function onTheme(callback) {
    const cache = new Map()
    let latest = 0
    const deliver = async (now) => {
        const call = ++latest
        const key = `${now.id}@${now.version ?? ""}`
        if (!cache.has(key) && onDesktop()) {
            cache.set(
                key,
                fetchThemeVars(now.id).catch((error) => {
                    cache.delete(key)
                    throw error
                }),
            )
        }
        const answer = await (cache.get(key) ?? Promise.reject()).catch(() => pageVars(now.id))
        // a newer change already went out
        if (call === latest) {
            callback(themeOf(answer, now.preview ? varsOfCss(now.preview) : {}))
        }
    }
    const off = onThemeState(deliver)
    deliver(state)
    return off
}
