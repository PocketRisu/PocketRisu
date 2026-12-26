import { describe, it, expect } from 'vitest'
import {
    buildGridSections,
    buildManagerEntries,
    buildMembershipSignature,
    buildSizeResponseSignature,
    formatEstimatedBytes,
    matchesUnused,
    sortEntries,
    UNUSED_DAY_OPTIONS,
    type ManagerEntry,
} from './characterManager'
import type { OrderEntry } from './characterOrder'

const DAY_MS = 86_400_000

function entry(chaId: string, extra: Partial<ManagerEntry> = {}): ManagerEntry {
    return {
        chaId,
        index: 0,
        name: chaId,
        image: '',
        chatCount: 0,
        lastInteraction: 0,
        recentActivity: null,
        estimatedBytes: null,
        creationDate: 0,
        archived: false,
        hidden: false,
        pinned: false,
        trashed: false,
        ...extra,
    }
}

function entryMap(...list: ManagerEntry[]): Map<string, ManagerEntry> {
    return new Map(list.map((e) => [e.chaId, e]))
}

const all = () => true

function shape(sections: ReturnType<typeof buildGridSections>) {
    return sections.map((s) => ({ folder: s.folder?.id, ids: s.items.map((e) => e.chaId), start: s.start }))
}

describe('buildGridSections', () => {
    it('keeps the rail sequence: folders as sections, loose runs between them', () => {
        const order: OrderEntry[] = [
            'a', 'b',
            { id: 'f1', name: 'One', color: 'red', data: ['c', 'd'] },
            'e',
            { id: 'f2', name: 'Two', color: '', data: ['f'] },
        ]
        const entries = entryMap(...['a', 'b', 'c', 'd', 'e', 'f'].map((id) => entry(id)))
        expect(shape(buildGridSections(order, entries, all, true))).toEqual([
            { folder: undefined, ids: ['a', 'b'], start: 0 },
            { folder: 'f1', ids: ['c', 'd'], start: 2 },
            { folder: undefined, ids: ['e'], start: 4 },
            { folder: 'f2', ids: ['f'], start: 5 },
        ])
    })

    it('shows empty folders only when asked, and merges the loose runs around a dropped one', () => {
        const order: OrderEntry[] = ['a', { id: 'f1', name: 'Empty', color: '', data: [] }, 'b']
        const entries = entryMap(entry('a'), entry('b'))
        expect(shape(buildGridSections(order, entries, all, true))).toEqual([
            { folder: undefined, ids: ['a'], start: 0 },
            { folder: 'f1', ids: [], start: 1 },
            { folder: undefined, ids: ['b'], start: 1 },
        ])
        expect(shape(buildGridSections(order, entries, all, false))).toEqual([
            { folder: undefined, ids: ['a', 'b'], start: 0 },
        ])
    })

    it('skips trashed, filtered-out, unknown and repeated characters', () => {
        const order: OrderEntry[] = [
            'a', 'gone',
            { id: 'f1', name: 'One', color: '', data: ['a', 'b', 'c'] },
            'd',
        ]
        const entries = entryMap(entry('a'), entry('b', { trashed: true }), entry('c', { hidden: true }), entry('d'))
        const notHidden = (e: ManagerEntry) => !e.hidden
        // f1 ends up with nothing to show (a repeated, b trashed, c filtered out), so it drops out.
        expect(shape(buildGridSections(order, entries, notHidden, false))).toEqual([
            { folder: undefined, ids: ['a', 'd'], start: 0 },
        ])
    })

    it('gives every section a unique key', () => {
        const order: OrderEntry[] = [
            'a', { id: 'f1', name: 'One', color: '', data: ['b'] }, 'c', { id: 'f2', name: 'Two', color: '', data: [] }, 'd',
        ]
        const entries = entryMap(entry('a'), entry('b'), entry('c'), entry('d'))
        const keys = buildGridSections(order, entries, all, true).map((s) => s.key)
        expect(new Set(keys).size).toBe(keys.length)
    })
})

