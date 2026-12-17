import { describe, expect, test, vi } from 'vitest'
import { applyPatch } from 'fast-json-patch'

vi.mock('./database.svelte', () => ({}))
vi.mock('./chatStorage', () => ({
    chatToStub: (c: any) => ({ id: c.id, name: c.name, _stub: true }),
}))
vi.mock('../globalApi.svelte', () => ({ forageStorage: { realStorage: null } }))

const { RisuSavePatcher, calculateHash } = await import('./risuSave')

const emptyToSave = () => ({
    character: [] as string[],
    chat: [] as [string, string][],
    root: false,
    botPreset: false,
    modules: false,
    plugins: false,
    pluginCustomStorage: false,
})

describe('RisuSavePatcher hash-preserving character edits', () => {
    test('detects and patches character field-value swaps that preserve calculateHash even when toSave.character is empty', async () => {
        const base = {
            characters: [{
                chaId: 'c1',
                name: 'Alpha',
                desc: 'Beta',
                lowLevelAccess: true,
                hideChatIcon: false,
                chats: [{ id: 'chat-1', name: 'Chat 1', message: [] }],
            }],
            botPresets: [],
            modules: [],
        }

        const edited = structuredClone(base)
        // Swapping values between two object keys produces the exact same
        // additive calculateHash on the character object.
        edited.characters[0].name = 'Beta'
        edited.characters[0].desc = 'Alpha'
        edited.characters[0].lowLevelAccess = false
        edited.characters[0].hideChatIcon = true

        const stubBase = { ...base.characters[0], chats: [{ id: 'chat-1', name: 'Chat 1', _stub: true }] }
        const stubEdited = { ...edited.characters[0], chats: [{ id: 'chat-1', name: 'Chat 1', _stub: true }] }
        expect(calculateHash(stubEdited)).toBe(calculateHash(stubBase))

        const patcher = new RisuSavePatcher()
        await patcher.init(structuredClone(base))
        const serverDb = structuredClone(patcher.baselineDb())

        const { patch } = await patcher.set(structuredClone(edited), emptyToSave())
        expect(patch.length).toBeGreaterThan(0)
        expect(patcher.changedCharacterIdsOfLastSet()).toEqual(['c1'])

        const applied = applyPatch(serverDb, patch, true).newDocument
        expect(applied.characters[0].name).toBe('Beta')
        expect(applied.characters[0].desc).toBe('Alpha')
        expect(applied.characters[0].lowLevelAccess).toBe(false)
        expect(applied.characters[0].hideChatIcon).toBe(true)

        // Subsequent save with no further edits must be a clean no-op
        const second = await patcher.set(structuredClone(edited), emptyToSave())
        expect(second.patch).toEqual([])
        expect(patcher.changedCharacterIdsOfLastSet()).toEqual([])
    })

    test('records changedCharacterIdsOfLastSet when tracked character has complementary integer edits that preserve calculateHash', async () => {
        const base = {
            characters: [{
                chaId: 'c1',
                name: 'Char',
                depth: 1,
                bias: 5,
                chats: [],
            }],
            botPresets: [],
            modules: [],
        }

        const edited = structuredClone(base)
        edited.characters[0].depth = 2
        edited.characters[0].bias = 4
        expect(calculateHash(edited.characters[0])).toBe(calculateHash(base.characters[0]))

        const patcher = new RisuSavePatcher()
        await patcher.init(structuredClone(base))

        const { patch } = await patcher.set(structuredClone(edited), { ...emptyToSave(), character: ['c1'] })
        expect(patch.length).toBeGreaterThan(0)
        expect(patcher.changedCharacterIdsOfLastSet()).toEqual(['c1'])
    })

    test('records changedCharacterIdsOfLastSet during structural character change when an existing character has a hash-preserving edit', async () => {
        const base = {
            characters: [{
                chaId: 'c1',
                name: 'Alpha',
                desc: 'Beta',
                chats: [],
            }],
            botPresets: [],
            modules: [],
        }

        const edited = structuredClone(base)
        edited.characters[0].name = 'Beta'
        edited.characters[0].desc = 'Alpha'
        edited.characters.push({
            chaId: 'c2',
            name: 'New',
            desc: 'Added',
            chats: [],
        })

        const patcher = new RisuSavePatcher()
        await patcher.init(structuredClone(base))

        await patcher.set(structuredClone(edited), emptyToSave())
        expect(patcher.changedCharacterIdsOfLastSet().sort()).toEqual(['c1', 'c2'])
    })
})
