import { afterEach, describe, expect, it, vi } from 'vitest'

// getPersonaPrompt() reads getDatabase() (-> DBState.db) and get(selectedCharID).
// Mock both sources so we can drive the chat's bindedPersona and the global
// personaPrompt independently. selectedCharID must be a real store so the
// module-under-test's `get(selectedCharID)` resolves.
// vi.mock factories are hoisted above imports, so the shared state they close
// over must be created with vi.hoisted().
const mocks = vi.hoisted(() => {
    const { writable } = require('svelte/store')
    return {
        selectedCharID: writable(0),
        dbRef: { db: {} as any },
        selIdState: { selId: -1 },
    }
})

vi.mock(import('./stores.svelte'), () => ({
    selectedCharID: mocks.selectedCharID,
    DBState: mocks.dbRef,
    selIdState: mocks.selIdState,
} as any))
vi.mock(import('./storage/database.svelte'), () => ({
    getDatabase: () => mocks.dbRef.db,
} as any))

import { base64url, encodeMultilangString, getPersonaPrompt, parseKeyValue, parseMultilangString, selectFileByDom } from './util'

// Regression guard for the persona-prompt bind bug:
// when a chat has a bindedPersona, getPersonaPrompt() must return that
// persona's prompt — independently of the global DBState.db.personaPrompt.
// The prompt builder gates the personaPrompt block on this function's result,
// so if it fell back to the (empty) global value the block would be dropped.

function setup(opts: {
    globalPersonaPrompt: string
    bindedPersona?: string
    personas?: Array<{ id: string, personaPrompt: string }>
}) {
    mocks.selectedCharID.set(0)
    mocks.dbRef.db = {
        personaPrompt: opts.globalPersonaPrompt,
        personas: opts.personas ?? [],
        characters: [
            {
                chatPage: 0,
                chats: [
                    { bindedPersona: opts.bindedPersona ?? '' },
                ],
            },
        ],
    }
}

describe('getPersonaPrompt', () => {
    it('returns the global personaPrompt when no persona is bound', () => {
        setup({ globalPersonaPrompt: 'global prompt' })
        expect(getPersonaPrompt()).toBe('global prompt')
    })

    it('returns the bound persona prompt even when the global personaPrompt is empty', () => {
        // This is the regressing case: global empty, bound persona non-empty.
        setup({
            globalPersonaPrompt: '',
            bindedPersona: 'p1',
            personas: [{ id: 'p1', personaPrompt: 'bound prompt' }],
        })
        expect(getPersonaPrompt()).toBe('bound prompt')
    })

    it('prefers the bound persona prompt over the global one', () => {
        setup({
            globalPersonaPrompt: 'global prompt',
            bindedPersona: 'p1',
            personas: [{ id: 'p1', personaPrompt: 'bound prompt' }],
        })
        expect(getPersonaPrompt()).toBe('bound prompt')
    })

    it('falls back to the global prompt when bindedPersona id is not found', () => {
        setup({
            globalPersonaPrompt: 'global prompt',
            bindedPersona: 'missing',
            personas: [{ id: 'p1', personaPrompt: 'bound prompt' }],
        })
        expect(getPersonaPrompt()).toBe('global prompt')
    })

    it('returns empty string when global is empty and no persona is bound', () => {
        setup({ globalPersonaPrompt: '' })
        expect(getPersonaPrompt()).toBe('')
    })
})

describe('selectFileByDom', () => {
    afterEach(() => {
        vi.restoreAllMocks()
        document.body.innerHTML = ''
    })

    function spyOnClick() {
        const clicked: HTMLInputElement[] = []
        vi.spyOn(HTMLInputElement.prototype, 'click').mockImplementation(function (this: HTMLInputElement) {
            expect(document.body.contains(this)).toBe(true)
            expect(this.style.display).not.toBe('none')
            expect(this.style.position).toBe('fixed')
            expect(this.style.left).toBe('-9999px')
            expect(this.tabIndex).toBe(-1)
            expect(this.getAttribute('aria-hidden')).toBe('true')
            clicked.push(this)
        })
        return clicked
    }

    it('mounts a hidden input before clicking and resolves filtered files on change', async () => {
        mocks.dbRef.db = { allowAllExtentionFiles: false }
        const clicked = spyOnClick()

        const promise = selectFileByDom(['json', 'txt'], 'multiple')
        expect(clicked).toHaveLength(1)
        const input = clicked[0]
        expect(input.accept).toBe('.json,.txt')
        expect(input.multiple).toBe(true)

        const goodFile = new File(['{}'], 'ok.json')
        const ignoredFile = new File(['x'], 'skip.png')
        Object.defineProperty(input, 'files', {
            configurable: true,
            value: [goodFile, ignoredFile],
        })
        input.dispatchEvent(new Event('change'))

        await expect(promise).resolves.toEqual([goodFile])
        expect(document.body.contains(input)).toBe(false)
    })

    it('removes the input and resolves [] when change fires with no files', async () => {
        mocks.dbRef.db = { allowAllExtentionFiles: false }
        const clicked = spyOnClick()

        const promise = selectFileByDom(['bin'])
        const input = clicked[0]
        Object.defineProperty(input, 'files', {
            configurable: true,
            value: [],
        })
        input.dispatchEvent(new Event('change'))

        await expect(promise).resolves.toEqual([])
        expect(document.body.contains(input)).toBe(false)
    })

    it('removes the input and resolves [] when cancelled', async () => {
        mocks.dbRef.db = { allowAllExtentionFiles: false }
        const clicked = spyOnClick()

        const promise = selectFileByDom(['bin'])
        const input = clicked[0]
        input.dispatchEvent(new Event('cancel'))

        await expect(promise).resolves.toEqual([])
        expect(document.body.contains(input)).toBe(false)
    })
})

describe('browser file picker', () => {
    it('settles a native cancel without reporting an invalid extension or leaving an input behind', async () => {
        const { selectSingleFile } = await import('./util')
        const result = selectSingleFile(['zip'])
        const input = document.querySelector<HTMLInputElement>('input[type=file]')!
        input.dispatchEvent(new Event('cancel'))
        expect(input.isConnected).toBe(false)
        expect(await result).toBeNull()
    })

    it('normalizes dotted extensions and returns the selected file', async () => {
        const { selectFileByDom } = await import('./util')
        const result = selectFileByDom(['.JSON'])
        const input = document.querySelector<HTMLInputElement>('input[type=file]')!
        const file = new File(['{}'], 'Card.JSON')
        Object.defineProperty(input, 'files', { value: [file] })
        input.dispatchEvent(new Event('change'))
        expect(await result).toEqual([file])
        expect(input.isConnected).toBe(false)
    })
})

describe('util formatting and encoding helpers', () => {
    it('encodeMultilangString does not duplicate the default xx section', () => {
        const encoded = encodeMultilangString({ xx: 'default', ko: '안녕' })
        expect(encoded).toBe("default\n# `ko`\n안녕")
        expect(encoded).not.toContain('# `xx`')
        expect(parseMultilangString(encoded).ko).toBe('안녕')
    })

    it('parseKeyValue preserves = inside values and strips CRLF', () => {
        expect(parseKeyValue('url=https://a.test?x=1&y=2\r\ntoken=abc==')).toEqual([
            ['url', 'https://a.test?x=1&y=2'],
            ['token', 'abc=='],
        ])
    })

    it('base64url handles large buffers without overflowing the call stack', () => {
        const big = new Uint8Array(200_000)
        for (let i = 0; i < big.length; i++) big[i] = i & 0xff
        expect(base64url(big)).toBe(Buffer.from(big).toString('base64url'))
    })
})