describe('buildManagerEntries', () => {
    const baseDb = () => ({
        characters: [
            { chaId: '§temp', name: 'Temp', chats: [] },
            { chaId: '§playground', name: 'PG', chats: [] },
            { chaId: 'a', name: 'Alpha', image: 'a.png', chats: [{}], lastInteraction: 500, creation_date: 10 },
            { chaId: 'b', name: 'Beta', image: 'b.png', chats: [{}, {}], lastInteraction: 900, creation_date: 20 },
            { chaId: 'c', name: 'Gamma', image: '', chats: [], lastInteraction: 300, creation_date: 30 },
        ],
        nodeOnlyArchivedCharacters: [
            { chaId: 'arch1', name: 'Archived One', image: '', chatCount: 3, lastInteraction: 800, archivedAt: 1000, bytes: 100, tags: [], chatIds: [] },
            { chaId: 'arch2', name: 'Archived Two', image: '', chatCount: 1, lastInteraction: 400, archivedAt: 1000, bytes: 200, tags: [], chatIds: [] },
        ],
        nodeOnlyHiddenCharacterIds: ['b'],
        nodeOnlyPinnedCharacterIds: ['a', 'arch1'],
    }) as any

    it('defaults recentActivity and estimatedBytes to null when options are omitted and maps pinned flags', () => {
        const map = buildManagerEntries(baseDb())
        expect(map.has('§temp')).toBe(false)
        expect(map.has('§playground')).toBe(false)
        expect(map.get('a')).toMatchObject({ recentActivity: null, estimatedBytes: null, pinned: true, hidden: false })
        expect(map.get('b')).toMatchObject({ recentActivity: null, estimatedBytes: null, pinned: false, hidden: true })
        expect(map.get('arch1')).toMatchObject({ recentActivity: null, estimatedBytes: null, pinned: true, archived: true })
    })

    it('merges active and archived recentActivity with local lastInteraction when server value is numeric, and fails closed on null', () => {
        const activityById = new Map<string, number | null>([
            ['a', 1200],      // server newer than local 500 -> 1200
            ['b', 400],       // local newer (unsaved message 900) -> 900
            ['c', null],      // server unavailable -> fail closed null despite local 300
            ['arch1', 250],   // archived merges Math.max(stub.lastInteraction 800, server 250) -> 800
            ['arch2', null],  // archived unavailable -> null despite stub 400
        ])
        const sizeById = new Map<string, number | null>([
            ['a', 4096],
            ['b', 0],
            ['c', null],
            ['arch1', 8192],
            ['arch2', -5],
        ])

        const map = buildManagerEntries(baseDb(), { activityById, sizeById })
        expect(map.get('a')?.recentActivity).toBe(1200)
        expect(map.get('b')?.recentActivity).toBe(900)
        expect(map.get('c')?.recentActivity).toBeNull()
        expect(map.get('arch1')?.recentActivity).toBe(800)
        expect(map.get('arch2')?.recentActivity).toBeNull()

        // Archived entry takes server value when server value exceeds stub.lastInteraction.
        const newerArchived = buildManagerEntries(baseDb(), {
            activityById: new Map<string, number | null>([['arch1', 1500]]),
        })
        expect(newerArchived.get('arch1')?.recentActivity).toBe(1500)

        expect(map.get('a')?.estimatedBytes).toBe(4096)
        expect(map.get('b')?.estimatedBytes).toBe(0)
        expect(map.get('c')?.estimatedBytes).toBeNull()
        expect(map.get('arch1')?.estimatedBytes).toBe(8192)
        expect(map.get('arch2')?.estimatedBytes).toBeNull()
    })

    it('keeps recentActivity null for characters missing from activityById', () => {
        const activityById = new Map<string, number | null>([['a', 1000]])
        const map = buildManagerEntries(baseDb(), { activityById })
        expect(map.get('a')?.recentActivity).toBe(1000)
        expect(map.get('b')?.recentActivity).toBeNull()
        expect(map.get('arch1')?.recentActivity).toBeNull()
    })
})

