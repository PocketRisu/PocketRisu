import { describe, it, expect } from 'vitest'
import type { Database } from './storage/database.svelte'
import type { ManagerEntry } from './characterManager'
import { buildManagerEntries } from './characterManager'
import {
    DAY_MS, characterLastActivity, estimateCharacterBytes, findInactiveCandidates,
    formatBytes, isVaultPinned, setVaultPinned,
} from './characterInactive'

const now = 1_800_000_000_000

function char(chaId: string, extra: Record<string, unknown> = {}) {
    return { chaId, name: chaId, chats: [], ...extra } as any
}

function entry(e: any): ManagerEntry {
    return {
        chaId: e.chaId,
        index: 0,
        name: e.name ?? e.chaId,
        image: '',
        chatCount: e.chats?.length ?? 0,
        lastInteraction: e.lastInteraction ?? 0,
        creationDate: e.creation_date ?? 0,
        archived: false,
        hidden: false,
        trashed: false,
        pinned: false,
    }
}

function dbWith(chars: any[], pinned: string[] = []): Database {
    return {
        characters: chars,
        nodeOnlyVaultPinnedChaIds: pinned,
        nodeOnlyArchivedCharacters: [],
        nodeOnlyHiddenCharacterIds: [],
    } as unknown as Database
}

describe('character activity helpers', () => {
    it('takes the latest timestamp across character, chats and messages', () => {
        const c = char('c1', {
            lastInteraction: 100,
            chats: [
                { lastDate: 300, message: [{ time: 200 }, { time: 450 }] },
                { _placeholder: true, lastDate: 999, message: [{ time: 999 }] },
            ],
        })
        expect(characterLastActivity(c)).toBe(450)
        expect(characterLastActivity(char('empty'))).toBeNull()
        expect(characterLastActivity(undefined)).toBeNull()
    })

    it('estimates size from serialized content', () => {
        const small = estimateCharacterBytes(char('a', { desc: 'x' }))
        const big = estimateCharacterBytes(char('b', { desc: 'x'.repeat(5000) }))
        expect(small).toBeGreaterThan(0)
        expect(big).toBeGreaterThan(small + 4000)
        expect(formatBytes(0)).toBe('0 B')
        expect(formatBytes(2048)).toBe('2.0 KB')
        expect(formatBytes(2 * 1024 * 1024)).toBe('2.0 MB')
    })

    it('finds inactive characters by cutoff, excludes safety groups, and sorts by size', () => {
        const old = now - 31 * DAY_MS
        const boundary = now - 30 * DAY_MS
        const recent = now - 29 * DAY_MS
        const chars = [
            char('smallOld', { lastInteraction: old, desc: 'a' }),
            char('bigOld', { lastInteraction: boundary, desc: 'x'.repeat(5000) }),
            char('recent', { lastInteraction: recent }),
            char('never', { chats: [] }),
            char('pinnedOld', { lastInteraction: old, desc: 'x'.repeat(5000) }),
            char('openOld', { lastInteraction: old }),
            char('generatingOld', { lastInteraction: old }),
            char('draftOld', { lastInteraction: old }),
            char('archivedOld', { lastInteraction: old }),
            char('trashedOld', { lastInteraction: old, trashTime: 1 }),
        ]
        const db = dbWith(chars, ['pinnedOld'])
        const entries: ManagerEntry[] = chars.map((c) => ({
            ...entry(c),
            archived: c.chaId === 'archivedOld',
            trashed: c.chaId === 'trashedOld',
        }))
        const exclude = new Set(['openOld', 'generatingOld', 'draftOld'])
        const found = findInactiveCandidates({ db, entries, days: 30, now, excludeChaIds: exclude })
        expect(found.map((f) => f.entry.chaId)).toEqual(['bigOld', 'smallOld'])
        expect(found[0].estimatedBytes).toBeGreaterThan(found[1].estimatedBytes)
        expect(found[0].lastActivity).toBe(boundary)

        const withNew = findInactiveCandidates({
            db, entries, days: 30, now, includeNoActivity: true, excludeChaIds: exclude,
        })
        expect(withNew.map((f) => f.entry.chaId)).toContain('never')
    })

    it('pins are persisted on the database field and deduplicated', () => {
        const db = dbWith([], ['a'])
        expect(isVaultPinned(db, 'a')).toBe(true)
        setVaultPinned(db, 'a', true)
        setVaultPinned(db, 'b', true)
        expect(db.nodeOnlyVaultPinnedChaIds).toEqual(['a', 'b'])
        setVaultPinned(db, 'a', false)
        expect(isVaultPinned(db, 'a')).toBe(false)
        expect(db.nodeOnlyVaultPinnedChaIds).toEqual(['b'])
    })

    it('buildManagerEntries carries the pinned flag for live and archived entries', () => {
        const db = {
            characters: [char('live')],
            nodeOnlyArchivedCharacters: [{ chaId: 'arch', name: 'Arch', image: '', tags: [], lastInteraction: 0, archivedAt: 1, bytes: 1, chatCount: 0, chatIds: [] }],
            nodeOnlyVaultPinnedChaIds: ['live', 'arch'],
        } as unknown as Database
        const map = buildManagerEntries(db)
        expect(map.get('live')?.pinned).toBe(true)
        expect(map.get('arch')?.pinned).toBe(true)
    })
})
