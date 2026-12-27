/**
 * Row model for the character manager: one entry per live, deactivated or
 * trashed character, keyed by chaId. Pure; the Svelte component derives it
 * from the DB and re-derives on change.
 */
import type { Database, folder } from './storage/database.svelte'
import { isFolderEntry, type OrderEntry } from './characterOrder'

export interface ManagerEntry {
    chaId: string
    /** Index into db.characters, or -1 for deactivated stubs. */
    index: number
    name: string
    image: string
    chatCount: number
    lastInteraction: number
    recentActivity: number | null
    estimatedBytes: number | null
    creationDate: number
    archived: boolean
    hidden: boolean
    pinned: boolean
    trashed: boolean
}

export type ManagerSort = 'order' | 'recent' | 'name' | 'created' | 'chats' | 'size'
export type ManagerFilter = 'all' | 'hidden' | 'archived'
export type UnusedDays = 0 | 30 | 60 | 90 | 180 | 365
export const UNUSED_DAY_OPTIONS: readonly UnusedDays[] = [0, 30, 60, 90, 180, 365] as const

const MS_PER_DAY = 86_400_000

export interface BuildManagerEntriesOptions {
    activityById?: ReadonlyMap<string, number | null>
    sizeById?: ReadonlyMap<string, number | null>
}

function validTimestamp(value: unknown): number {
    return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : 0
}

function validByteSize(value: unknown): number | null {
    return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : null
}

export function buildManagerEntries(db: Database, options?: BuildManagerEntriesOptions): Map<string, ManagerEntry> {
    const hidden = new Set(db.nodeOnlyHiddenCharacterIds ?? [])
    const pinned = new Set(db.nodeOnlyPinnedCharacterIds ?? [])
    const activityById = options?.activityById
    const sizeById = options?.sizeById
    const out = new Map<string, ManagerEntry>()
    for (let i = 0; i < db.characters.length; i++) {
        const c = db.characters[i]
        if (!c?.chaId || c.chaId === '§temp' || c.chaId === '§playground') continue
        const localLastInteraction = validTimestamp(c.lastInteraction)
        let recentActivity: number | null = null
        if (activityById && activityById.has(c.chaId)) {
            const serverVal = activityById.get(c.chaId)
            if (serverVal === null || serverVal === undefined) {
                recentActivity = null
            } else {
                recentActivity = Math.max(localLastInteraction, validTimestamp(serverVal))
            }
        }
        out.set(c.chaId, {
            chaId: c.chaId,
            index: i,
            name: c.name || 'Unnamed',
            image: c.image ?? '',
            chatCount: c.chats?.length ?? 0,
            lastInteraction: localLastInteraction,
            recentActivity,
            estimatedBytes: validByteSize(sizeById?.get(c.chaId)),
            creationDate: c.creation_date ?? 0,
            archived: false,
            hidden: hidden.has(c.chaId),
            pinned: pinned.has(c.chaId),
            trashed: !!c.trashTime,
        })
    }
    for (const stub of db.nodeOnlyArchivedCharacters ?? []) {
        if (!stub?.chaId || out.has(stub.chaId)) continue
        const localLastInteraction = validTimestamp(stub.lastInteraction)
        let recentActivity: number | null = null
        if (activityById && activityById.has(stub.chaId)) {
            const serverVal = activityById.get(stub.chaId)
            if (serverVal === null || serverVal === undefined) {
                recentActivity = null
            } else {
                recentActivity = Math.max(localLastInteraction, validTimestamp(serverVal))
            }
        }
        out.set(stub.chaId, {
            chaId: stub.chaId,
            index: -1,
            name: stub.name || 'Unnamed',
            image: stub.image ?? '',
            chatCount: stub.chatCount ?? 0,
            lastInteraction: localLastInteraction,
            recentActivity,
            estimatedBytes: validByteSize(sizeById?.get(stub.chaId)),
            creationDate: stub.creation_date ?? 0,
            archived: true,
            hidden: hidden.has(stub.chaId),
            pinned: pinned.has(stub.chaId),
            trashed: !!stub.trashedAt,
        })
    }
    return out
}

export function matchesSearch(name: string, search: string): boolean {
    const q = search.replace(/ /g, '').toLocaleLowerCase()
    if (!q) return true
    return (name ?? '').replace(/ /g, '').toLocaleLowerCase().includes(q)
}

