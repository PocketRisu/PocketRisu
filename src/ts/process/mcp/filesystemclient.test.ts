import { afterEach, expect, test, vi } from 'vitest'

afterEach(() => {
    vi.unstubAllGlobals()
    vi.resetModules()
})

test('file access requires a fresh confirmation for each operation', async () => {
    const confirm = vi.fn().mockReturnValueOnce(false).mockReturnValueOnce(true)
    vi.stubGlobal('confirm', confirm)
    const getFileHandle = vi.fn().mockResolvedValue({
        getFile: async () => new File(['fixture'], 'note.txt', { type: 'text/plain' }),
    })
    vi.stubGlobal('showDirectoryPicker', async () => ({ name: 'workspace', getFileHandle }))
    const { FileSystemClient } = await import('./filesystemclient')
    const client = new FileSystemClient()
    await client.checkHandshake()

    const denied = await client.callTool('fs_read_file', { path: 'note.txt' })
    expect(denied).toEqual([{ type: 'text', text: 'File access denied by the user.' }])
    expect(getFileHandle).not.toHaveBeenCalled()

    await client.callTool('fs_read_file', { path: 'note.txt' })
    expect(getFileHandle).toHaveBeenCalledTimes(1)
    expect(confirm).toHaveBeenCalledTimes(2)
    expect(confirm).toHaveBeenLastCalledWith(expect.stringContaining('note.txt'))
})
