<script lang="ts">
    import { language } from "src/lang";
    import { DBState } from "src/ts/stores.svelte";
    import SettingPage from "src/lib/UI/GUI/SettingPage.svelte";
    import ShToggle from "src/lib/UI/GUI/ShToggle.svelte";
    import { getHotkeyModifierLabels } from 'src/ts/hotkeyModifiers'
    const labels = $derived(getHotkeyModifierLabels({ useLegacyMacOSCtrlHotkeys: DBState.db.useLegacyMacOSCtrlHotkeys }))
</script>

<SettingPage title={language.hotkey}>
    <!-- Row per action: label left, modifier toggles + key capture right. -->
    <div class="flex flex-col [&>*:first-child]:border-t-0">
        {#each DBState.db.hotkeys as hotkey}
            {#if language.hotkeyDesc[hotkey.action]}
                <div class="flex flex-wrap items-center justify-between gap-2 py-3 border-t border-darkborderc">
                    <span class="text-sm text-textcolor min-w-0 wrap-anywhere">{language.hotkeyDesc[hotkey.action]}</span>
                    <div class="ml-auto flex flex-wrap items-center gap-1.5 min-w-0 max-w-full justify-end">
                        <ShToggle size="sm" pressed={!!hotkey.ctrl} onPressedChange={() => { hotkey.ctrl = !hotkey.ctrl; }}>{labels.ctrl}</ShToggle>
                        <ShToggle size="sm" pressed={!!hotkey.shift} onPressedChange={() => { hotkey.shift = !hotkey.shift; }}>Shift</ShToggle>
                        <ShToggle size="sm" pressed={!!hotkey.alt} onPressedChange={() => { hotkey.alt = !hotkey.alt; }}>{labels.alt}</ShToggle>
                        <input
                            readonly
                            value={hotkey.key === ' ' ? "SPACE" : hotkey.key?.toLocaleUpperCase()}
                            aria-label={`${language.hotkeyDesc[hotkey.action]} key`}
                            class="h-8 w-20 rounded-md border border-darkborderc bg-transparent text-center text-sm text-textcolor outline-none focus-visible:border-borderc focus-visible:ring-2 focus-visible:ring-borderc/50"
                            onkeydown={(e) => {
                                if (e.key === 'Tab' || e.isComposing) return;
                                if (['Meta', 'Control', 'Shift', 'Alt'].includes(e.key)) return;
                                e.stopPropagation();
                                e.preventDefault();
                                hotkey.key = e.key;
                            }}
                        >
                    </div>
                </div>
            {/if}
        {/each}
    </div>
</SettingPage>
