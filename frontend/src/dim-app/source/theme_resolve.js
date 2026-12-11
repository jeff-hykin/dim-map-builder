// deno-lint-ignore-file
// deno-fmt-ignore-file
// @ts-nocheck
// https://github.com/dimensionalOS/dimos-desktop ui/tools/theme_resolve.ts at c4417b7e (c4417b7efeba456d225135b0bdf222ca156eda27), types stripped by tools/vendor_theme_resolve.js; do not edit
// Works out every theme variable up front (var, calc, color-mix, relative colors, gradients) into plain values; what it can't work out is refused.
class Unresolvable extends Error {
}
const fail = (message) => {
    throw new Unresolvable(message);
};
function parse(text) {
    let at = 0;
    const read = (inside) => {
        const nodes = [];
        while (at < text.length) {
            const char = text[at];
            if (/\s/.test(char)) {
                at++;
                continue;
            }
            if (char === ")") {
                if (!inside) {
                    fail("a ) without its (");
                }
                at++;
                return nodes;
            }
            if (char === "," || char === "/" || char === "*" || (char === "+" && /\s/.test(text[at + 1] ?? " "))) {
                nodes.push({ op: char });
                at++;
                continue;
            }
            if (char === "-" && /\s/.test(text[at + 1] ?? " ") && /\s/.test(text[at - 1] ?? " ")) {
                nodes.push({ op: "-" });
                at++;
                continue;
            }
            if (char === '"' || char === "'") {
                const end = text.indexOf(char, at + 1);
                if (end < 0) {
                    fail("a string that never ends");
                }
                nodes.push({ word: text.slice(at, end + 1) });
                at = end + 1;
                continue;
            }
            if (char === "(") {
                at++;
                nodes.push({ fn: "", args: read(true) });
                continue;
            }
            const word = /^[^\s(),/*"']+/.exec(text.slice(at))[0];
            at += word.length;
            if (text[at] === "(") {
                at++;
                const name = word.toLowerCase();
                if (name === "url") {
                    // a quoted url ends at its quote's ")" (a data: url's quoted text may hold ")")
                    const quote = text[at] === '"' || text[at] === "'" ? text.indexOf(text[at], at + 1) : at;
                    const end = text.indexOf(")", quote < 0 ? at : quote);
                    nodes.push({ word: `url(${text.slice(at, end)})` });
                    at = end + 1;
                }
                else {
                    nodes.push({ fn: name, args: read(true) });
                }
            }
            else {
                nodes.push({ word });
            }
        }
        if (inside) {
            fail("a ( that never closes");
        }
        return nodes;
    };
    return read(false);
}
const splitCommas = (nodes) => {
    const parts = [[]];
    for (const node of nodes) {
        if ("op" in node && node.op === ",") {
            parts.push([]);
        }
        else {
            parts.at(-1).push(node);
        }
    }
    return parts;
};
const NUMBER = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(px|%|deg|turn|rad)?$/i;
function number(node, vars = {}) {
    if ("word" in node) {
        const match = NUMBER.exec(node.word);
        if (match) {
            const unit = (match[2] ?? "").toLowerCase();
            const value = parseFloat(match[1]);
            return unit === "turn"
                ? { value: value * 360, unit: "deg" }
                : unit === "rad"
                    ? { value: (value * 180) / Math.PI, unit: "deg" }
                    : { value, unit };
        }
        if (node.word in vars) {
            return { value: vars[node.word], unit: "" };
        }
        if (node.word === "none") {
            return { value: 0, unit: "" };
        }
        fail(`"${node.word}" isn't a number known up front (no em, vh, … : they depend on where they're used)`);
    }
    if ("fn" in node && ["calc", "min", "max", "clamp"].includes(node.fn)) {
        if (node.fn === "calc") {
            return arithmetic(node.args, vars);
        }
        const values = splitCommas(node.args).map((part) => arithmetic(part, vars));
        const unit = values[0].unit;
        if (values.some((item) => item.unit !== unit)) {
            fail(`${node.fn}() mixes units`);
        }
        const raw = values.map((item) => item.value);
        const value = node.fn === "min"
            ? Math.min(...raw)
            : node.fn === "max"
                ? Math.max(...raw)
                : Math.min(Math.max(raw[1], raw[0]), raw[2]);
        return { value, unit };
    }
    return fail(`can't work out ${"fn" in node ? `${node.fn}()` : "this"} as a number`);
}
function arithmetic(nodes, vars) {
    // + - over * /, left to right
    let at = 0;
    const factor = () => {
        const node = nodes[at++] ?? fail("calc() ends early");
        if ("fn" in node && node.fn === "") {
            return arithmetic(node.args, vars);
        }
        return number(node, vars);
    };
    const term = () => {
        let left = factor();
        while (at < nodes.length && "op" in nodes[at] && ["*", "/"].includes(nodes[at].op)) {
            const op = nodes[at++].op;
            const right = factor();
            if (op === "*") {
                if (left.unit && right.unit) {
                    fail("calc() multiplies two units");
                }
                left = { value: left.value * right.value, unit: left.unit || right.unit };
            }
            else {
                if (right.unit) {
                    fail("calc() divides by a unit");
                }
                left = { value: left.value / right.value, unit: left.unit };
            }
        }
        return left;
    };
    let total = term();
    while (at < nodes.length) {
        const node = nodes[at++];
        if (!("op" in node) || !["+", "-"].includes(node.op)) {
            fail("calc() has something it can't add up");
        }
        const right = term();
        if (total.unit !== right.unit && total.value !== 0 && right.value !== 0) {
            fail(`calc() adds ${total.unit || "a number"} to ${right.unit || "a number"}`);
        }
        total = {
            value: node.op === "+" ? total.value + right.value : total.value - right.value,
            unit: total.unit || right.unit,
        };
    }
    return total;
}
const formatNumber = ({ value, unit }) => `${+value.toFixed(4)}${unit}`;
// ── colors
const NAMED = {
    black: "#000000",
    white: "#ffffff",
    red: "#ff0000",
    green: "#008000",
    blue: "#0000ff",
    yellow: "#ffff00",
    orange: "#ffa500",
    purple: "#800080",
    pink: "#ffc0cb",
    gray: "#808080",
    grey: "#808080",
    cyan: "#00ffff",
    magenta: "#ff00ff",
    silver: "#c0c0c0",
    gold: "#ffd700",
    navy: "#000080",
    teal: "#008080",
    maroon: "#800000",
    olive: "#808000",
    lime: "#00ff00",
    aqua: "#00ffff",
    fuchsia: "#ff00ff",
};
const toLinear = (c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
const toGamma = (c) => (c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055);
const clamp01 = (value) => Math.min(1, Math.max(0, value));
function rgbToOklab([r, g, b]) {
    const [lr, lg, lb] = [r, g, b].map(toLinear);
    const l = Math.cbrt(0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb);
    const m = Math.cbrt(0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb);
    const s = Math.cbrt(0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb);
    return [
        0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
    ];
}
function oklabToRgb([L, a, b]) {
    const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3;
    const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3;
    const s = (L - 0.0894841775 * a - 1.291485548 * b) ** 3;
    return [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
    ].map((channel) => clamp01(toGamma(channel)));
}
const toOklch = (rgb) => {
    const [L, a, b] = rgbToOklab(rgb);
    const C = Math.hypot(a, b);
    return [L, C, C < 1e-6 ? NaN : ((Math.atan2(b, a) * 180) / Math.PI + 360) % 360];
};
const fromOklch = ([L, C, H]) => oklabToRgb([L, C * Math.cos(((H || 0) * Math.PI) / 180), C * Math.sin(((H || 0) * Math.PI) / 180)]);
function hslToRgb(h, s, l) {
    const k = (n) => (n + h / 30) % 12;
    const a = s * Math.min(l, 1 - l);
    return [0, 8, 4].map((n) => l - a * Math.max(-1, Math.min(k(n) - 3, 9 - k(n), 1)));
}
function color(nodes) {
    if (nodes.length !== 1) {
        fail("expected one color");
    }
    const node = nodes[0];
    if ("word" in node) {
        const word = node.word.toLowerCase();
        if (word === "transparent") {
            return [0, 0, 0, 0];
        }
        const hex = NAMED[word] ?? (word.startsWith("#") ? word : null);
        if (!hex || !/^#([0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/.test(hex)) {
            return fail(`"${node.word}" isn't a color`);
        }
        const digits = hex.length <= 5 ? [...hex.slice(1)].map((digit) => digit + digit) : hex.slice(1).match(/../g);
        const [r, g, b, a = 255] = digits.map((pair) => parseInt(pair, 16));
        return [r / 255, g / 255, b / 255, a / 255];
    }
    if (!("fn" in node)) {
        return fail("expected a color");
    }
    if (node.fn === "color-mix") {
        return colorMix(node.args);
    }
    const args = node.args.filter((arg) => !("op" in arg && arg.op === ","));
    const slash = args.findIndex((arg) => "op" in arg && arg.op === "/");
    // the comma form rgba(r, g, b, a) gives its alpha as a fourth channel
    const commaAlpha = slash < 0 && args.length === 4 && node.args.some((arg) => "op" in arg && arg.op === ",");
    const channels = slash < 0 ? (commaAlpha ? args.slice(0, 3) : args) : args.slice(0, slash);
    const alphaNode = slash < 0 ? (commaAlpha ? args[3] : null) : args[slash + 1];
    const alphaOf = (vars = {}) => {
        if (!alphaNode) {
            return "alpha" in vars ? vars.alpha : 1;
        }
        const alpha = number(alphaNode, vars);
        return clamp01(alpha.unit === "%" ? alpha.value / 100 : alpha.value);
    };
    // relative: oklch(from <color> l c h [/ alpha]) and the same for oklab, rgb, hsl
    if (channels[0] && "word" in channels[0] && channels[0].word === "from") {
        const base = color([channels[1]]);
        const space = node.fn.replace(/a$/, "");
        const vars = { alpha: base[3] };
        if (space === "oklch") {
            ;
            [vars.l, vars.c, vars.h] = toOklch(base);
            vars.h = Number.isNaN(vars.h) ? 0 : vars.h;
        }
        else if (space === "oklab") {
            ;
            [vars.l, vars.a, vars.b] = rgbToOklab(base);
        }
        else if (space === "rgb") {
            ;
            [vars.r, vars.g, vars.b] = base.slice(0, 3).map((channel) => channel * 255);
        }
        else {
            return fail(`${node.fn}(from …) isn't supported (oklch, oklab and rgb are)`);
        }
        const [x, y, z] = channels.slice(2).map((channel) => number(channel, vars).value);
        const alpha = alphaOf(vars);
        const rgb = space === "oklch"
            ? fromOklch([x, y, z])
            : space === "oklab"
                ? oklabToRgb([x, y, z])
                : [x, y, z].map((channel) => clamp01(channel / 255));
        return [...rgb, alpha];
    }
    if (channels.length !== 3) {
        return fail(`${node.fn}() needs three channels`);
    }
    const [x, y, z] = channels.map((channel) => number(channel));
    const fraction = (item, full) => (item.unit === "%" ? item.value / 100 : item.value / full);
    const alpha = alphaOf();
    switch (node.fn) {
        case "rgb":
        case "rgba":
            return [clamp01(fraction(x, 255)), clamp01(fraction(y, 255)), clamp01(fraction(z, 255)), alpha];
        case "hsl":
        case "hsla":
            return [...hslToRgb(x.value, fraction(y, 100), fraction(z, 100)).map(clamp01), alpha];
        case "oklab":
            return [
                ...oklabToRgb([
                    fraction(x, 1),
                    y.unit === "%" ? (y.value / 100) * 0.4 : y.value,
                    z.unit === "%" ? (z.value / 100) * 0.4 : z.value,
                ]),
                alpha,
            ];
        case "oklch":
            return [
                ...fromOklch([fraction(x, 1), y.unit === "%" ? (y.value / 100) * 0.4 : y.value, z.value]),
                alpha,
            ];
    }
    return fail(`${node.fn}() isn't a color function this works out (rgb, hsl, oklab, oklch, color-mix are)`);
}
// color-mix(in <space>, a [p], b [p]): premultiplied alpha, percentages normalized as CSS Color 5 says
function colorMix(args) {
    const [method, first, second] = splitCommas(args);
    if (!method || !second || method[0] && !("word" in method[0] && method[0].word === "in")) {
        fail("color-mix() needs: in <space>, <color> [%], <color> [%]");
    }
    const space = method[1].word.toLowerCase();
    if (!["srgb", "oklab", "oklch"].includes(space)) {
        fail(`color-mix() in ${space} isn't supported (srgb, oklab, oklch are)`);
    }
    const side = (nodes) => {
        const percent = nodes.find((node) => "word" in node && /%$/.test(node.word) || "fn" in node && node.fn === "calc");
        return {
            rgba: color(nodes.filter((node) => node !== percent)),
            percent: percent ? number(percent).value : null,
        };
    };
    const a = side(first), b = side(second);
    let pa = a.percent ?? (b.percent === null ? 50 : 100 - b.percent);
    let pb = b.percent ?? 100 - pa;
    const sum = pa + pb;
    if (sum <= 0) {
        fail("color-mix() percentages add up to 0");
    }
    const alphaScale = Math.min(1, sum / 100);
    pa /= sum;
    pb /= sum;
    const alpha = a.rgba[3] * pa + b.rgba[3] * pb;
    const coords = (rgba) => (space === "oklab" ? rgbToOklab(rgba) : space === "oklch" ? toOklch(rgba) : rgba.slice(0, 3));
    const [ca, cb] = [coords(a.rgba), coords(b.rgba)];
    const mixed = [0, 1, 2].map((index) => {
        if (space === "oklch" && index === 2) {
            // hue: shorter arc; a missing hue (grey, transparent) takes the other's
            const [ha, hb] = [ca[2], cb[2]];
            if (Number.isNaN(ha)) {
                return hb;
            }
            if (Number.isNaN(hb)) {
                return ha;
            }
            const delta = ((hb - ha + 540) % 360) - 180;
            return (ha + delta * pb + 360) % 360;
        }
        // premultiplied: a transparent side adds no color
        const premultiplied = ca[index] * a.rgba[3] * pa + cb[index] * b.rgba[3] * pb;
        return alpha > 0 ? premultiplied / alpha : 0;
    });
    const rgb = space === "oklab" ? oklabToRgb(mixed) : space === "oklch" ? fromOklch(mixed) : mixed.map(clamp01);
    return [...rgb, alpha * alphaScale];
}
export const colorCss = ([r, g, b, a]) => {
    const hex = [r, g, b].map((channel) => Math.round(channel * 255).toString(16).padStart(2, "0")).join("");
    return a >= 0.9995
        ? `#${hex}`
        : `rgb(${[r, g, b].map((channel) => Math.round(channel * 255)).join(" ")} / ${+a.toFixed(3)})`;
};
// ── gradients
const GRADIENTS = [
    "linear-gradient",
    "radial-gradient",
    "conic-gradient",
    "repeating-linear-gradient",
    "repeating-radial-gradient",
    "repeating-conic-gradient",
];
const isColorStart = (nodes) => {
    try {
        color(nodes.slice(0, 1));
        return true;
    }
    catch {
        return false;
    }
};
function gradient(node) {
    const parts = splitCommas(node.args);
    const head = parts[0].length && !isColorStart(parts[0]) ? parts.shift() : [];
    const headCss = head.map((item) => text(item)).join(" ");
    const stops = stopsOf(parts);
    const css = `${node.fn}(${[headCss, stopsCss(stops)].filter(Boolean).join(", ")})`;
    return {
        kind: "gradient",
        css,
        type: node.fn.replace("repeating-", "").replace("-gradient", ""),
        repeating: node.fn.startsWith("repeating-"),
        head: headCss,
        stops,
    };
}
function stopsOf(parts) {
    const stops = parts.map((part) => {
        if (part.length === 1 && !isColorStart(part)) {
            return { hint: formatNumber(number(part[0])) };
        }
        return { color: color(part.slice(0, 1)), at: part.slice(1).map((item) => formatNumber(number(item))) };
    });
    if (stops.filter((stop) => "color" in stop).length < 2) {
        fail("a gradient needs at least two colors");
    }
    return stops;
}
const stopsCss = (stops) => stops.map((stop) => ("hint" in stop ? stop.hint : [colorCss(stop.color), ...stop.at].join(" "))).join(", ");
// a gradient's colors on their own: two or more comma-separated parts, each a color (or a position hint)
function isColorList(nodes) {
    const parts = splitCommas(nodes);
    if (parts.length < 2 || !isColorStart(parts[0])) {
        return false;
    }
    try {
        stopsOf(parts);
        return true;
    }
    catch {
        return false;
    }
}
/** A color list run the other way: the last color first, each position p at 100% - p. */
export function reversedStops(stops) {
    const flip = (at) => (at.endsWith("%") ? `${+(100 - parseFloat(at)).toFixed(4)}%` : at);
    return [...stops].reverse().map((stop) => "hint" in stop ? { hint: flip(stop.hint) } : { color: stop.color, at: [...stop.at].reverse().map(flip) });
}
export const reversedListCss = (stops) => stopsCss(reversedStops(stops));
// functions kept as written, their arguments worked out (timing functions and filters)
const KEEP = new Set(["cubic-bezier", "steps", "blur", "brightness", "contrast", "drop-shadow", "grayscale", "hue-rotate", "invert", "opacity", "saturate", "sepia"]);
function text(node) {
    if ("op" in node) {
        return node.op;
    }
    if ("word" in node) {
        try {
            return colorCss(color([node]));
        }
        catch {
            if (NUMBER.test(node.word)) {
                return formatNumber(number(node));
            }
            return node.word;
        }
    }
    if (["calc", "min", "max", "clamp"].includes(node.fn)) {
        try {
            return formatNumber(number(node));
        }
        catch (error) {
            // math on lengths only the page knows (vw, em, …) stays math: its var()s are already worked out
            if (!(error instanceof Unresolvable) || !/known up front/.test(error.message)) {
                throw error;
            }
            return `${node.fn}(${join(node.args)})`;
        }
    }
    if (GRADIENTS.includes(node.fn)) {
        return gradient(node).css;
    }
    if (KEEP.has(node.fn)) {
        return `${node.fn}(${join(node.args)})`;
    }
    return colorCss(color([node]));
}
const join = (nodes) => nodes.map(text).join(" ").replace(/ ,/g, ",").replace(/ \/ /g, " / ");
/** Every variable worked out (values: name → Resolved), and each one that couldn't be, with why. */
export function resolveTheme(vars) {
    const values = {};
    const problems = [];
    const visiting = new Set();
    const resolveName = (name) => {
        if (name in values) {
            return values[name].css;
        }
        if (!(name in vars)) {
            fail(`${name} isn't set`);
        }
        if (visiting.has(name)) {
            fail(`${name} depends on itself`);
        }
        visiting.add(name);
        // var() first, by text, the way CSS substitutes it
        const substituted = vars[name].replace(/var\(\s*(--[a-z0-9-]+)\s*(?:,[^)]*)?\)/gi, (_, ref) => resolveName(ref));
        if (/var\(/i.test(substituted)) {
            fail("a var() with a fallback that holds another var() isn't supported");
        }
        const nodes = parse(substituted);
        let resolved;
        if (nodes.length === 1 && "fn" in nodes[0] && GRADIENTS.includes(nodes[0].fn)) {
            resolved = gradient(nodes[0]);
        }
        else if (isColorList(nodes)) {
            // a gradient's colors on their own ("#a, #b 40%, #c"): whatever uses it picks linear, radial, …
            const stops = stopsOf(splitCommas(nodes));
            resolved = { kind: "list", css: stopsCss(stops), stops };
        }
        else if (nodes.length === 1 && isColorStart(nodes)) {
            const rgba = color(nodes);
            resolved = { kind: "color", css: colorCss(rgba), rgba };
        }
        else {
            resolved = { kind: "other", css: join(nodes) };
        }
        visiting.delete(name);
        values[name] = resolved;
        return resolved.css;
    };
    for (const name of Object.keys(vars)) {
        try {
            resolveName(name);
        }
        catch (error) {
            visiting.clear();
            if (!(error instanceof Unresolvable)) {
                throw error;
            }
            problems.push({ name, message: error.message });
        }
    }
    return { values, problems };
}
