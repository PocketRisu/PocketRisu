import { describe, expect, it } from 'vitest'
import { assertPluginUrlAllowed, getPluginAllowedLocalOrigins } from './pluginUrlGuard'

const APP_HREF = 'http://127.0.0.1:31234/chat'

describe('assertPluginUrlAllowed', () => {
    it('blocks relative URLs, protocol-relative URLs, and non-HTTP schemes', () => {
        for (const bad of [
            '/__desktop/setup',
            '/__desktop/api/config',
            '/__client/download',
            '/api/test_auth',
            '//evil.example/api',
            'file:///etc/passwd',
            'javascript:alert(1)',
            'data:text/plain,hello',
            'blob:http://127.0.0.1:31234/123',
            '',
        ]) {
            expect(() => assertPluginUrlAllowed(bad, APP_HREF)).toThrow()
        }
    })

    it('blocks same-origin URLs and loopback aliases targeting the app port', () => {
        for (const alias of [
            'http://127.0.0.1:31234/api/test_auth',
            'http://localhost:31234/api/test_auth',
            'http://sub.localhost:31234/api/test_auth',
            'http://127.0.0.2:31234/api/test_auth',
            'http://0.0.0.0:31234/api/test_auth',
            'http://[::]:31234/api/test_auth',
            'http://[::1]:31234/api/test_auth',
            'http://[::ffff:127.0.0.1]:31234/api/test_auth',
        ]) {
            expect(() => assertPluginUrlAllowed(alias, APP_HREF)).toThrow()
        }
    })

    it('blocks /__desktop paths on any host or port', () => {
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:54321/__desktop/setup', APP_HREF),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:54321/__desktop/api/status', APP_HREF),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('https://example.com/__desktop/setup', APP_HREF),
        ).toThrow()
    })

    it('blocks /__client paths on any host or port', () => {
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:54321/__client/download', APP_HREF, {
                allowPrivateOrigins: ['http://127.0.0.1:54321'],
            }),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('https://example.com/__client/download/123', APP_HREF),
        ).toThrow()
    })

    it('blocks blacklisted domains, subdomains, and trailing-dot variants', () => {
        expect(() => assertPluginUrlAllowed('https://risuai.xyz/api', APP_HREF)).toThrow()
        expect(() => assertPluginUrlAllowed('https://risuai.xyz./api', APP_HREF)).toThrow()
        expect(() => assertPluginUrlAllowed('https://sv.risuai.net/test', APP_HREF)).toThrow()
        expect(() => assertPluginUrlAllowed('https://account.sionyw.com./token', APP_HREF)).toThrow()
    })

    it('always blocks cloud metadata (IPv4/IPv6/trailing-dot) and link-local addresses even with allowPrivateOrigins', () => {
        const permissivePolicy = {
            allowPrivateOrigins: [
                'http://169.254.169.254:80',
                'http://[fd00:ec2::254]:80',
                'http://[fe80::1]:80',
                'http://metadata.google.internal:80',
                'http://100.100.100.200:80',
            ],
        }
        for (const blocked of [
            'http://169.254.169.254/latest/meta-data/',
            'http://169.254.169.254./latest/meta-data/',
            'http://169.254.170.2/v2/credentials',
            'http://[::ffff:169.254.169.254]/latest/meta-data/',
            'http://[::ffff:a9fe:a9fe]/latest/meta-data/',
            'http://[64:ff9b::169.254.169.254]/latest/meta-data/',
            'http://[fd00:ec2::254]/latest/meta-data/',
            'http://[fd00:0ec2:0:0:0:0:0:0254]/latest/meta-data/',
            'http://[fe80::1]/',
            'http://100.100.100.200/latest/meta-data/',
            'http://metadata.google.internal/computeMetadata/v1/',
            'http://metadata.google.internal./computeMetadata/v1/',
            'http://metadata.google.internal../computeMetadata/v1/',
            'http://metadata.goog./computeMetadata/v1/',
        ]) {
            expect(() => assertPluginUrlAllowed(blocked, APP_HREF)).toThrow()
            expect(() => assertPluginUrlAllowed(blocked, APP_HREF, permissivePolicy)).toThrow()
        }
    })

    it('blocks loopback and private network addresses by default', () => {
        for (const localUrl of [
            'http://127.0.0.1:11434/api/chat',
            'http://localhost:5001/api/v1/generate',
            'http://localhost.:5001/api/v1/generate',
            'http://sub.localhost:11434/api/chat',
            'http://10.0.0.5:8080/v1/chat/completions',
            'http://172.16.0.10:8000/v1',
            'http://192.168.1.25:11434/api/chat',
            'http://100.64.0.1:8080/v1',
            'http://[fc00::1]:8080/v1',
            'http://[fd12:3456::1]:8080/v1',
            'http://ollama.local:11434/api/chat',
            'http://litellm:4000/v1',
        ]) {
            expect(() => assertPluginUrlAllowed(localUrl, APP_HREF)).toThrow()
        }
    })

    it('recognizes local model preset endpoints only when Local Network Mode is enabled', () => {
        const settings = {
            modelPresets: [{
                profileSnapshot: {
                    endpoint: { url: 'http://model.local:4000/v1' },
                    schema: [{ key: 'customEndpoint', mapsTo: { target: 'custom', path: 'endpointUrl' } }],
                },
                userValues: { endpointUrl: 'http://192.168.1.2:5000/v1', customEndpoint: 'http://127.0.0.1:6000/v1' },
            }],
            botPresets: [{ forceReplaceUrl: 'http://localhost:7000/v1' }],
        }
        expect(getPluginAllowedLocalOrigins({ ...settings, localNetworkMode: false }).size).toBe(0)
        const origins = getPluginAllowedLocalOrigins({ ...settings, localNetworkMode: true })
        for (const url of ['http://model.local:4000/v1', 'http://192.168.1.2:5000/v1', 'http://127.0.0.1:6000/v1', 'http://localhost:7000/v1']) {
            expect(() => assertPluginUrlAllowed(url, APP_HREF, { allowPrivateOrigins: origins })).not.toThrow()
        }
    })

    it('allows external HTTPS APIs by default and configured local model origins only when Local Network Mode is enabled', () => {
        expect(assertPluginUrlAllowed('https://api.openai.com/v1/chat/completions', APP_HREF).hostname)
            .toBe('api.openai.com')

        // Local Network Mode off -> no local origins extracted
        const disabledOrigins = getPluginAllowedLocalOrigins({
            localNetworkMode: false,
            ollamaURL: 'http://127.0.0.1:11434',
        })
        expect(disabledOrigins.size).toBe(0)
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:11434/api/chat', APP_HREF, {
                allowPrivateOrigins: disabledOrigins,
            }),
        ).toThrow()

        // Local Network Mode on -> only user-configured local origins allowed
        const enabledOrigins = getPluginAllowedLocalOrigins({
            localNetworkMode: true,
            ollamaURL: 'http://127.0.0.1:11434',
            forceReplaceUrl: 'http://localhost:5001/v1',
            customModels: [
                { url: 'http://192.168.1.50:8080/v1/chat/completions' },
                { url: 'http://[fd00:ec2::254]/latest/meta-data/' },
            ],
        })
        expect(
            assertPluginUrlAllowed('http://127.0.0.1:11434/api/chat', APP_HREF, {
                allowPrivateOrigins: enabledOrigins,
            }).port,
        ).toBe('11434')
        expect(
            assertPluginUrlAllowed('http://localhost:5001/api/v1/generate', APP_HREF, {
                allowPrivateOrigins: enabledOrigins,
            }).hostname,
        ).toBe('localhost')
        expect(
            assertPluginUrlAllowed('http://192.168.1.50:8080/v1/models', APP_HREF, {
                allowPrivateOrigins: enabledOrigins,
            }).hostname,
        ).toBe('192.168.1.50')

        // Trailing-dot variant, unconfigured local port/host, app loopback port, and metadata stay blocked
        expect(() =>
            assertPluginUrlAllowed('http://localhost.:5001/api/v1/generate', APP_HREF, {
                allowPrivateOrigins: enabledOrigins,
            }),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:9999/api/chat', APP_HREF, {
                allowPrivateOrigins: enabledOrigins,
            }),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:31234/api/test_auth', APP_HREF, {
                allowPrivateOrigins: new Set(['http://127.0.0.1:31234']),
            }),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('http://[fd00:ec2::254]/latest/meta-data/', APP_HREF, {
                allowPrivateOrigins: enabledOrigins,
            }),
        ).toThrow()
    })
})
