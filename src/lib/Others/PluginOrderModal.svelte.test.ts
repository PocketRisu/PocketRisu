import { expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import PluginOrderModal from './PluginOrderModal.svelte'

const { db, save, load } = vi.hoisted(() => ({
    db: { plugins: [
        { name: 'A', version: '3.0', enabled: true, folderId: 'f' },
        { name: 'old', version: '2.1', enabled: true },
        { name: 'B', version: '3.0', enabled: false },
    ] },
    save: vi.fn(), load: vi.fn(),
}))

vi.mock('src/ts/stores.svelte', () => ({ DBState: { db } }))
vi.mock('src/ts/globalApi.svelte', () => ({ requestImmediateSave: save }))
vi.mock('src/ts/plugins/plugins.svelte', () => ({ loadPlugins: load }))
vi.mock('src/lang', () => ({ language: { moveUp: 'Up', moveDown: 'Down', apply: 'Apply', cancel: 'Cancel', close: 'Close' } }))
vi.mock('src/ts/util', () => ({ sortableOptions: {} }))
vi.mock('sortablejs', () => ({ default: { create: () => ({ destroy() {} }) } }))

it('stages V3 moves until Apply, preserving disabled plugins, folders and live changes', async () => {
    const target = document.createElement('div')
    const onclose = vi.fn()
    const open = () => mount(PluginOrderModal, { target, props: { onclose } })
    const button = (label: string) => Array.from(target.querySelectorAll('button')).find(el => el.textContent?.trim() === label)!
    const move = async () => {
        const controls = target.querySelectorAll<HTMLButtonElement>('.plugin-order-down')
        expect(controls).toHaveLength(2)
        controls[0].click()
        await tick()
    }

    let view = open()
    await move()
    button('Cancel').click()
    expect(save).not.toHaveBeenCalled()
    expect(load).not.toHaveBeenCalled()
    expect(db.plugins.map(p => p.name)).toEqual(['A', 'old', 'B'])
    await unmount(view)

    view = open()
    await move()
    db.plugins[0] = { ...db.plugins[0], folderId: 'moved' }
    db.plugins.push({ name: 'C', version: '3.0', enabled: true })
    button('Apply').click()
    expect(db.plugins.map(p => p.name)).toEqual(['old', 'B', 'A', 'C'])
    expect(db.plugins[1].enabled).toBe(false)
    expect(db.plugins[2].folderId).toBe('moved')
    expect(load).toHaveBeenCalledOnce()
    expect(save).toHaveBeenCalledOnce()
    expect(onclose).toHaveBeenCalledTimes(2)
    await unmount(view)
})
