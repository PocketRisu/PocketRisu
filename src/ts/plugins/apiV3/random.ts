/**
 * Return a uniformly distributed random integer in [0, max) using Web Crypto
 * rejection sampling (avoids modulo bias).
 */
export function randomUnbiasedInt(max: number): number {
    if (!Number.isInteger(max) || max <= 0 || max > 0x100000000) {
        throw new RangeError('max must be a positive 32-bit integer');
    }
    const bucketSize = Math.floor(0x100000000 / max);
    const limit = bucketSize * max;
    const buf = new Uint32Array(1);
    let value: number;
    do {
        crypto.getRandomValues(buf);
        value = buf[0];
    } while (value >= limit);
    return Math.floor(value / bucketSize);
}