export function matchesFilter(entry: ManagerEntry, filter: ManagerFilter): boolean {
    if (filter === 'hidden') return entry.hidden
    if (filter === 'archived') return entry.archived
    return true
}

export function matchesUnused(
    entry: ManagerEntry,
    days: UnusedDays,
    includeNoHistory: boolean,
    now: number = Date.now(),
): boolean {
    if (days === 0) return true
    if (entry.pinned || entry.trashed) return false
    if (entry.recentActivity === null) return false
    if (entry.recentActivity === 0) return Boolean(includeNoHistory)
    return entry.recentActivity <= now - days * MS_PER_DAY
}

export function formatEstimatedBytes(bytes: number | null): string {
    if (bytes === null || !Number.isFinite(bytes) || bytes < 0) return '—'
    if (bytes < 1024) return `~${Math.round(bytes)} B`
    const kb = bytes / 1024
    if (kb < 1024) {
        return kb >= 100 ? `~${Math.round(kb)} KB` : `~${kb.toFixed(1)} KB`
    }
    const mb = kb / 1024
    if (mb < 1024) {
        return mb >= 100 ? `~${Math.round(mb)} MB` : `~${mb.toFixed(1)} MB`
    }
    const gb = mb / 1024
    return `~${gb.toFixed(2)} GB`
}

/** Flat sort for every mode except 'order' (which follows characterOrder). */
export function sortEntries(entries: ManagerEntry[], sort: ManagerSort, activityLoaded = false): ManagerEntry[] {
    const list = [...entries]
    const byName = (a: ManagerEntry, b: ManagerEntry) => a.name.localeCompare(b.name)
    const byId = (a: ManagerEntry, b: ManagerEntry) => a.chaId.localeCompare(b.chaId)
    switch (sort) {
        case 'recent':
            return list.sort((a, b) => {
                const aKey = activityLoaded ? (a.recentActivity ?? -1) : a.lastInteraction
                const bKey = activityLoaded ? (b.recentActivity ?? -1) : b.lastInteraction
                return (bKey - aKey) || byName(a, b)
            })
        case 'name':
            return list.sort(byName)
        case 'created':
            return list.sort((a, b) => (b.creationDate - a.creationDate) || byName(a, b))
        case 'chats':
            return list.sort((a, b) => (b.chatCount - a.chatCount) || byName(a, b))
        case 'size':
            return list.sort((a, b) => {
                const aHas = a.estimatedBytes !== null
                const bHas = b.estimatedBytes !== null
                if (aHas && bHas) {
                    return (b.estimatedBytes! - a.estimatedBytes!) || byName(a, b) || byId(a, b)
                }
                if (aHas !== bHas) return aHas ? -1 : 1
                return byName(a, b) || byId(a, b)
            })
        default:
            return list
    }
}

/** One block of the grid's 'order' view: a folder, or a run of loose characters between folders. */
export interface GridSection {
    key: string
    folder?: folder
    items: ManagerEntry[]
    /** Offset of the first item in the flattened grid, so a paging window can cut across sections. */
    start: number
}

/**
 * The rail sequence as grid sections: one per folder (empty ones only when
 * `keepEmptyFolders`) and untitled runs of loose characters between them.
 * Trashed, invisible and repeated characters are skipped.
 */
export function buildGridSections(
    order: OrderEntry[],
    entries: Map<string, ManagerEntry>,
    visible: (entry: ManagerEntry) => boolean,
    keepEmptyFolders: boolean,
): GridSection[] {
    const sections: Omit<GridSection, 'start'>[] = []
    const seen = new Set<string>()
    const take = (id: string, into: ManagerEntry[]) => {
        const e = entries.get(id)
        if (e && !e.trashed && !seen.has(id) && visible(e)) { seen.add(id); into.push(e) }
    }
    for (const entry of order) {
        if (isFolderEntry(entry)) {
            const items: ManagerEntry[] = []
            entry.data.forEach((id) => take(id, items))
            if (items.length > 0 || keepEmptyFolders) sections.push({ key: `folder:${entry.id}`, folder: entry, items })
        } else {
            let last = sections[sections.length - 1]
            if (!last || last.folder) sections.push(last = { key: `loose:${sections.length}`, items: [] })
            take(entry, last.items)
        }
    }
    let start = 0
    return sections.filter((s) => s.folder || s.items.length > 0).map((s) => {
        const out = { ...s, start }
        start += s.items.length
        return out
    })
}

