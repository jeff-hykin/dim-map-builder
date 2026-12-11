// dim-app theme: the app looks like dimOS Desktop around it, in this browser's theme, and keeps following it.
//
//     import "./theme.css"   // (or <link rel="stylesheet" href=".../theme.css">)
//     import { initTheme, onTheme, onThemeChange, themeColors } from "./dim-app/source/theme.js"
//     initTheme()                                   // Desktop's /theme.css + html[data-skin], body.science [+ .dark]
//     onTheme(({ values }) => renderer.setClearColor(values["--dimos-desktop--view--bg"].css))
//     .drive-bar { bottom: calc(12px + var(--dim-inset-bottom)) }   // initTheme() also keeps --dim-inset-* current
//
// All theme values live in dimOS Desktop: it serves every theme's variables as /theme.css (an app at /apps/<name>/
// reaches it as ../../theme.css), and theme.css here holds only components written against them. Each browser picks
// its own theme (theme_client.js: localStorage "dimos.theme", else the device's default); initTheme() links Desktop's
// stylesheet, sets html[data-skin] to it and html[data-corners] from Desktop's corners ("portal.corners"), and follows
// every change (the storage event, and the shell's "dimos-theme" message). The theme's color-scheme picks theme.css's
// light or dark structural rules (body.science.dark). Off Desktop: theme.css's bundled Portal tokens.
import { followTheme, onDesktop, onThemeState, themeState } from "./theme_client.js"
export { onDesktop, onTheme } from "./theme_client.js"

const CORNERS_KEY = "portal.corners"
const DESKTOP_THEME = "/theme.css"
const listeners = new Set()
let installed = false

function stored(key) {
    try {
        return localStorage.getItem(key)
    } catch {
        return null
    }
}

/** The theme this page shows ("portal", "research", a custom theme's id, …): this browser's pick, else the device's default; "portal" off Desktop. */
export function desktopSkin() {
    if (!onDesktop()) {
        return "portal"
    }
    followTheme()
    return themeState().id
}

/** True when the page is dark: the skin's color-scheme (its tokens) is dark. */
export function isDark() {
    return getComputedStyle(document.documentElement).colorScheme.trim() !== "light"
}

/** "portal" (dark) or "research" (light): which of theme.css's structural rule sets applies. */
export function themeName() {
    return isDark() ? "portal" : "research"
}

/** Desktop's corners setting: "sharp", "rounded", or "theme" (the skin's own). */
export function corners() {
    const value = onDesktop() && stored(CORNERS_KEY)
    return value === "sharp" || value === "rounded" ? value : "theme"
}

/** Links Desktop's theme stylesheet (once, first in <head>, so the app's own CSS still wins ties). */
function linkDesktopTheme() {
    if (!onDesktop() || document.querySelector("link[data-dim-desktop-theme]")) {
        return
    }
    const link = document.createElement("link")
    link.rel = "stylesheet"
    link.href = DESKTOP_THEME
    link.dataset.dimDesktopTheme = ""
    link.addEventListener("load", apply)
    document.head.prepend(link)
}

function apply() {
    const root = document.documentElement
    root.dataset.skin = desktopSkin()
    const corner = corners()
    if (corner === "theme") {
        delete root.dataset.corners
        root.style.removeProperty("--dim-corner-radius")
    } else {
        root.dataset.corners = corner
        root.style.setProperty("--dim-corner-radius", corner === "rounded" ? "10px" : "0px")
    }
    const style = getComputedStyle(root)
    const dark = style.colorScheme.trim() !== "light"
    root.dataset.dimTheme = dark ? "portal" : "research"
    root.toggleAttribute(
        "data-dim-square",
        /^0(px)?$/.test(style.getPropertyValue("--dimos-desktop--effect--radius-lg").trim()),
    )
    if (document.body) {
        document.body.classList.add("science")
        document.body.classList.toggle("dark", dark)
    }
    const detail = { dark, theme: dark ? "portal" : "research", skin: desktopSkin(), corners: corner }
    for (const listener of listeners) {
        try {
            listener(detail)
        } catch (error) {
            console.error(error)
        }
    }
    dispatchEvent(new CustomEvent("dim-theme", { detail }))
}

/** The theme's faces (theme.css @font-face); loading starts in initTheme, so no view shows a fallback first. */
export const THEME_FONTS = [
    '400 14px "Inter"',
    '500 14px "Inter"',
    '600 14px "Inter"',
    '400 14px "IBM Plex Mono"',
    '500 14px "IBM Plex Mono"',
    '400 14px "Instrument Serif"',
    'italic 400 14px "Instrument Serif"',
    '400 14px "Michroma"',
]

/** Resolves when every face of the theme has loaded (or failed). */
export function themeFontsReady() {
    try {
        return Promise.allSettled(
            THEME_FONTS.map((font) => document.fonts.load(font)),
        ).then(() => document.fonts.ready)
    } catch {
        return Promise.resolve()
    }
}

