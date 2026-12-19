// @vitest-environment happy-dom

import { afterEach, describe, expect, test, vi } from 'vitest'
import { createRawSnippet, mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'

vi.mock('src/ts/stores.svelte', () => ({
    isTouchDevice: writable(false),
}))

const { default: ShSelect } = await import('./ShSelect.svelte')

const mounted: unknown[] = []

afterEach(async () => {
    await Promise.all(mounted.splice(0).map((inst) => unmount(inst as never)))
    document.body.replaceChildren()
})

describe('ShSelect numeric value preservation', () => {
    test('preserves numeric value type on desktop option selection before firing onchange', async () => {
        const target = document.createElement('div')
        document.body.appendChild(target)

        let observedTypeDuringOnChange: string | undefined
        let observedValueDuringOnChange: unknown
        let currentValue: string | number = 0

        const optionsSnippet = createRawSnippet(() => ({
            render: () => `
                <div>
                    <option value="0">Zero</option>
                    <option value="2">Two</option>
                </div>
            `,
        }))

        const inst = mount(ShSelect, {
            target,
            props: {
                get value() {
                    return currentValue
                },
                set value(v: string | number) {
                    currentValue = v
                },
                children: optionsSnippet,
                onchange: () => {
                    observedValueDuringOnChange = currentValue
                    observedTypeDuringOnChange = typeof currentValue
                },
            },
        })
        mounted.push(inst)
        await tick()

        const combobox = target.querySelector<HTMLElement>('[role="combobox"]')
        expect(combobox).not.toBeNull()
        combobox!.click()
        await tick()

        const optionButtons = Array.from(target.querySelectorAll<HTMLButtonElement>('[role="option"]'))
        expect(optionButtons).toHaveLength(2)
        optionButtons[1].click()
        await tick()

        expect(observedValueDuringOnChange).toBe(2)
        expect(observedTypeDuringOnChange).toBe('number')
        expect(currentValue).toBe(2)
        expect(typeof currentValue).toBe('number')
    })

    test('preserves string value type when initial value is a string', async () => {
        const target = document.createElement('div')
        document.body.appendChild(target)

        let currentValue: string | number = '0'
        const optionsSnippet = createRawSnippet(() => ({
            render: () => `
                <div>
                    <option value="0">Zero</option>
                    <option value="2">Two</option>
                </div>
            `,
        }))

        const inst = mount(ShSelect, {
            target,
            props: {
                get value() {
                    return currentValue
                },
                set value(v: string | number) {
                    currentValue = v
                },
                children: optionsSnippet,
            },
        })
        mounted.push(inst)
        await tick()

        target.querySelector<HTMLElement>('[role="combobox"]')!.click()
        await tick()
        target.querySelectorAll<HTMLButtonElement>('[role="option"]')[1].click()
        await tick()

        expect(currentValue).toBe('2')
        expect(typeof currentValue).toBe('string')
    })
})
