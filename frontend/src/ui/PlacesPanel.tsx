// Named points on a storey, placed in the 2D view: a dock, a door, a kitchen. A named point is one of dimos's named
// locations (the premap module's, unique by name), standing on what is under it. Zones (no-go / keep-in) are polygons:
// the Zones tool (PolygonPanel).
import { Column, Field, Heading, List, Text, TextInput } from "dimos-react"
import { api } from "../core/api.ts"
import { useStore } from "../core/store.ts"
import type { Context } from "./context.ts"
import { storeyAt } from "./View2D.tsx"
import { planTool } from "./tools.ts"
import { AnnotationRow } from "./rows.tsx"

export function PlacesPanel({ context }: { context: Context }) {
    const { session, run, ui, floor } = context
    const tool = useStore(planTool)
    if (!session) {
        return null
    }
    const storey = Math.min(ui.planFloor, Math.max(0, (floor?.storeys.length ?? 1) - 1))
    const points = (session.annotations.namedLocations ?? []).filter((l) => storeyAt(floor, l.position[2]) === storey)
    const remove = (id: string) => run(api.remove(session.id, id), "Deleted (⌘Z to undo)")
    return (
        <Column gap={8}>
            <Field inline label="name">
                <TextInput size="sm" placeholder="e.g. Dock, Kitchen, Stairs" value={tool.name} onChange={(name: string) => planTool.update({ name })} data-place-name />
            </Field>
            <Text small muted>Click the 2D view to place it (it stands on the floor there, or on what's on it), or drag from the spot to point it the way the robot should face on arrival.</Text>
            <Heading level={3}>Named points ({points.length})</Heading>
            <List>
                {points.map((p) => (
                    <AnnotationRow
                        key={p.id}
                        name={p.name}
                        onRename={(name) => run(api.patch(session.id, p.id, { name }))}
                        detail={p.position.map((v) => v.toFixed(1)).join(", ")}
                        extra={
                            <TextInput
                                size="sm"
                                style={{ width: 64 }}
                                placeholder="any"
                                title="Heading on arrival, degrees counter-clockwise from +x (empty: any)"
                                value={p.yaw == null ? "" : String(Math.round((p.yaw * 180) / Math.PI))}
                                onCommit={(text: string) => {
                                    const degrees = text.trim() === "" ? null : Number(text)
                                    if (degrees === null || Number.isFinite(degrees)) {
                                        run(api.patch(session.id, p.id, { yaw: degrees === null ? null : (degrees * Math.PI) / 180 }))
                                    }
                                }}
                                data-heading={p.id}
                            />
                        }
                        onDelete={() => remove(p.id)}
                        data-plan-point={p.id}
                    />
                ))}
            </List>
        </Column>
    )
}
