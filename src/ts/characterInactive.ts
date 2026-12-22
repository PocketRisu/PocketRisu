/**
 * Inactive-character helpers for the handful of bulk clean-up controls in
 * Character Manager (issue #138). Pure functions over the database object so
 * they can be unit-tested without Svelte/storage globals.
 */
import type { Database, character } from './storage/database.svelte'
import type { ManagerEntry } from './characterManager'

export const INACTIVE_DAY_PRESETS = [7, 14, 30, 60, 90] as const
export type InactiveDayPreset = (typeof INACTIVE_DAY_PRESETS)[number]
export const DAY_MS = 24 * 60 * 60 * 1000

export interface InactiveCandidate {
    entry: ManagerEntry
    /** Latest of lastInteraction / chat.lastDate / message.time, or null when never used. */
    lastActivity: number | null
    /** Rough serialized size of the character (including chats). */
    estimatedBytes: number
}

export interface InactiveFilterOptions {
    db: Database
    entries: Iterable<ManagerEntry>
    days: number
    /** Include imported cards that have no interaction timestamp at all. */
    includeNoActivity?: boolean
    now?: number
    /** chaIds to keep out in addition to pinned characters (open/generating/drafts...). */
    excludeChaIds?: Iterable<string>
}

export function isVaultPinned(db: Database, chaId: string): boolean {
    return Array.isArray(db.nodeOnlyVaultPinnedChaIds) && db.nodeOnlyVaultPinnedChaIds.includes(chaId)
}

export function setVaultPinned(db: Database, chaId: string, pinned: boolean): void {
    const next = new Set(Array.isArray(db.nodeOnlyVaultPinnedChaIds) ? db.nodeOnlyVaultPinnedChaIds : [])
    if (pinned) next.add(chaId)
    else next.delete(chaId)
    db.nodeOnlyVaultPinnedChaIds = [...next]
}

/** Latest activity timestamp for a live character, or null when never interacted. */
export function characterLastActivity(char: character | undefined): number | null {
    if (!char) return null
    let max = 0
    const take = (value: unknown) => {
        if (typeof value === 'number' && Number.isFinite(value) && value > max) max = value
    }
    take(char.lastInteraction)
    for (const chat of char.chats ?? []) {
        if (!chat || chat._placeholder) continue
        take(chat.lastDate)
        for (const msg of chat.message ?? []) {
            if (!msg) continue
            take(msg.time)
        }
    }
    return max > 0 ? max : null
}

export function estimateCharacterBytes(char: character | undefined): number {
    if (!char) return 0
    try {
        return new TextEncoder().encode(JSON.stringify(char)).byteLength
    } catch {
        return 0
    }
}

/**
 * Candidates for the inactive cleanup panel, sorted by estimated size (largest
 * first). Pinned, archived/trashed, explicitly excluded (open/generating/draft)
 * and recently active characters are never returned. Cards with no activity
 * timestamp are excluded by default because freshly imported cards have none.
 */
export function findInactiveCandidates(opts: InactiveFilterOptions): InactiveCandidate[] {
    const now = opts.now ?? Date.now()
    const days = Number.isFinite(opts.days) && opts.days > 0 ? opts.days : 30
    const cutoff = now - days * DAY_MS
    const pinned = new Set(Array.isArray(opts.db.nodeOnlyVaultPinnedChaIds) ? opts.db.nodeOnlyVaultPinnedChaIds : [])
    const excluded = new Set(opts.excludeChaIds ?? [])
    const chars = new Map<string, character>()
    for (const c of opts.db.characters ?? []) {
        if (c?.chaId) chars.set(c.chaId, c)
    }

    const out: InactiveCandidate[] = []
    for (const entry of opts.entries) {
        if (entry.archived || entry.trashed) continue
        if (pinned.has(entry.chaId) || excluded.has(entry.chaId)) continue
        const char = chars.get(entry.chaId)
        const lastActivity = characterLastActivity(char) ?? (entry.lastInteraction > 0 ? entry.lastInteraction : null)
        if (lastActivity === null) {
            if (!opts.includeNoActivity) continue
        } else if (lastActivity > cutoff) {
            continue
        }
        out.push({
            entry,
            lastActivity,
            estimatedBytes: estimateCharacterBytes(char),
        })
    }
    return out.sort((a, b) =>
        (b.estimatedBytes - a.estimatedBytes)
        || ((a.lastActivity ?? 0) - (b.lastActivity ?? 0))
        || a.entry.name.localeCompare(b.entry.name),
    )
}

export function formatBytes(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
    if (bytes < 1024) return `${Math.round(bytes)} B`
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
    return `${(bytes / 1024 / 1024).toFixed(1)} MB`
}
