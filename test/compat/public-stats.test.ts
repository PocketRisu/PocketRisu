import { createServer } from 'node:http'
import { once } from 'node:events'
import { expect, test } from 'vitest'
import { spawnServer } from './helpers/spawnServer'

test('public stats can be disabled independently of update checks', async () => {
    const stats = { dau: 4, yesterdayDau: 3, visits: 7, timezone: 'UTC' }
    const hits: string[] = []
    const upstream = createServer((req, res) => {
        hits.push(req.url!)
        res.end(JSON.stringify(stats))
    })
    upstream.listen(0, '127.0.0.1')
    await once(upstream, 'listening')
    const addr = upstream.address()
    if (!addr || typeof addr === 'string') throw new Error('No TCP port')
    try {
        for (const enabled of [false, true]) {
            const server = await spawnServer({ env: {
                RISU_UPDATE_URL: 'http://127.0.0.1:' + addr.port + '/check',
                RISU_UPDATE_CHECK: 'false',
                RISU_PUBLIC_STATS_CHECK: String(enabled),
            } })
            try {
                const response = await fetch('http://127.0.0.1:' + server.port + '/api/public-stats')
                expect(await response.json()).toEqual(enabled ? stats : { disabled: true })
                expect(hits).toEqual(enabled ? ['/api/public-stats'] : [])
            } finally { await server.cleanup() }
        }
    } finally { upstream.close() }
})
