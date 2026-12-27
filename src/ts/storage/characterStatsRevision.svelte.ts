/**
 * Reactive client-side revision tracker for character activity/size stats.
 *
 * Incremented only when an activity-affecting write succeeds (HTTP 2xx) so
 * CharacterManager can discard delayed pre-save stats responses and refetch
 * immediately without remounting. Server revisions are scoped to the server
 * process boot epoch so a server restart never traps an open tab behind an
 * older process's higher counter.
 */

let _mutationRev = $state(0)
let _knownServerRev = $state(0)
let _knownServerEpoch = $state<string | null>(null)

export function getCharacterActivityMutationRev(): number {
    return _mutationRev
}

export function getKnownServerStatsRevision(): number {
    return _knownServerRev
}

export function getKnownServerStatsEpoch(): string | null {
    return _knownServerEpoch
}

export function parseStatsRevisionHeader(header: string | number | null | undefined): number | null {
    if (typeof header === 'number') {
        return Number.isSafeInteger(header) && header > 0 ? header : null
    }
    if (typeof header !== 'string') return null
    const trimmed = header.trim()
    if (!/^\d+$/.test(trimmed)) return null
    const parsed = Number(trimmed)
    return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null
}

export function parseStatsEpochHeader(header: unknown): string | null {
    if (typeof header !== 'string') return null
    const trimmed = header.trim()
    return trimmed.length > 0 ? trimmed : null
}

export function noteCharacterActivitySaved(
    serverRevisionHeader?: string | number | null,
    serverEpochHeader?: string | null,
): void {
    _mutationRev += 1
    const parsedRev = parseStatsRevisionHeader(serverRevisionHeader)
    const parsedEpoch = parseStatsEpochHeader(serverEpochHeader)
    if (parsedEpoch !== null) {
        if (_knownServerEpoch !== parsedEpoch) {
            _knownServerEpoch = parsedEpoch
            _knownServerRev = parsedRev ?? 0
        } else if (parsedRev !== null && parsedRev > _knownServerRev) {
            _knownServerRev = parsedRev
        }
        return
    }
    if (parsedRev !== null && _knownServerEpoch === null && parsedRev > _knownServerRev) {
        _knownServerRev = parsedRev
    }
}

/**
 * Synchronize the observed server boot epoch and monotonic revision after a
 * non-stale GET stats or revision check response arrives, without bumping the
 * local mutation counter.
 */
export function syncServerStatsEpoch(
    serverEpochHeader?: string | null,
    serverRevisionHeader?: string | number | null,
): void {
    const parsedEpoch = parseStatsEpochHeader(serverEpochHeader)
    const parsedRev = parseStatsRevisionHeader(serverRevisionHeader)
    if (parsedEpoch !== null) {
        if (_knownServerEpoch !== parsedEpoch) {
            _knownServerEpoch = parsedEpoch
            _knownServerRev = parsedRev ?? 0
        } else if (parsedRev !== null && parsedRev > _knownServerRev) {
            _knownServerRev = parsedRev
        }
        return
    }
    if (parsedRev !== null && _knownServerEpoch === null && parsedRev > _knownServerRev) {
        _knownServerRev = parsedRev
    }
}

export function resetCharacterStatsRevisionForTest(): void {
    _mutationRev = 0
    _knownServerRev = 0
    _knownServerEpoch = null
}
