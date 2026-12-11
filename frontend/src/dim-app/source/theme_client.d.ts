// Types for theme_client.js
import type { Resolved } from "./theme_resolve.d.ts"
type Store = Pick<Storage, "getItem" | "setItem" | "removeItem">
export declare const THEME_KEY: "dimos.theme"
export declare const DEFAULT_KEY: "dimos.theme.default"
export declare const LEGACY_KEY: "portal.theme"
export declare const THEME_MESSAGE: "dimos-theme"
export declare const PREVIEW_STYLE: "dimos-theme-preview"
export declare const BASE_THEME: "portal"
export declare const THEME_ID: RegExp
export type ThemeMessage = { type: "dimos-theme"; id?: string; preview?: string | null; version?: string | number }
export type ThemeState = { id: string; preview: string | null; version: string | number | null }
/** Each variable worked out: `{kind: "color", css, rgba}`, `{kind: "gradient" | "list", css, stops}` or `{kind: "other", css}`. */
export type ThemeValues = Record<string, Resolved>
/** What `onTheme` gives: the theme's id and name, its mode, its variables as CSS text, and every value worked out. */
export type Theme = { id: string; name: string; dark: boolean; css: string; values: ThemeValues }
export type VarsAnswer = { id: string; name: string; dark: boolean; vars: Record<string, string> }
export function onDesktop(): boolean
export function chosenTheme(store?: Store | null): string | null
export function cachedDefault(store?: Store | null): string | null
export function themeInEffect(store?: Store | null): string
export function chooseTheme(id: string | null, store?: Store | null): string
export function rememberDefault(id: string, store?: Store | null): boolean
export function applyThemeId(id: string, store?: Store | null, doc?: Document): void
export function previewCss(vars: Record<string, string>): string
export function applyPreview(css: string | null, doc?: Document): void
export function reloadThemeCss(version: string | number, doc?: Document): void
export function isThemeMessage(data: unknown): data is ThemeMessage
export function nextState(current: ThemeState, message: ThemeMessage): ThemeState
export function followTheme(): () => void
export function themeState(): ThemeState
export function onThemeState(listener: (state: ThemeState) => void): () => boolean
export function fetchThemeVars(id: string, origin?: string): Promise<VarsAnswer>
export function varsOfCss(css: string): Record<string, string>
export function themeOf(answer: VarsAnswer, overrides?: Record<string, string>): Theme
export function pageVars(id: string, doc?: Document): VarsAnswer
/** Calls `callback(theme)` when the page loads and on every theme change; returns a function that stops it. */
export function onTheme(callback: (theme: Theme) => void): () => boolean
