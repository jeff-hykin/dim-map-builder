// The annotation colors, drawn into the 3D view and onto the 2D plan (data, not UI chrome: the same in every skin, so
// a box looks the same in both views and in the agent's screenshots).
export const ANNOTATION_COLORS = {
    /** what you added */
    user: "#7af0a8", // theme-ok: data: annotation colors, the same in every theme so the agent's screenshots read the same
    /** what the agent added */
    agent: "#7fc8f8", // theme-ok: data: annotation colors, the same in every theme
    /** the selection, the slicer's crop, the straighten band */
    selected: "#ffd166", // theme-ok: data: annotation colors, the same in every theme
    /** what a cleanup would remove, no-go areas, erasing */
    removal: "#ff5f6d", // theme-ok: data: annotation colors, the same in every theme
    /** the x-ray view's voxels */
    xray: "#5fd0ff", // theme-ok: data: annotation colors, the same in every theme
    /** a keep-in zone (navigation stays inside it) */
    keepIn: "#4fd1a5", // theme-ok: data: annotation colors, the same in every theme
}

/** the map colors choice that shows the map's camera colors (Generate's camera colors step) instead of a palette */
export const CAMERA_COLORS = "camera"

/** a zone's color by its kind: no-go red, keep-in green */
export function zoneColor(kind: string): string {
    return kind === "keep-in" ? ANNOTATION_COLORS.keepIn : ANNOTATION_COLORS.removal
}
