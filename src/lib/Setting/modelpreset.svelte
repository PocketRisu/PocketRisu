<script lang="ts">
    // Read-only model preset picker (chat/character model binding). Grouped by
    // folder; editing and folder management live in Settings → Model Presets.
    import { SettingsIcon, XIcon } from "@lucide/svelte";
    import { language } from "../../lang";
    import { DBState, modelPresetSelectCallback } from 'src/ts/stores.svelte';
    import { get } from 'svelte/store';
    import { openSettings, SettingsRoute } from 'src/ts/routing';
    import FolderPickerList from "src/lib/UI/GUI/FolderPickerList.svelte";

    interface Props {
        close?: () => void;
    }

    let { close = () => {} }: Props = $props();

    // Clear any pending model-preset-select callback when the modal unmounts
    // so a stale callback can't fire on a later open.
    $effect(() => {
        return () => {
            modelPresetSelectCallback.set(null);
        };
    });


    function select(index: number) {
        const cb = get(modelPresetSelectCallback)
        if (cb) {
            modelPresetSelectCallback.set(null)
            cb(DBState.db.modelPresets[index].id)
            close()
        }
        // No callback = chat-binding flow never opened the modal; there is no
        // "active" model preset concept, so plain selection is a no-op.
    }
</script>

<div class="absolute w-full h-full z-40 bg-black/50 flex justify-center items-center">
    <div class="bg-darkbg p-4 break-any rounded-md flex flex-col max-w-3xl w-124 max-h-full overflow-y-auto max-sm:w-full max-sm:h-full max-sm:max-w-none max-sm:rounded-none">
        <div class="flex items-center text-textcolor mb-3">
            <h2 class="mt-0 mb-0">{language.modelPresets}</h2>
            <div class="grow flex justify-end">
                <button aria-label={language.close} class="text-textcolor2 hover:text-primary rounded-md p-1 cursor-pointer" onclick={close}>
                    <XIcon size={24}/>
                </button>
            </div>
        </div>
        <FolderPickerList
            folders={DBState.db.modelPresetFolders ?? []}
            itemFolderIds={DBState.db.modelPresets.map(p => p.folderId)}
            itemSearchTexts={DBState.db.modelPresets.map(p => `${p.name ?? ''}\n${p.profileSnapshot?.profileId ?? ''}`)}
            empty={language.modelPresetEmpty}
        >
            {#snippet row(i)}
                {@const preset = DBState.db.modelPresets[i]}
                <button onclick={() => select(i)}
                    class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 pl-7 cursor-pointer hover:bg-selected/30 text-left">
                    <span class="min-w-0 grow truncate">{preset.name}</span>
                    {#if preset.profileSnapshot?.profileId}
                        <span class="text-textcolor2 text-xs shrink-0 opacity-70">{preset.profileSnapshot.profileId}</span>
                    {/if}
                </button>
            {/snippet}
        </FolderPickerList>
        <button class="mt-3 pt-2 shrink-0 border-t border-darkborderc flex items-center gap-2 text-sm text-textcolor2 hover:text-primary cursor-pointer"
            onclick={() => { close(); openSettings(SettingsRoute.ModelPreset) }}>
            <SettingsIcon size={16}/><span>{language.presetManage}</span>
        </button>
    </div>
</div>

<style>
    .break-any{
        word-break: normal;
        overflow-wrap: anywhere;
    }
</style>
