// Fails in seconds, before `nix build`, when something the build only checks minutes in is stale. Run it before a build
// or a release (CI runs it first; so does r2_push_app_prebuilts):
//   deno task check-locks
// - each deno.lock agrees with its deno.json: the flake's own `deno install --frozen`, on a copy of the files it gets
// - each Cargo.lock agrees with its Cargo.toml (`cargo metadata --locked`)
// - each fixed-output hash in flake.nix was refreshed since what it hashes last changed. The hash itself can't be checked
//   without fetching, so `deno task update-hashes` records the sha256 of each one's inputs in nix_hash_inputs.json and
//   this compares that with the files now
const root = new URL("..", import.meta.url)
const at = (file: string) => new URL(file, root)

/** the flake's `deno install --frozen` derivations: the folder their files are from, those files, the extra arguments */
const denoInstalls = [
    { dir: "frontend", files: ["deno.json", "deno.lock"], args: [] },
]
/** the Cargo.toml of each Cargo.lock */
const cargoManifests = ["Cargo.toml"]

/**
 * a fixed-output hash in flake.nix (one per system, or one for all) and what it's a hash of: whole files, a deno.lock's
 * npm packages (all a node_modules holds), or the https URLs a file names
 */
type FixedOutput = { attr: string; perSystem: boolean; files?: string[]; npmIn?: string; urlsIn?: string }
export const fixedOutputs: FixedOutput[] = [
    { attr: "frontendModules", perSystem: true, npmIn: "frontend/deno.lock" },
    { attr: "frontendEsm", perSystem: false, urlsIn: "frontend/deno.json" },
]
export const system = `${Deno.build.arch}-${Deno.build.os}`
const stampsFile = at("nix_hash_inputs.json")

/** sha256 (hex) of what `output` is a hash of; `read` gives a file's text (the working tree's by default) */
export async function inputsDigest(output: FixedOutput, read = (file: string) => Deno.readTextFile(at(file))) {
    const parts: string[] = []
    for (const file of output.files ?? []) {
        parts.push(file, await read(file))
    }
    if (output.npmIn) {
        const lock = JSON.parse(await read(output.npmIn) || "{}")
        const specifiers = Object.entries(lock.specifiers ?? {}).filter(([specifier]) => specifier.startsWith("npm:"))
        parts.push(JSON.stringify([specifiers, lock.npm ?? {}]))
    }
    if (output.urlsIn) {
        // the prefetch fetches these (dimos-react's source, pinned to a tag or commit) and what they import
        parts.push(...[...new Set((await read(output.urlsIn)).match(/https:\/\/[^"]+/g) ?? [])].sort())
    }
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(parts.join("\0")))
    return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("")
}

function readStamps(): Record<string, string | Record<string, string>> {
    try {
        return JSON.parse(Deno.readTextFileSync(stampsFile))
    } catch (error) {
        if (error instanceof Deno.errors.NotFound) {
            return {}
        }
        throw error
    }
}

/** update-hashes calls this once `attr`'s hash in flake.nix is right for this system */
export async function recordInputs(attr: string) {
    const output = fixedOutputs.find((each) => each.attr === attr)!
    const stamps = readStamps()
    const digest = await inputsDigest(output)
    if (output.perSystem) {
        const bySystem = { ...stamps[attr] as Record<string, string>, [system]: digest }
        stamps[attr] = Object.fromEntries(Object.entries(bySystem).sort())
    } else {
        stamps[attr] = digest
    }
    Deno.writeTextFileSync(stampsFile, JSON.stringify(stamps, null, 4) + "\n")
}

async function succeeds(command: string, args: string[], cwd: string | URL) {
    const { success } = await new Deno.Command(command, {
        args,
        cwd,
        stdout: "null",
        stderr: "null",
        env: { DENO_NO_UPDATE_CHECK: "1", DENO_NO_PROMPT: "1" },
    }).output()
    return success
}

if (import.meta.main) {
    const problems: string[] = []
    for (const { dir, files, args } of denoInstalls) {
        const copy = await Deno.makeTempDir({ prefix: "check_locks_" })
        try {
            for (const file of files) {
                await Deno.mkdir(`${copy}/${file.split("/").slice(0, -1).join("/")}`, { recursive: true })
                await Deno.copyFile(at(`${dir}/${file}`), `${copy}/${file}`)
            }
            if (!await succeeds("deno", ["install", "--frozen", ...args], copy)) {
                const [lock, json, where] = dir === "."
                    ? ["deno.lock", "deno.json", ""]
                    : [`${dir}/deno.lock`, `${dir}/deno.json`, ` in ${dir}/`]
                problems.push(
                    `${lock} is out of date with ${json} (\`deno install --frozen\` failed): run \`${
                        ["deno install", ...args].join(" ")
                    }\`${where} and commit ${lock}`,
                )
            }
        } finally {
            await Deno.remove(copy, { recursive: true })
        }
    }
    for (const manifest of cargoManifests) {
        const lock = manifest.replace(/Cargo\.toml$/, "Cargo.lock")
        try {
            if (
                !await succeeds(
                    "cargo",
                    ["metadata", "--locked", "--format-version", "1", "--manifest-path", manifest],
                    root,
                )
            ) {
                problems.push(
                    `${lock} is out of date with ${manifest}: run \`cargo update --workspace --manifest-path ${manifest}\` and commit ${lock}`,
                )
            }
        } catch (error) {
            if (!(error instanceof Deno.errors.NotFound)) {
                throw error
            }
            console.warn(`no cargo here: ${lock} not checked`)
        }
    }
    const stamps = readStamps()
    for (const output of fixedOutputs) {
        const recorded = output.perSystem
            ? (stamps[output.attr] as Record<string, string> | undefined)?.[system]
            : stamps[output.attr]
        if (recorded !== await inputsDigest(output)) {
            const what = [
                ...output.files ?? [],
                ...output.npmIn ? [`the npm packages in ${output.npmIn}`] : [],
                ...output.urlsIn ? [`the URLs in ${output.urlsIn}`] : [],
            ].join(" and ")
            problems.push(
                `flake.nix's ${output.attr} hash${
                    output.perSystem ? ` for ${system}` : ""
                } predates the last change to ${what}: run \`deno task update-hashes\` and commit flake.nix and nix_hash_inputs.json`,
            )
        }
    }
    for (const problem of problems) {
        console.error(problem)
    }
    Deno.exit(problems.length ? 1 : 0)
}
