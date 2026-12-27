import { describe, expect, it } from 'vitest'
import { getHotkeyModifierLabels, hasAnyHotkeyModifier, hotkeyModifiersMatch } from './hotkeyModifiers'

describe('platform hotkeys', () => {
    const key = { ctrl: true, shift: false, alt: false }
    const command = { ctrlKey: false, metaKey: true, altKey: false, shiftKey: false }
    const control = { ...command, ctrlKey: true, metaKey: false }

    it.each([
        { macOS: true, useLegacyMacOSCtrlHotkeys: false, primary: command, other: control, label: '⌘' },
        { macOS: true, useLegacyMacOSCtrlHotkeys: true, primary: control, other: command, label: 'Ctrl' },
        { macOS: false, useLegacyMacOSCtrlHotkeys: false, primary: control, other: command, label: 'Ctrl' },
    ])('keeps the stored Ctrl bit and renders $label for macOS=$macOS', ({ primary, other, label, ...options }) => {
        expect(getHotkeyModifierLabels(options).ctrl).toBe(label)
        expect(hasAnyHotkeyModifier(primary, options)).toBe(true)
        expect(hotkeyModifiersMatch(key, primary, options)).toBe(true)
        expect(hotkeyModifiersMatch(key, other, options)).toBe(false)
        expect(hotkeyModifiersMatch(key, { ...primary, shiftKey: true }, options)).toBe(false)
        expect(hotkeyModifiersMatch({ ...key, alt: true }, { ...primary, altKey: true }, options)).toBe(true)
    })

    it('does not fire when both primary modifiers are held on macOS', () => {
        expect(hotkeyModifiersMatch(key, { ...command, ctrlKey: true }, { macOS: true })).toBe(false)
    })
})
