import { afterEach, describe, expect, test, vi } from 'vitest'
import { randomUnbiasedInt } from './random'

describe('randomUnbiasedInt', () => {
    afterEach(() => {
        vi.restoreAllMocks()
    })

    test('rejects non-positive, non-integer, or out-of-range bounds', () => {
        for (const bad of [0, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, 0x100000001]) {
            expect(() => randomUnbiasedInt(bad)).toThrow(RangeError)
        }
    })

    test('returns 0 when max is 1', () => {
        expect(randomUnbiasedInt(1)).toBe(0)
    })

    test('uses rejection sampling to eliminate modulo bias on CSPRNG output', () => {
        // For max = 100, bucketSize = floor(2^32 / 100) = 42949672,
        // limit = 4294967200. Values >= limit (such as 0xffffffff = 4294967295)
        // must be rejected and resampled.
        const samples = [0xffffffff, 4294967200, 0, 42949672, 4294967199]
        let idx = 0
        const getRandomValuesSpy = vi.spyOn(crypto, 'getRandomValues').mockImplementation((arr: ArrayBufferView) => {
            const view = arr as Uint32Array
            view[0] = samples[idx++]
            return arr
        })

        expect(randomUnbiasedInt(100)).toBe(0)
        // Consumed two rejected samples (0xffffffff, 4294967200) before accepting 0
        expect(getRandomValuesSpy).toHaveBeenCalledTimes(3)
        expect(randomUnbiasedInt(100)).toBe(1)
        expect(randomUnbiasedInt(100)).toBe(99)
    })
})
