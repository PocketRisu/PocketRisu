import { afterEach, expect, test, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import PluginStorageViewer from './PluginStorageViewer.svelte'
import { language } from 'src/lang'

function pendingValue<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>(done => { resolve = done })
    return { resolve, promise }
}

const storage = vi.hoisted(() => ({
    removeItem: vi.fn(), removeLocal: vi.fn(), removeOwner: vi.fn(), getItem: vi.fn(),
}))
vi.mock('src/ts/plugins/pluginStorageStore', () => ({
    refreshIndex: async () => {}, keys: () => ['first', 'second'], size: () => 42,
    removeItem: storage.removeItem, getItem: storage.getItem,
}))
vi.mock('src/ts/plugins/pluginSafeClass', () => ({
    SafeLocalStorage: class {
        keys() { return ['second'] }
        getItem() { return 'local' }
        removeItem = storage.removeLocal
    },
    SafeLocalPluginStorage: class {},
}))
vi.mock('src/ts/plugins/pluginStorageMeta', () => ({ getOwners: async () => ({}), removeOwner: storage.removeOwner }))
vi.mock('src/ts/alert', () => ({ alertConfirm: async () => true, notifyError: vi.fn(), notifySuccess: vi.fn() }))

let component: ReturnType<typeof mount>
async function renderViewer() {
    component = mount(PluginStorageViewer, { target: document.body })
    await vi.waitFor(() => expect(document.querySelector('[title="first"]')).toBeTruthy())
}
function button(text: string) {
    return [...document.querySelectorAll('button')].find(el => el.textContent.trim() === text)!
}

afterEach(async () => {
    await unmount(component)
    document.body.replaceChildren()
    vi.clearAllMocks()
})

test('a slow delete cannot switch the remaining keys or owner records to a different backend', async () => {
    const pending = pendingValue<void>()
    storage.removeItem.mockReturnValueOnce(pending.promise)
    await renderViewer()
    button(language.pluginStorageBulkDeleteAll(2)).click()
    await tick()
    expect(storage.removeItem).toHaveBeenCalledWith('first')
    button(language.pluginStorageBackendLocal).click()
    await tick()
    pending.resolve()
    await vi.waitFor(() => expect(storage.removeOwner).toHaveBeenCalledTimes(2))
    expect(storage.removeLocal).not.toHaveBeenCalled()
    expect(storage.removeOwner.mock.calls).toEqual([['save', 'first'], ['save', 'second']])
    expect(storage.removeItem.mock.calls).toEqual([['first'], ['second']])
})

test('a late value must not open for editing after switching backends', async () => {
    const pending = pendingValue<string>()
    storage.getItem.mockReturnValueOnce(pending.promise)
    await renderViewer()
    document.querySelector<HTMLElement>('[title="first"]')!.click()
    await tick()
    expect(storage.getItem).toHaveBeenCalledWith('first')
    button(language.pluginStorageBackendLocal).click()
    await tick()
    pending.resolve('old save value')
    await pending.promise
    await tick()
    await tick()
    expect(document.querySelector('[role=dialog]')).toBeNull()
})

test('save filters explicitly cover loaded values only and do not retrieve unopened keys', async () => {
    await renderViewer()
    const input = document.querySelectorAll('input')[1]
    expect(input.placeholder).toBe(language.pluginStorageSearchLoaded)
    input.value = 'missing'
    input.dispatchEvent(new Event('input', { bubbles: true }))
    await tick()
    expect(document.body.textContent).toContain(language.searchNoResults)
    expect(storage.getItem).not.toHaveBeenCalled()
    expect(button(language.pluginStorageBulkDeleteShown(0)).disabled).toBe(true)
    button(language.pluginStorageBackendLocal).click()
    await tick()
    expect(input.placeholder).toBe(language.pluginStorageSearchValue)
})