describe('matchesUnused', () => {
    const now = 1_700_000_000_000

    it('exposes expected unused day options', () => {
        expect(UNUSED_DAY_OPTIONS).toEqual([0, 30, 60, 90, 180, 365])
    })

    it('returns true for every entry when days === 0', () => {
        expect(matchesUnused(entry('a', { pinned: true, recentActivity: null }), 0, false, now)).toBe(true)
        expect(matchesUnused(entry('b', { trashed: true, recentActivity: 0 }), 0, false, now)).toBe(true)
        expect(matchesUnused(entry('c', { recentActivity: now }), 0, false, now)).toBe(true)
    })

    it('excludes pinned and trashed characters regardless of age or includeNoHistory', () => {
        const old = now - 400 * DAY_MS
        expect(matchesUnused(entry('p', { pinned: true, recentActivity: old }), 30, true, now)).toBe(false)
        expect(matchesUnused(entry('p0', { pinned: true, recentActivity: 0 }), 30, true, now)).toBe(false)
        expect(matchesUnused(entry('t', { trashed: true, recentActivity: old }), 30, true, now)).toBe(false)
    })

    it('never matches unknown/unavailable (recentActivity === null) even when includeNoHistory is true', () => {
        expect(matchesUnused(entry('u', { recentActivity: null }), 30, false, now)).toBe(false)
        expect(matchesUnused(entry('u', { recentActivity: null }), 30, true, now)).toBe(false)
        expect(matchesUnused(entry('u', { recentActivity: null }), 365, true, now)).toBe(false)
    })

    it('gates no-history (recentActivity === 0) strictly on includeNoHistory', () => {
        expect(matchesUnused(entry('nh', { recentActivity: 0 }), 30, false, now)).toBe(false)
        expect(matchesUnused(entry('nh', { recentActivity: 0 }), 30, true, now)).toBe(true)
    })

    it('evaluates exact cutoff boundary at now - days * 86_400_000 vs +1ms', () => {
        const cutoff30 = now - 30 * DAY_MS
        expect(matchesUnused(entry('exact', { recentActivity: cutoff30 }), 30, false, now)).toBe(true)
        expect(matchesUnused(entry('older', { recentActivity: cutoff30 - 1 }), 30, false, now)).toBe(true)
        expect(matchesUnused(entry('newer', { recentActivity: cutoff30 + 1 }), 30, false, now)).toBe(false)

        const cutoff365 = now - 365 * DAY_MS
        expect(matchesUnused(entry('exact365', { recentActivity: cutoff365 }), 365, false, now)).toBe(true)
        expect(matchesUnused(entry('newer365', { recentActivity: cutoff365 + 1 }), 365, false, now)).toBe(false)
    })
})

describe('sortEntries', () => {
    it('sorts recent by canonical recentActivity desc when activityLoaded is true (never falling back when all are null), and uses lastInteraction when unloaded', () => {
        const allNull = [
            entry('z-char', { name: 'Zeta', lastInteraction: 900, recentActivity: null }),
            entry('a-char', { name: 'Alpha', lastInteraction: 100, recentActivity: null }),
            entry('m-char', { name: 'Mid', lastInteraction: 500, recentActivity: null }),
        ]
        // Unloaded: falls back to lastInteraction descending.
        expect(sortEntries(allNull, 'recent', false).map((e) => e.chaId)).toEqual(['z-char', 'm-char', 'a-char'])
        // Loaded: even when every visible entry has recentActivity === null, never falls back to lastInteraction.
        expect(sortEntries(allNull, 'recent', true).map((e) => e.chaId)).toEqual(['a-char', 'm-char', 'z-char'])

        const loaded = [
            entry('unavail', { name: 'AAA', lastInteraction: 999_999, recentActivity: null }),
            entry('zero', { name: 'Zero', lastInteraction: 500, recentActivity: 0 }),
            entry('older', { name: 'Older', lastInteraction: 10, recentActivity: 1000 }),
            entry('newer', { name: 'Newer', lastInteraction: 5, recentActivity: 2000 }),
        ]
        expect(sortEntries(loaded, 'recent', true).map((e) => e.chaId)).toEqual([
            'newer', 'older', 'zero', 'unavail',
        ])
    })

    it('preserves existing input-order tie-breaking for name, created, and chats while keeping chaId tie-break on size', () => {
        const tied = [
            entry('id-z', { name: 'Same', creationDate: 100, chatCount: 5, estimatedBytes: 500 }),
            entry('id-a', { name: 'Same', creationDate: 100, chatCount: 5, estimatedBytes: 500 }),
        ]
        expect(sortEntries(tied, 'name').map((e) => e.chaId)).toEqual(['id-z', 'id-a'])
        expect(sortEntries(tied, 'created').map((e) => e.chaId)).toEqual(['id-z', 'id-a'])
        expect(sortEntries(tied, 'chats').map((e) => e.chaId)).toEqual(['id-z', 'id-a'])
        expect(sortEntries(tied, 'size').map((e) => e.chaId)).toEqual(['id-a', 'id-z'])
    })

    it('sorts size descending with name then chaId tie-break and nulls always last', () => {
        const items = [
            entry('n2', { name: 'Alpha', estimatedBytes: null }),
            entry('n1', { name: 'Alpha', estimatedBytes: null }),
            entry('n3', { name: 'Beta', estimatedBytes: null }),
            entry('zero', { name: 'Zero', estimatedBytes: 0 }),
            entry('mid-b', { name: 'Mid', estimatedBytes: 500 }),
            entry('mid-a', { name: 'Mid', estimatedBytes: 500 }),
            entry('big', { name: 'Zeta', estimatedBytes: 2000 }),
        ]
        const before = items.map((e) => e.chaId)
        expect(sortEntries(items, 'size').map((e) => e.chaId)).toEqual([
            'big', 'mid-a', 'mid-b', 'zero', 'n1', 'n2', 'n3',
        ])
        expect(items.map((e) => e.chaId)).toEqual(before)
    })
})