/** Applies Desktop's theme now and keeps following it. Safe to call more than once. */
export function initTheme() {
    if (!installed) {
        installed = true
        initInsets()
        themeFontsReady()
        linkDesktopTheme()
        // a new theme (this browser's pick, the device's default, the tweaker's preview) comes through theme_client.js
        if (onDesktop()) {
            onThemeState(apply)
        }
        // Desktop saving new corners (in its own page or another tab) is a storage event here
        addEventListener("storage", (event) => {
            if (event.key === null || event.key === CORNERS_KEY) {
                apply()
            }
        })
        if (!document.body) {
            document.addEventListener("DOMContentLoaded", apply, { once: true })
        }
    }
    apply()
    signalReady()
    return themeName()
}

let readySent = false
/** Tells Desktop (the page around an app's frame) that the app has painted in its theme, so the shell fades the frame
 * in now instead of waiting for the frame's load event: `{type: "dimos-ready"}`, once, two frames after initTheme(). */
function signalReady() {
    if (readySent || globalThis.parent === globalThis.self) {
        return
    }
    readySent = true
    requestAnimationFrame(() =>
        requestAnimationFrame(() => {
            try {
                parent.postMessage({ type: "dimos-ready" }, location.origin)
            } catch {
                // not Desktop's origin: nothing to tell
            }
        })
    )
}

const INSET_SIDES = ["top", "bottom", "left", "right"]
let insetsInstalled = false

/**
 * How much of the page Desktop's shell covers (its floating dock over the bottom edge), as `--dim-inset-top/bottom/
 * left/right` on :root, in px; 0 when not inside Desktop. The shell posts `{type: "dimos-inset", top, bottom, left,
 * right}` on load and on every change; this asks for it once too, in case the page started listening late.
 * `initTheme()` calls it. Keep controls, panels and the ends of scrolling lists above `var(--dim-inset-bottom)`.
 */
export function initInsets() {
    if (insetsInstalled) {
        return
    }
    insetsInstalled = true
    const root = document.documentElement
    for (const side of INSET_SIDES) {
        if (!root.style.getPropertyValue(`--dim-inset-${side}`)) {
            root.style.setProperty(`--dim-inset-${side}`, "0px")
        }
    }
    addEventListener("message", (event) => {
        const data = event.data
        if (event.origin !== location.origin || data?.type !== "dimos-inset" || event.source !== parent) {
            return
        }
        for (const side of INSET_SIDES) {
            const value = Number(data[side])
            root.style.setProperty(`--dim-inset-${side}`, `${Number.isFinite(value) && value > 0 ? value : 0}px`)
        }
    })
    try {
        if (parent !== globalThis) {
            parent.postMessage({ type: "dimos-inset-request" }, location.origin)
        }
    } catch {
        // no parent to ask
    }
}

/** The current insets in px, `{ top, bottom, left, right }` (all 0 outside Desktop). */
export function insets() {
    const style = document.documentElement.style
    return Object.fromEntries(
        INSET_SIDES.map((side) => [side, parseFloat(style.getPropertyValue(`--dim-inset-${side}`)) || 0]),
    )
}

/** Calls `listener({ dark, theme, skin, corners })` on every change. Returns an unsubscribe function. */
export function onThemeChange(listener) {
    listeners.add(listener)
    return () => listeners.delete(listener)
}

/** The current palette's colors, for canvases, charts and 3D scenes (read from theme.css's variables). */
export function themeColors() {
    const style = getComputedStyle(document.body ?? document.documentElement)
    const read = (name) => style.getPropertyValue(name).trim()
    return {
        bg: read("--dimos-desktop--primary--bg--page"),
        card: read("--dimos-desktop--overlay--card"),
        fg: read("--dimos-desktop--primary--fg--normal"),
        mutedFg: read("--dimos-desktop--primary--fg--muted"),
        border: read("--dimos-desktop--line--normal"),
        primary: read("--dimos-desktop--primary--fg--accent"),
        ok: read("--dimos-desktop--primary--fg--ok"),
        warn: read("--dimos-desktop--primary--fg--warn"),
        danger: read("--dimos-desktop--primary--fg--danger"),
        info: read("--dimos-desktop--primary--fg--info"),
        sceneBg: read("--dimos-desktop--view--bg"),
        sceneGrid: read("--dimos-desktop--view--grid"),
        sceneGridMajor: read("--dimos-desktop--view--grid-major"),
        cat: [
            read("--dimos-desktop--chart--1"),
            read("--dimos-desktop--chart--2"),
            read("--dimos-desktop--chart--3"),
            read("--dimos-desktop--chart--4"),
        ],
        mono: read("--dimos-desktop--font--mono"),
        sans: read("--dimos-desktop--font--body"),
    }
}
