import { describe, it, expect, vi, beforeEach } from 'vitest'
import * as fflate from 'fflate'

const db = { characters: [] as any[], personas: [] as any[] }
const alertError = vi.fn()
const notifySuccess = vi.fn()
const importCharacterProcess = vi.fn()
const selectSingleFile = vi.fn()
let packageZip: Uint8Array

vi.mock('fflate', async (orig) => {
    const actual = await orig<typeof import('fflate')>()
    return {
        ...actual,
        unzip: (data: Uint8Array, cb: (err: unknown, out?: fflate.Unzipped) => void) => {
            try { cb(null, actual.unzipSync(data)) } catch (err) { cb(err) }
        },
    }
})
vi.mock('./util', () => ({
    selectSingleFile: () => selectSingleFile(),
    asBuffer: (data: Uint8Array) => data.slice(),
}))
vi.mock('./alert', () => ({
    alertConfirm: async () => true,
    alertError: (e: unknown) => alertError(e),
    alertStore: { set: () => {} },
    alertWait: () => {},
    notifySuccess: (m: string) => notifySuccess(m),
}))
vi.mock('./characterCards', () => ({
    exportCharacterCard: vi.fn(),
    importCharacterProcess: (arg: unknown) => importCharacterProcess(arg),
}))
vi.mock('./globalApi.svelte', () => ({
    LocalWriter: class {},
    VirtualWriter: class {},
    readImage: vi.fn(),
    checkCharOrder: () => {},
}))
vi.mock('src/lang', () => ({ language: new Proxy({}, { get: (_t, key) => String(key) }) }))
vi.mock('./storage/database.svelte', () => ({
    getDatabase: () => db,
    setDatabase: () => {},
    saveImage: vi.fn(),
    normalizeChat: (chat: unknown) => chat,
}))
vi.mock('./storage/chatStorage', () => ({ fetchChatFromServer: vi.fn() }))
vi.mock('./characters', () => ({ createBlankChar: () => ({ name: '', chaId: 'blank', chats: [] }) }))
vi.mock('./process/processzip', () => ({ CharXWriter: class {} }))
vi.mock('./process/files/inlays', () => ({
    getInlayAsset: vi.fn(), setInlayAsset: vi.fn(), getInlayInfosBatch: vi.fn(), reencodeImage: vi.fn(),
}))
vi.mock('./process/files/inlayMeta', () => ({ getInlayMeta: vi.fn(), setInlayMeta: vi.fn() }))
vi.mock('./pngChunk', () => ({ PngChunk: {} }))

const { importCharacterPackage, importPackageToCharacter, scanCharacterInlayIds } = await import('./characterPackage')

const json = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