describe('formatEstimatedBytes', () => {
    it('formats null/invalid as em-dash and valid byte counts with approximate prefixes', () => {
        expect(formatEstimatedBytes(null)).toBe('—')
        expect(formatEstimatedBytes(-1)).toBe('—')
        expect(formatEstimatedBytes(Number.NaN)).toBe('—')
        expect(formatEstimatedBytes(0)).toBe('~0 B')
        expect(formatEstimatedBytes(512)).toBe('~512 B')
        expect(formatEstimatedBytes(1536)).toBe('~1.5 KB')
        expect(formatEstimatedBytes(840 * 1024)).toBe('~840 KB')
        expect(formatEstimatedBytes(Math.round(12.4 * 1024 * 1024))).toBe('~12.4 MB')
        expect(formatEstimatedBytes(250 * 1024 * 1024)).toBe('~250 MB')
        expect(formatEstimatedBytes(Math.round(1.5 * 1024 * 1024 * 1024))).toBe('~1.50 GB')
    })

    it('matches ordered active and versioned archived membership signatures for size responses', () => {
        const db = {
            characters: [
                { chaId: 'a', name: 'A', chats: [] },
                { chaId: '§temp', name: 'Temp', chats: [] },
                { chaId: 'b', name: 'B', chats: [] },
            ],
            nodeOnlyArchivedCharacters: [
                { chaId: 'c', name: 'C', archivedAt: 1000, image: '', tags: [], lastInteraction: 0, bytes: 1, chatCount: 0, chatIds: [] },
            ],
        } as any
        const expected = buildMembershipSignature(db)
        expect(expected).toBe('a,b|c@1000')
        expect(buildSizeResponseSignature([
            { chaId: 'a', archivedAt: null },
            { chaId: '§temp', archivedAt: null },
            { chaId: 'b', archivedAt: null },
            { chaId: 'c', archivedAt: 1000 },
        ])).toBe(expected)
        // Stale pre-archive response (c still active), reordered active list, or different archivedAt must mismatch.
        expect(buildSizeResponseSignature([
            { chaId: 'a', archivedAt: null },
            { chaId: 'b', archivedAt: null },
            { chaId: 'c', archivedAt: null },
        ])).not.toBe(expected)
        expect(buildSizeResponseSignature([
            { chaId: 'b', archivedAt: null },
            { chaId: 'a', archivedAt: null },
            { chaId: 'c', archivedAt: 1000 },
        ])).not.toBe(expected)
        expect(buildSizeResponseSignature([
            { chaId: 'a', archivedAt: null },
            { chaId: 'b', archivedAt: null },
            { chaId: 'c', archivedAt: 2000 },
        ])).not.toBe(expected)
    })
})