export interface SizeMembershipRow {
    chaId: string
    archivedAt?: number | null
}

/**
 * Ordered active/archived membership signature used to validate whether a
 * `/api/db/stats/characters?view=size` response matches the current DB state
 * (including first-owner asset attribution order and archive version).
 */
export function buildMembershipSignature(db: Database): string {
    const active = db.characters
        .filter((c) => c?.chaId && c.chaId !== '§temp' && c.chaId !== '§playground')
        .map((c) => c.chaId)
        .join(',')
    const archived = (db.nodeOnlyArchivedCharacters ?? [])
        .filter((s) => s?.chaId && typeof s.archivedAt === 'number' && Number.isInteger(s.archivedAt) && s.archivedAt > 0)
        .map((s) => `${s.chaId}@${s.archivedAt}`)
        .join(',')
    return `${active}|${archived}`
}

export function buildSizeResponseSignature(rows: readonly SizeMembershipRow[]): string {
    const active: string[] = []
    const archived: string[] = []
    for (const row of rows) {
        if (typeof row?.chaId !== 'string' || !row.chaId) continue
        if (row.chaId === '§temp' || row.chaId === '§playground') continue
        if (typeof row.archivedAt === 'number' && Number.isInteger(row.archivedAt) && row.archivedAt > 0) {
            archived.push(`${row.chaId}@${row.archivedAt}`)
        } else if (row.archivedAt == null) {
            active.push(row.chaId)
        }
    }
    return `${active.join(',')}|${archived.join(',')}`
}

export interface ActivityResponseStalenessCheck {
    startMutationRev: number
    currentMutationRev: number
    startKnownServerRev: number
    currentKnownServerRev: number
    responseRevision: number | null
    startKnownServerEpoch?: string | null
    currentKnownServerEpoch?: string | null
    responseEpoch?: string | null
}

export function parseStatsRevision(value: unknown): number | null {
    if (typeof value === 'number') {
        return Number.isSafeInteger(value) && value > 0 ? value : null
    }
    if (typeof value === 'string') {
        const trimmed = value.trim()
        if (!/^\d+$/.test(trimmed)) return null
        const parsed = Number(trimmed)
        return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null
    }
    return null
}

export function parseStatsEpoch(value: unknown): string | null {
    if (typeof value !== 'string') return null
    const trimmed = value.trim()
    return trimmed.length > 0 ? trimmed : null
}

/**
 * Decide whether a completed stats response predates an activity-affecting
 * save or a newer observed server revision and must be discarded and refetched.
 *
 * Server revision comparison is scoped to the same server boot epoch so a
 * server restart (new epoch, fresh lower counter) never traps an open tab,
 * while concurrent GETs that both already reflect the latest observed
 * `(epoch, revision)` are accepted without redundant refetches.
 */
export function shouldDiscardActivityResponse(check: ActivityResponseStalenessCheck): boolean {
    if (check.currentMutationRev !== check.startMutationRev) return true
    const startEpoch = check.startKnownServerEpoch ?? null
    const currentEpoch = check.currentKnownServerEpoch ?? null
    const respEpoch = check.responseEpoch ?? null

    if (currentEpoch !== startEpoch) {
        if (currentEpoch !== null && respEpoch !== currentEpoch) return true
        if (check.currentKnownServerRev > 0) {
            if (check.responseRevision === null || check.responseRevision < check.currentKnownServerRev) {
                return true
            }
        }
        return false
    }

    const epochChanged =
        respEpoch !== null
        && currentEpoch !== null
        && respEpoch !== currentEpoch

    if (check.currentKnownServerRev !== check.startKnownServerRev) {
        if (epochChanged) return false
        if (check.responseRevision === null || check.responseRevision < check.currentKnownServerRev) {
            return true
        }
        return false
    }

    if (
        !epochChanged
        && check.responseRevision !== null
        && check.currentKnownServerRev > 0
        && check.responseRevision < check.currentKnownServerRev
    ) {
        return true
    }
    return false
}
