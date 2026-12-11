// Types for theme_resolve.js (Desktop's ui/tools/theme_resolve.ts)
export type Rgba = [r: number, g: number, b: number, a: number] // sRGB 0..1, alpha 0..1
export type Stop = { color: Rgba; at: string[] } | { hint: string }
export type Resolved =
    | { kind: "color"; css: string; rgba: Rgba }
    | { kind: "gradient"; css: string; type: string; repeating: boolean; head: string; stops: Stop[] }
    | { kind: "list"; css: string; stops: Stop[] }
    | { kind: "other"; css: string }
export type ResolveResult = { values: Record<string, Resolved>; problems: { name: string; message: string }[] }
export const colorCss: (rgba: Rgba) => string
export function reversedStops(stops: Stop[]): Stop[]
export const reversedListCss: (stops: Stop[]) => string
/** Every variable worked out (var, calc, color-mix, relative colors, gradients), or a problem for what can't be. */
export function resolveTheme(vars: Record<string, string>): ResolveResult
