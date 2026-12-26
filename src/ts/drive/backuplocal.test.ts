import { expect, test, vi } from 'vitest'
import { SavePartialLocalBackup } from './backuplocal'

const { read, write, fail } = vi.hoisted(() => ({
    read: vi.fn(async () => new Uint8Array([1, 2, 3])),
    write: vi.fn(),
    fail: vi.fn(),
}))

vi.mock('../globalApi.svelte', () => ({
    forageStorage: { getItem: read },
    LocalWriter: class {
        async init() { return true }
        writeBackup = write
        async close() {}
    },
}))
vi.mock('../alert', () => ({
    alertConfirm: async () => true, alertWait: vi.fn(), alertError: fail, notifySuccess: vi.fn(),
}))
vi.mock('src/lang', () => ({ language: {} }))
vi.mock('../characterArchive', () => ({ fetchArchivedCharactersInline: async () => [] }))
vi.mock('../storage/chatStorage', () => ({}))
vi.mock('../plugins/pluginStorageStore', () => ({ snapshotAll: async () => ({}) }))
vi.mock('../storage/risuSave', () => ({ encodeRisuSaveLegacy: () => new Uint8Array([4]) }))
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => ({
        characters: [{ image: 'assets/main.webp', chats: [], additionalAssets: [['sound', 'assets/song.mp3']] }],
        userIcon: 'assets/user.png',
        personas: [{ icon: 'assets/avatar.jpg' }, { icon: 'assets/main.webp' }],
        customBackground: 'other/not-an-asset.png',
    }),
}))

test('partial backups include selected assets of any format exactly once and skip unrelated keys', async () => {
    await SavePartialLocalBackup()
    expect(fail).not.toHaveBeenCalled()
    const selected = ['assets/main.webp', 'assets/user.png', 'assets/avatar.jpg']
    expect(read.mock.calls).toEqual(selected.map(key => [key]))
    expect(write.mock.calls.map(([name]) => name)).toEqual([...selected, 'database.risudat'])
})
