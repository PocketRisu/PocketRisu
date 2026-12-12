import { expect, test, vi } from 'vitest'
import { postChatFile } from '../multisend'

const { notifyError, postInlayAsset, selectMultipleFile } = vi.hoisted(() => ({
    notifyError: vi.fn(),
    postInlayAsset: vi.fn(),
    selectMultipleFile: vi.fn(),
}))

vi.mock('src/ts/alert', () => ({ notifyError }))
vi.mock('src/ts/util', () => ({ selectMultipleFile }))
vi.mock('../inlays', () => ({ postInlayAsset }))
vi.mock('src/ts/storage/database.svelte', () => ({}))
vi.mock('src/ts/stores.svelte', () => ({}))
vi.mock('src/ts/globalApi.svelte', () => ({}))
vi.mock('../../index.svelte', () => ({}))
vi.mock('../../generationState', () => ({}))
vi.mock('../../memory/hypamemory', () => ({}))

test('one unreadable image reports its filename and preserves both adjacent attachments in order', async () => {
    selectMultipleFile.mockResolvedValue(['first.png', 'broken.png', 'last.png'].map(name => ({ name, data: new Uint8Array() })))
    const failure = new Error('Failed to decode inlay image data')
    postInlayAsset.mockResolvedValueOnce('first').mockRejectedValueOnce(failure).mockResolvedValueOnce('last')

    await expect(postChatFile('')).resolves.toEqual([
        { type: 'asset', data: 'first' },
        { type: 'asset', data: 'last' },
    ])
    expect(notifyError).toHaveBeenCalledTimes(1)
    expect(notifyError).toHaveBeenCalledWith(failure, { description: 'broken.png', source: 'attachment' })
})
