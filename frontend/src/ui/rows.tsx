// One annotation in a panel's list: its color (yours, the agent's, a no-go area), a rename box, what it is, delete.
import type { ReactNode } from "react"
import { Column, IconButton, ListRow, StatusDot, Text, TextInput } from "dimos-react"

export function AnnotationRow(
    { name, onRename, tone = "ok", toneLabel, detail, below, selected, onClick, onDelete, extra, ...rest }: {
        name: string
        onRename: (name: string) => void
        tone?: "ok" | "info" | "danger" | "warn"
        toneLabel?: string
        detail?: ReactNode
        /** controls on a line of their own under the name */
        below?: ReactNode
        selected?: boolean
        onClick?: () => void
        onDelete: () => void
        extra?: ReactNode
    } & Record<string, unknown>,
) {
    const rename = <TextInput size="sm" value={name} onCommit={onRename} onClick={(event) => event.stopPropagation()} />
    return (
        <ListRow
            icon={<StatusDot tone={tone} label={toneLabel} />}
            title={below === undefined ? rename : <Column gap={4}>{rename}{below}</Column>}
            meta={detail === undefined ? undefined : <Text small mono muted>{detail}</Text>}
            actions={
                <>
                    {extra}
                    <IconButton icon="close" size="sm" label="Delete (undoable)" onClick={onDelete} />
                </>
            }
            selected={selected}
            onClick={onClick}
            {...rest}
        />
    )
}
