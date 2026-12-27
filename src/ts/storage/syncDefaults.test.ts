import { describe, test, expect, vi } from 'vitest'

// Exercise the real boot path without a running server.
vi.mock('../stores.svelte', () => {
    const state: { db: any } = { db: {} }
    const noopStore = { subscribe: () => () => {}, set: () => {}, update: () => {} }
    return {
        DBState: state,
        selectedCharID: noopStore,
        selIdState: { selId: -1 },
    }
})
vi.mock('../globalApi.svelte', () => ({
    forageStorage: { realStorage: null },
    downloadFile: () => {},
    saveAsset: () => Promise.resolve(''),
}))
vi.mock('../alert', () => ({
    notifySuccess: () => {},
    notifyWarning: vi.fn(),
    alertError: () => {},
}))
vi.mock('../../lang', () => ({
    language: { recoveredPresetName: 'Recovered Preset', recoveredPresetNotice: 'recovered' },
    changeLanguage: () => {},
}))

const { setDatabase, folderDisplayMode } = await import('./database.svelte')
const { DBState } = await import('../stores.svelte')
const { defaultAutoSuggestPrompt, legacyAutoSuggestPrompt } = await import('./defaultPrompts')

describe('database defaults on upgrade', () => {
    test('only the exact legacy suggestion prompt migrates, including inside presets', () => {
        const edited = legacyAutoSuggestPrompt + ' '
        setDatabase({
            autoSuggestPrompt: legacyAutoSuggestPrompt,
            botPresets: [
                { name: 'old', autoSuggestPrompt: legacyAutoSuggestPrompt },
                { name: 'custom', autoSuggestPrompt: edited },
                { name: 'blank', autoSuggestPrompt: '' },
            ],
        } as any)
        expect(DBState.db.autoSuggestPrompt).toBe(defaultAutoSuggestPrompt)
        expect(DBState.db.botPresets.map(p => p.autoSuggestPrompt)).toEqual([defaultAutoSuggestPrompt, edited, ''])
        expect(DBState.db.requestLocation).toBe('')
        expect(DBState.db.confirmOnLeave).toBe(false)
        setDatabase({ autoSuggestPrompt: edited, requestLocation: 'here', confirmOnLeave: true, useLegacyMacOSCtrlHotkeys: true } as any)
        expect(DBState.db).toMatchObject({ autoSuggestPrompt: edited, requestLocation: 'here', confirmOnLeave: true, useLegacyMacOSCtrlHotkeys: true })
    })

    test('keeps upstream icons, existing images and explicit display choices in order', () => {
        const common = { name: 'folder', data: ['abc'], color: 'green', icon: 'paw' }
        const folders = [
            { ...common, id: 'a' },
            { ...common, id: 'b', imgFile: 'assets/cover.png' },
            { ...common, id: 'c', nodeOnlyDisplay: 'name' as const, nodeOnlyIcon: 'star' },
        ]
        setDatabase({ characterOrder: folders } as any)
        expect(DBState.db.characterOrder).toEqual(folders)
        expect(folders.map(folderDisplayMode)).toEqual(['icon', 'image', 'name'])
    })
})
