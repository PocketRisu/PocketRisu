import { beforeEach, describe, expect, test, vi } from 'vitest'
import { registerMCPModule, registeredCustomPluginMCPs, unregisterMCPModule } from './pluginmcp'

describe('pluginmcp owner isolation', () => {
    beforeEach(() => {
        registeredCustomPluginMCPs.clear()
    })

    test('forbids cross-plugin overwrite and unregister while allowing owner cleanup', async () => {
        const listA = vi.fn(async () => [])
        const callA = vi.fn(async () => [])
        const listB = vi.fn(async () => [])
        const callB = vi.fn(async () => [])

        await registerMCPModule(
            { identifier: 'plugin:shared-id', name: 'A', version: '1.0', description: 'Plugin A' },
            listA,
            callA,
            'PluginA',
        )

        await expect(
            registerMCPModule(
                { identifier: 'plugin:shared-id', name: 'B', version: '1.0', description: 'Plugin B' },
                listB,
                callB,
                'PluginB',
            )
        ).rejects.toThrow(/owned by another plugin/)

        await expect(unregisterMCPModule('plugin:shared-id', 'PluginB')).rejects.toThrow(/owned by another plugin/)
        await expect(
            registerMCPModule(
                { identifier: 'plugin:shared-id', name: 'Anon', version: '1.0', description: 'Unowned' },
                listB,
                callB,
            )
        ).rejects.toThrow(/owned by another plugin/)
        await expect(unregisterMCPModule('plugin:shared-id')).rejects.toThrow(/owned by another plugin/)
        expect(registeredCustomPluginMCPs.has('plugin:shared-id')).toBe(true)

        // Same owner can replace and unregister cleanly
        await registerMCPModule(
            { identifier: 'plugin:shared-id', name: 'A2', version: '1.1', description: 'Plugin A v2' },
            listA,
            callA,
            'PluginA',
        )
        await unregisterMCPModule('plugin:shared-id', 'PluginA')
        expect(registeredCustomPluginMCPs.has('plugin:shared-id')).toBe(false)
    })
})
