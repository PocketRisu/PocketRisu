import { expect, test, vi } from 'vitest'
import { get } from 'svelte/store'
import { mount, tick, unmount } from 'svelte'
import { language } from 'src/lang'
import { CharConfigSubMenu, DBState, selectedCharID } from 'src/ts/stores.svelte'
import { removeChar } from 'src/ts/characters'
import CharConfig from './CharConfig.svelte'

vi.mock('src/ts/characters', async importOriginal => ({
    ...await importOriginal<typeof import('src/ts/characters')>(),
    removeChar: vi.fn(),
}))

test('a protected character can be trashed by id without exposing editing or export', async () => {
    const card = { type: 'character', name: 'Protected', chaId: 'private-id', license: 'private', chatPage: 0, chats: [{ note: '' }] }
    DBState.db.characters = [card as any, { ...card, chaId: 'editable', license: '', name: 'Editable' } as any]
    selectedCharID.set(0)
    CharConfigSubMenu.set(6)
    const target = document.createElement('div')
    const view = mount(CharConfig, { target })
    try {
        await tick()
        expect(get(CharConfigSubMenu)).toBe(0)
        expect(target.textContent).not.toContain(language.exportCharacter)
        expect(target.textContent).not.toContain(language.convertToModule)
        expect(target.textContent).not.toContain(language.characterName)
        const trash = [...target.querySelectorAll('button')].find(el => el.textContent.includes(language.moveToTrash))
        expect(trash).toBeDefined()
        trash!.click()
        expect(removeChar).toHaveBeenCalledWith('private-id', 'Protected')

        selectedCharID.set(-1)
        await tick()
        expect(target.textContent).not.toContain(language.moveToTrash)
        selectedCharID.set(1)
        await tick()
        expect(target.textContent).toContain(language.characterName)
    } finally {
        await unmount(view)
        selectedCharID.set(-1)
    }
})
