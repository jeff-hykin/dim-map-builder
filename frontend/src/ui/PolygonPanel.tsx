// Zones: a no-go or keep-in polygon drawn from the top in 2D (click corners; Enter or double-click closes it) that
// stands up in 3D as a prism from the lowest floor inside it to the height asked for over the highest, so a ramp or a
// step under it is inside it whole. Select one in either view; drag its corners in 2D (it refits to the floor there)
// or its top handle in 3D; Del removes it.
import { Button, Column, Row, Field, Heading, List, NumberInput, Segmented, Text, TextInput } from "dimos-react"
import { api, type PrismAnnotation } from "../core/api.ts"
import { useStore } from "../core/store.ts"
import type { Context } from "./context.ts"
import { polygonTool, type ZoneKind } from "./tools.ts"

const KINDS: [ZoneKind, string][] = [["no-go", "no-go"], ["keep-in", "keep-in"]]
import { AnnotationRow } from "./rows.tsx"

export function PolygonPanel({ context }: { context: Context }) {
    const { session, scene, run, ui, floor } = context
    const tool = useStore(polygonTool)
    if (!session || !scene) {
        return null
    }
    const storey = Math.min(ui.planFloor, Math.max(0, (floor?.storeys.length ?? 1) - 1))
    const prisms = (session.annotations.prisms ?? []).filter((p) => p.floor === storey)
    const number = (prism: PrismAnnotation, key: "height" | "base") => (
        <NumberInput
            key={`${prism.id}${key}`}
            size="sm"
            step={0.05}
            precision={2}
            value={prism[key]}
            title={key === "height" ? "height over its base (m)" : "base z (m)"}
            onClick={(event) => event.stopPropagation()}
            onChange={(value: number) => run(api.patch(session.id, prism.id, { [key]: value }))}
            data-prism-field={key}
            style={{ width: 58, minWidth: 58, flexShrink: 0 }}
        />
    )
    return (
        <Column gap={8}>
            <Segmented
                size="sm"
                value={tool.kind}
                onChange={(kind: ZoneKind) => polygonTool.update({ kind })}
                items={KINDS.map(([value, label]) => ({ value, label, props: { "data-zone-kind": value } }))}
                label="zone kind"
            />
            <Text small muted>{tool.kind === "no-go" ? "No-go: the robot stays out of it." : "Keep-in: the robot stays inside it."}</Text>
            <Field inline label="label">
                <TextInput size="sm" placeholder="e.g. stairs, ramp, lab bench" value={tool.label} onChange={(label: string) => polygonTool.update({ label })} data-polygon-label />
            </Field>
            <Field inline label="height" hint="m over the highest floor inside it">
                <NumberInput size="sm" min={0.05} step={0.05} unit="m" value={tool.height} onChange={(height: number) => polygonTool.update({ height })} data-polygon-height style={{ width: 90 }} />
            </Field>
            <Text small muted>Click corners in the 2D view; Enter or a double-click (double tap) closes it, Backspace drops the last corner, Esc cancels.</Text>
            <Heading level={3}>Zones ({prisms.length})</Heading>
            <List>
                {prisms.map((p) => (
                    <AnnotationRow
                        key={p.id}
                        name={p.label}
                        tone={p.kind === "keep-in" ? "ok" : "danger"}
                        toneLabel={p.kind}
                        onRename={(label) => run(api.patch(session.id, p.id, { label }))}
                        selected={ui.selected?.id === p.id}
                        onClick={() => scene.select({ kind: "prism", id: p.id })}
                        below={
                            <Row gap={6} style={{ alignItems: "center" }} onClick={(event: { stopPropagation(): void }) => event.stopPropagation()}>
                                <Button
                                    size="sm"
                                    variant="ghost"
                                    title="Switch between no-go and keep-in"
                                    onClick={(event: { stopPropagation(): void }) => (event.stopPropagation(), run(api.patch(session.id, p.id, { kind: p.kind === "keep-in" ? "no-go" : "keep-in" })))}
                                    data-prism-kind={p.id}
                                >
                                    {p.kind}
                                </Button>
                                <Text small muted>h</Text>
                                {number(p, "height")}
                                <Text small muted>base</Text>
                                {number(p, "base")}
                            </Row>
                        }
                        onDelete={() => run(api.remove(session.id, p.id), "Deleted (⌘Z to undo)")}
                        data-prism={p.id}
                    />
                ))}
            </List>
        </Column>
    )
}
