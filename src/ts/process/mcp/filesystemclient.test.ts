import { afterEach, expect, test, vi } from 'vitest'

vi.mock('../../globalApi.svelte', () => ({
    fetchNative: vi.fn(),
    openURL: vi.fn(),
}))
vi.mock('../../alert', () => ({
    alertInput: vi.fn(),
    alertTOS: vi.fn(),
}))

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

    confirm.mockReturnValueOnce(false)
    const deniedDelete = await client.callTool('fs_delete_file', { path: 'note.txt' })
    expect(deniedDelete).toEqual([{ type: 'text', text: 'File access denied by the user.' }])
    expect(confirm).toHaveBeenLastCalledWith(expect.stringContaining('change or replace files'))

    const traversal = await client.callTool('fs_read_file', { path: '../secret.txt' })
    expect(traversal[0].type === 'text' ? traversal[0].text : '').toContain('relative path')
    expect(confirm).toHaveBeenCalledTimes(3)
})

test('MCP filesystem glob search is linear-time (ReDoS-safe) and enforces import URL boundaries', async () => {
    vi.stubGlobal('confirm', () => true)
    const entries = async function* () {
        yield ['aaaaaaaaaaaaaaaaaaaaaaaaaac', { kind: 'file', getFile: async () => new File([''], 'aaaaaaaaaaaaaaaaaaaaaaaaaac') }]
        yield ['report-2026.txt', { kind: 'file', getFile: async () => new File([''], 'report-2026.txt') }]
    }
    vi.stubGlobal('showDirectoryPicker', async () => ({ name: 'workspace', entries }))
    const { FileSystemClient } = await import('./filesystemclient')
    const client = new FileSystemClient()
    await client.checkHandshake()

    const start = performance.now()
    const res = await client.callTool('fs_search_files', {
        pattern: '*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b',
    })
    const elapsed = performance.now() - start
    expect(elapsed).toBeLessThan(100)
    expect(res[0].type === 'text' ? res[0].text : '').toContain('No matches found')

    const matchRes = await client.callTool('fs_search_files', { pattern: 'report-????.txt' })
    expect(matchRes[0].type === 'text' ? matchRes[0].text : '').toContain('report-2026.txt')

    // MCP import URL validation rejects prefix spoofing
    const { isAllowedMcpImportUrl } = await import('./mcplib')
    expect(isAllowedMcpImportUrl('http://127.0.0.1:8080/mcp')).toBe(true)
    expect(isAllowedMcpImportUrl('http://localhost:3000/mcp')).toBe(true)
    expect(isAllowedMcpImportUrl('https://mcp.example.com/sse')).toBe(true)
    expect(isAllowedMcpImportUrl('http://127.evil.com/mcp')).toBe(false)
    expect(isAllowedMcpImportUrl('http://localhost.evil.com/mcp')).toBe(false)
    expect(isAllowedMcpImportUrl('javascript:alert(1)')).toBe(false)
})
