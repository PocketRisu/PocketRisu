<script lang="ts">
    // Read-only long-term memory preset picker (sidebar / quick menu). Grouped
    // by folder; editing and folder management live in Settings → Long Term Memory.
    import { SettingsIcon, XIcon } from "@lucide/svelte";
    import { language } from "../../lang";
    import { DBState, selectedCharID } from 'src/ts/stores.svelte';
    import FolderPickerList from "src/lib/UI/GUI/FolderPickerList.svelte";
    import { openSettings, SettingsRoute } from "src/ts/routing";
    import { MEMORY_PRESET_DEFAULT, MEMORY_PRESET_OFF, getMemoryBinding, getMemoryPreset } from "src/ts/process/memory/memoryPresets";

    interface Props {
        close?: () => void;
        /** Receives a preset id, 'off' or 'default'. */
        onSelect?: ((value: string) => void) | null;
    }

    let { close = () => {}, onSelect = null }: Props = $props();
    const presets = $derived(DBState.db.memoryPresets ?? []);
    const defaultName = $derived(getMemoryPreset(DBState.db, DBState.db.memoryPresetId)?.name ?? language.memoryPresetOff);
    const current = $derived.by(() => {
        const char = DBState.db.characters[$selectedCharID];
        return getMemoryBinding(char, char?.chats?.[char?.chatPage]);
    });

    function select(value: string) {
        onSelect?.(value)
        close()
    }
</script>

<div class="absolute w-full h-full z-40 bg-black/50 flex justify-center items-center">
    <div class="bg-darkbg p-4 break-any rounded-md flex flex-col max-w-3xl w-96 max-h-full overflow-y-auto max-sm:w-full max-sm:h-full max-sm:max-w-none max-sm:rounded-none">
        <div class="flex items-center text-textcolor mb-3">
            <h2 class="mt-0 mb-0 font-bold">{language.longTermMemory}</h2>
            <div class="grow flex justify-end">
                <button aria-label={language.close} class="text-textcolor2 hover:text-primary rounded-md p-1 cursor-pointer" onclick={close}>
                    <XIcon size={24}/>
                </button>
            </div>
        </div>
        <button onclick={() => select(MEMORY_PRESET_DEFAULT)}
            class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 cursor-pointer hover:bg-selected/30"
            class:bg-selected={current === MEMORY_PRESET_DEFAULT}>
            <span class="w-full text-left truncate"><span class="font-medium">{language.memoryPresetInherit}</span><span class="opacity-75"> ({defaultName})</span></span>
        </button>
        <button onclick={() => select(MEMORY_PRESET_OFF)}
            class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 mb-2 cursor-pointer hover:bg-selected/30"
            class:bg-selected={current === MEMORY_PRESET_OFF}>
            <span class="w-full text-left truncate font-medium">{language.memoryPresetOff}</span>
        </button>
        <FolderPickerList
            folders={DBState.db.memoryPresetFolders ?? []}
            itemFolderIds={presets.map(p => p.folderId)}
            itemSearchTexts={presets.map(p => p.name ?? '')}
            placeholder={language.memoryPresetSearch}
        >
            {#snippet row(i)}
                {@const preset = presets[i]}
                <button onclick={() => select(preset.id)}
                    class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 pl-7 cursor-pointer hover:bg-selected/30"
                    class:bg-selected={current === preset.id}>
                    <span class="overflow-x-auto whitespace-nowrap w-full text-left">
                        <span class="font-medium">{preset.name}</span>
                        {#if preset.id === DBState.db.memoryPresetId}
                            <span class="opacity-75 text-xs"> · {language.memoryPresetDefault}</span>
                        {/if}
                    </span>
                </button>
            {/snippet}
        </FolderPickerList>
        <button class="mt-3 pt-2 shrink-0 border-t border-darkborderc flex items-center gap-2 text-sm text-textcolor2 hover:text-primary cursor-pointer"
            onclick={() => { close(); openSettings(SettingsRoute.LongTermMemory) }}>
            <SettingsIcon size={16}/><span>{language.memoryPresetManage}</span>
        </button>
    </div>
</div>

<style>
    .break-any{
        word-break: normal;
        overflow-wrap: anywhere;
    }
</style>
