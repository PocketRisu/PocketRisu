import { createServer } from 'node:http'
import { once } from 'node:events'
import { expect, test } from 'vitest'
import { createClient } from './helpers/client'
import { spawnServer } from './helpers/spawnServer'

test('update-check forwards worker metadata safely and refuses self-update across backends', async () => {
    const requests: URL[] = []
    let mode: 'ok' | 'error' = 'ok'
    const upstream = createServer((req, res) => {
        const parsed = new URL(req.url!, 'http://127.0.0.1')
        requests.push(parsed)
        if (mode === 'error') {
            res.statusCode = 500
            res.setHeader('content-type', 'application/json')
            res.end(JSON.stringify({ error: 'worker failed' }))
            return
        }
        res.setHeader('content-type', 'application/json')
        res.end(JSON.stringify({
            currentVersion: '0.0.0',
            latestVersion: '9.9.9',
            hasUpdate: true,
            severity: 'required',
            canSelfUpdate: true,
        }))
    })
    upstream.listen(0, '127.0.0.1')
    await once(upstream, 'listening')
    const addr = upstream.address()
    if (!addr || typeof addr === 'string') throw new Error('No TCP port')

    try {
        const server = await spawnServer({
            env: {
                RISU_UPDATE_URL: `http://127.0.0.1:${addr.port}/check`,
                RISU_TUNNEL_DISABLED: 'true',
            },
        })
        try {
            const client = await createClient(server.port, server.password)

            // 1. Enabled update-check encodes/clips lang and forces canSelfUpdate: false
            const okRes = await fetch(`http://127.0.0.1:${server.port}/api/update-check?lang=ko%26evil=1234567890123456`)
            expect(okRes.status).toBe(200)
            const okJson = await okRes.json()
            expect(okJson.hasUpdate).toBe(true)
            expect(okJson.canSelfUpdate).toBe(false)
            expect(typeof okJson.deploymentType).toBe('string')
            expect(okJson.deploymentType.length).toBeGreaterThan(0)

            expect(requests).toHaveLength(1)
            const sent = requests[0]
            expect(sent.pathname).toBe('/check')
            expect(sent.searchParams.get('v')).toBe('0.0.0')
            expect(sent.searchParams.get('d')).toBe(okJson.deploymentType)
            expect(sent.searchParams.get('os')).toMatch(/.+-.+/)
            expect(sent.searchParams.get('id')).toBeTruthy()
            expect(sent.searchParams.get('l')).toBe('ko&evil=12345678')
            expect(sent.searchParams.has('evil')).toBe(false)

            // 2. Non-2xx JSON response from update worker falls back cleanly
            mode = 'error'
            const errRes = await fetch(`http://127.0.0.1:${server.port}/api/update-check`)
            expect(errRes.status).toBe(200)
            const errJson = await errRes.json()
            expect(errJson).toMatchObject({
                currentVersion: '0.0.0',
                hasUpdate: false,
                severity: 'none',
                canSelfUpdate: false,
            })

            // 3. /api/self-update requires auth and returns 503 when authenticated
            const unauth = await fetch(`http://127.0.0.1:${server.port}/api/self-update`, { method: 'POST' })
            expect(unauth.status).toBe(400)

            const sessRes = await client.fetch('/api/session', { method: 'POST' })
            expect(sessRes.status).toBe(200)
            const setCookie = sessRes.headers.get('set-cookie') || ''
            const cookie = setCookie.split(';')[0]
            const authed = await client.fetch('/api/self-update', {
                method: 'POST',
                headers: cookie ? { cookie } : undefined,
            })
            expect(authed.status).toBe(503)
        } finally {
            await server.cleanup()
        }

        // 4. RISU_UPDATE_CHECK=false suppresses upstream requests
        const beforeDisabled = requests.length
        const disabledServer = await spawnServer({
            env: {
                RISU_UPDATE_URL: `http://127.0.0.1:${addr.port}/check`,
                RISU_UPDATE_CHECK: 'false',
                RISU_TUNNEL_DISABLED: 'true',
            },
        })
        try {
            const res = await fetch(`http://127.0.0.1:${disabledServer.port}/api/update-check`)
            expect(res.status).toBe(200)
            expect(await res.json()).toMatchObject({
                disabled: true,
                hasUpdate: false,
                severity: 'none',
                canSelfUpdate: false,
            })
            expect(requests).toHaveLength(beforeDisabled)
        } finally {
            await disabledServer.cleanup()
        }
    } finally {
        upstream.close()
    }
})
