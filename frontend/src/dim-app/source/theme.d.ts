// Types for theme.js
export { onDesktop, onTheme } from "./theme_client.d.ts"
export type { Theme, ThemeValues } from "./theme_client.d.ts"
export type Corners = "sharp" | "rounded" | "theme"
export type ThemeDetail = {
    dark: boolean
    theme: "portal" | "research"
    /** The theme this page shows ("portal", "research", a custom theme's id, …) */
    skin: string
    corners: Corners
}
export function desktopSkin(): string
export function corners(): Corners
export function isDark(): boolean
export function themeName(): "portal" | "research"
export const THEME_FONTS: string[]
export function themeFontsReady(): Promise<unknown>
export function initTheme(): "portal" | "research"
export function initInsets(): void
export function insets(): { top: number; bottom: number; left: number; right: number }
export function onThemeChange(
    listener: (detail: ThemeDetail) => void,
): () => boolean
export function themeColors(): {
    bg: string
    card: string
    fg: string
    mutedFg: string
    border: string
    primary: string
    ok: string
    warn: string
    danger: string
    info: string
    sceneBg: string
    sceneGrid: string
    sceneGridMajor: string
    cat: string[]
    mono: string
    sans: string
}
