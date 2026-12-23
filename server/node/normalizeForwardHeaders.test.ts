import { describe, it, expect } from 'vitest'
import utils from './utils.cjs'

const { normalizeForwardHeaders } = utils as {
    normalizeForwardHeaders: (input: unknown) => Record<string, string>
}

describe('normalizeForwardHeaders', () => {
    it('strips auth, control and hop-by-hop headers case-insensitively while preserving explicit Cookie', () => {
        const out = normalizeForwardHeaders({
            'Risu-Auth': 'jwt-secret',
            'risu-timeout-ms': '5000',
            'Risu-Url': 'https://example.com',
            'RISU-HEADER': '{}',
            'Cookie': 'upstream-session=abc',
            'Host': 'localhost:6001',
            'Connection': 'keep-alive',
            'Content-Length': '42',
            'Transfer-Encoding': 'chunked',
            'Keep-Alive': 'timeout=5',
            'Upgrade': 'websocket',
            'Authorization': 'Bearer upstream-key',
            'X-Custom-Header': 'keep-me',
        })
        expect(out).toEqual({
            Cookie: 'upstream-session=abc',
            Authorization: 'Bearer upstream-key',
            'X-Custom-Header': 'keep-me',
        })
    })
})
