import { afterEach, expect, test, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { assetViewerStore, closeAssetViewer, openAssetViewer } from 'src/ts/assetViewer.svelte'
import { getFileSrc } from 'src/ts/globalApi.svelte'
import AssetViewer from './AssetViewer.svelte'

vi.mock('src/ts/globalApi.svelte', () => ({ getFileSrc: vi.fn(async (path: string) => '/' + path) }))
let viewer: ReturnType<typeof mount>
afterEach(async () => {
    if (viewer) await unmount(viewer)
    closeAssetViewer()
    document.body.replaceChildren()
    vi.clearAllMocks()
})

test('a large library only resolves the first page, but search reaches the last image', async () => {
    openAssetViewer('gallery', Array.from({ length: 1000 }, (_, i) => ['Image ' + i, i + '.png', 'png']))
    viewer = mount(AssetViewer, { target: document.body })
    await tick()
    expect(vi.mocked(getFileSrc).mock.calls.length).toBeLessThan(200)
    const search = document.querySelector('input')!
    search.value = 'Image 999'
    search.dispatchEvent(new Event('input', { bubbles: true }))
    await tick()
    await tick()
    expect(document.querySelectorAll('img')).toHaveLength(1)
    expect(document.querySelector('img')?.getAttribute('src')).toBe('/999.png')
    document.querySelector('img')!.click()
    await tick()
    expect(document.querySelector('.asset-zoom-track')).toBeTruthy()
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    await tick()
    expect(assetViewerStore.open).toBe(true)
    expect(document.querySelector('.asset-zoom-track')).toBeNull()
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    expect(assetViewerStore.open).toBe(false)
})