describe('importCharacterPackage', () => {
    beforeEach(() => {
        alertError.mockClear()
        importCharacterProcess.mockReset()
        notifySuccess.mockClear()
        selectSingleFile.mockReset()
        selectSingleFile.mockImplementation(async () => ({ name: 'package.zip', data: packageZip }))
        db.characters = [{
            name: 'Existing',
            chaId: 'existing',
            chatPage: 0,
            chats: [{ name: 'My chat', message: [{ role: 'user', data: 'mine' }] }],
        }]
        packageZip = fflate.zipSync({
            'manifest.json': json({
                type: 'risuCharacterPackage',
                version: 1,
                createdAt: '',
                character: { name: 'Packaged', file: 'character/packaged.charx' },
                chats: { count: 1, file: 'chats.json' },
            }),
            'character/packaged.charx': new Uint8Array([1, 2, 3]),
            'chats.json': json({ type: 'risuAllChats', ver: 2, data: [{ name: 'Package chat', message: [] }] }),
        })
    })

    it('adds nothing when the card is declined, even if another device added a character', async () => {
        // A declined low-level access prompt: with returnCharacter the importer
        // gives false. Meanwhile a rebase brought in a character from another
        // device, so the count alone would look like a success.
        importCharacterProcess.mockImplementation(async () => {
            db.characters.push({ name: 'Remote', chaId: 'remote', chats: [] })
            return false
        })
        await importCharacterPackage()
        expect(importCharacterProcess).toHaveBeenCalledWith(expect.objectContaining({ returnCharacter: true }))
        expect(db.characters.map((c: { chaId: string }) => c.chaId)).toEqual(['existing', 'remote'])
        expect(db.characters[0].chats.map((c: { name: string }) => c.name)).toEqual(['My chat'])
        expect(db.characters[1].chats).toEqual([])
        expect(alertError).toHaveBeenCalled()
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it('gives the package chats to the card it imported', async () => {
        // returnCharacter hands the card back without adding it.
        importCharacterProcess.mockImplementation(async () => ({ name: 'Packaged', chaId: 'packaged', chats: [] }))
        await importCharacterPackage()
        expect(db.characters.map((c: { chaId: string }) => c.chaId)).toEqual(['existing', 'packaged'])
        expect(db.characters[0].chats.map((c: { name: string }) => c.name)).toEqual(['My chat'])
        expect(db.characters[1].chats.map((c: { name: string }) => c.name)).toEqual(['Package chat'])
        expect(notifySuccess).toHaveBeenCalled()
    })

    it('scans inlay references in swipes and chat scriptstate as well as msg.data', () => {
        const ids = scanCharacterInlayIds({
            chats: [{
                scriptstate: { $img: '{{inlay::var-img}}' },
                message: [{
                    role: 'char',
                    data: 'shown {{inlay::data-img}}',
                    swipes: ['alt {{inlayed::swipe-img}}'],
                }],
            }],
        } as any)
        expect([...ids].sort()).toEqual(['data-img', 'swipe-img', 'var-img'])
    })
})

describe('importPackageToCharacter', () => {
    beforeEach(() => {
        alertError.mockClear()
        notifySuccess.mockClear()
        selectSingleFile.mockReset()
        db.characters = [
            {
                name: 'Target',
                chaId: 'target-id',
                chatPage: 0,
                chats: [{ name: 'Original chat', message: [] }],
            },
            {
                name: 'Other',
                chaId: 'other-id',
                chatPage: 0,
                chats: [{ name: 'Other chat', message: [] }],
            },
        ]
        packageZip = fflate.zipSync({
            'manifest.json': json({
                type: 'risuCharacterPackage',
                version: 1,
                createdAt: '',
                character: { name: 'Target', file: '', isEmpty: true },
                chats: { count: 1, file: 'chats.json' },
            }),
            'chats.json': json({ type: 'risuAllChats', ver: 2, data: [{ name: 'Imported chat', message: [] }] }),
        })
    })

    it('keeps importing into the original chaId when a character is inserted at index 0 while picker is open', async () => {
        selectSingleFile.mockImplementation(async () => {
            db.characters.unshift({
                name: 'Inserted',
                chaId: 'inserted-id',
                chatPage: 0,
                chats: [{ name: 'Inserted chat', message: [] }],
            })
            return { name: 'package.zip', data: packageZip }
        })

        await importPackageToCharacter(0)

        expect(db.characters.map((c: { chaId: string }) => c.chaId)).toEqual(['inserted-id', 'target-id', 'other-id'])
        expect(db.characters[0].chats.map((c: { name: string }) => c.name)).toEqual(['Inserted chat'])
        expect(db.characters[1].chats.map((c: { name: string }) => c.name)).toEqual(['Imported chat', 'Original chat'])
        expect(db.characters[2].chats.map((c: { name: string }) => c.name)).toEqual(['Other chat'])
        expect(alertError).not.toHaveBeenCalled()
        expect(notifySuccess).toHaveBeenCalled()
    })

    it('aborts safely without modifying any other character when the original character is deleted while picker is open', async () => {
        selectSingleFile.mockImplementation(async () => {
            db.characters.shift()
            return { name: 'package.zip', data: packageZip }
        })

        await importPackageToCharacter(0)

        expect(db.characters.map((c: { chaId: string }) => c.chaId)).toEqual(['other-id'])
        expect(db.characters[0].chats.map((c: { name: string }) => c.name)).toEqual(['Other chat'])
        expect(alertError).toHaveBeenCalledWith('Character not found')
        expect(notifySuccess).not.toHaveBeenCalled()
    })
})
