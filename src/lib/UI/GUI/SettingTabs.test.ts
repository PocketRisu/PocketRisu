import { expect, test } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import SettingTabs from './SettingTabs.svelte'

test('tabs follow visual order with one keyboard stop, including non-sequential IDs', async () => {
    const target = document.createElement('div')
    document.body.append(target)
    const tabs = [0, 1, 3, 2].map(value => ({ value, label: String(value) }))
    const component = mount(SettingTabs, { target, props: { tabs, selected: 1 } })
    try {
        await tick()
        const buttons = [...target.querySelectorAll('button')]
        expect(buttons.map(b => b.tabIndex)).toEqual([-1, 0, -1, -1])
        buttons[1].focus()
        for (const [key, index] of [['ArrowRight', 2], ['End', 3], ['ArrowRight', 0], ['ArrowLeft', 3], ['Home', 0]] as const) {
            document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }))
            await tick()
            expect(document.activeElement).toBe(buttons[index])
            expect(buttons[index].getAttribute('aria-selected')).toBe('true')
        }
    } finally {
        await unmount(component)
        target.remove()
    }
})
