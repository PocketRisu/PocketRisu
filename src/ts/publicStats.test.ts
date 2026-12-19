import { get } from 'svelte/store'
import { expect, test, vi } from 'vitest'
import { fetchPublicStats, publicStatsStore } from './publicStats'

test('a disabled response clears the previous public stats', async () => {
    const stats = { dau: 4, yesterdayDau: 3, visits: 7, timezone: 'UTC' }
    vi.stubGlobal('fetch', vi.fn()
        .mockResolvedValueOnce(Response.json(stats))
        .mockResolvedValueOnce(Response.json({ disabled: true })))
    try {
        await fetchPublicStats()
        expect(get(publicStatsStore)).toEqual(stats)
        await fetchPublicStats()
        expect(get(publicStatsStore)).toBeNull()
    } finally { vi.unstubAllGlobals() }
})
