import { describe, expect, it } from 'vitest'

const { validateOutboundTargetUrl } = require('./utils.cjs') as {
    validateOutboundTargetUrl: (url: string, options: Record<string, unknown>) => Promise<unknown>
}

const interfaces = () => ({
    lan: [
        { address: '10.1.2.3' },
        { address: '2001:db8::1234' },
    ],
})
const excludeLoopbackPorts = new Set([6001])

describe('outbound self-target policy', () => {
    it('rejects literal and DNS-resolved local interfaces on the listening port', async () => {
        for (const url of [
            'http://10.1.2.3:6001/',
            'http://[::ffff:10.1.2.3]:6001/',
            'http://[2001:db8::1234]:6001/',
            'http://127.0.0.1:6001/',
        ]) {
            const origin = new URL(url).origin
            await expect(validateOutboundTargetUrl(url, {
                allowPrivateOrigins: new Set([origin]), excludeLoopbackPorts, networkInterfaces: interfaces,
            }), url).rejects.toMatchObject({ code: 'SSRF_BLOCKED', statusCode: 400 })
        }

        for (const statusCode of [400, 502]) {
            await expect(validateOutboundTargetUrl('http://model.example:6001/', {
                allowPrivateOrigins: new Set(['http://model.example:6001']),
                excludeLoopbackPorts,
                networkInterfaces: interfaces,
                lookup: async () => [{ address: '203.0.113.8' }, { address: '::ffff:10.1.2.3' }],
                statusCode,
            })).rejects.toMatchObject({ code: 'SSRF_BLOCKED', statusCode })
        }
    })

    it('allows external addresses on the listening port and local providers on another port', async () => {
        await expect(validateOutboundTargetUrl('http://model.example:6001/', {
            excludeLoopbackPorts,
            networkInterfaces: interfaces,
            lookup: async () => [{ address: '203.0.113.8' }],
        })).resolves.toBeTruthy()
        await expect(validateOutboundTargetUrl('http://10.1.2.3:6002/', {
            allowPrivateOrigins: new Set(['http://10.1.2.3:6002']),
            excludeLoopbackPorts,
            networkInterfaces: interfaces,
        })).resolves.toBeTruthy()
    })
})
