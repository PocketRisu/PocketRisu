<script lang="ts">
    // Read-only persona picker (sidebar / chat). Grouped by folder; editing and
    // folder management live in Settings → Persona.
    import { SettingsIcon, XIcon } from "@lucide/svelte";
    import { language } from "../../lang";
    import { DBState, selectedCharID } from 'src/ts/stores.svelte';
    import { changeUserPersona } from "src/ts/persona";
    import { getCharImage } from "src/ts/characters";
    import FolderPickerList from "src/lib/UI/GUI/FolderPickerList.svelte";
    import { openSettings, SettingsRoute } from "src/ts/routing";

    interface Props {
        close?: () => void;
        onSelect?: ((index: number) => void) | null;
    }

    let { close = () => {}, onSelect = null }: Props = $props();
    // Binding mode (opened from the sidebar binding button): a top "default"
    // row unbinds and the highlighted item is the chat's bound persona.
    const bindingMode = $derived(onSelect !== null);
    const boundIndex = $derived.by(() => {
        if (!bindingMode) return -1
        const char = DBState.db.characters[$selectedCharID]
        const id = char?.chats?.[char?.chatPage]?.bindedPersona
        return id ? DBState.db.personas.findIndex(p => p.id === id) : -1
    });
    const highlightIndex = $derived(bindingMode ? boundIndex : DBState.db.selectedPersona);

    function select(index: number) {
        if (onSelect) onSelect(index)
        else changeUserPersona(index)
        close()
    }
</script>

<div class="absolute w-full h-full z-40 bg-black/50 flex justify-center items-center">
    <div class="bg-darkbg p-4 break-any rounded-md flex flex-col max-w-3xl w-96 max-h-full overflow-y-auto max-sm:w-full max-sm:h-full max-sm:max-w-none max-sm:rounded-none">
        <div class="flex items-center text-textcolor mb-3">
            <h2 class="mt-0 mb-0 font-bold">{language.persona}</h2>
            <div class="grow flex justify-end">
                <button aria-label={language.close} class="text-textcolor2 hover:text-primary rounded-md p-1 cursor-pointer" onclick={close}>
                    <XIcon size={24}/>
                </button>
            </div>
        </div>
        {#if bindingMode}
            <button onclick={() => select(-1)}
                class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 mb-2 cursor-pointer hover:bg-selected/30"
                class:bg-selected={boundIndex < 0}>
                <span class="overflow-x-auto whitespace-nowrap w-full text-left"><span class="font-medium">{language.memoryPresetInherit}</span><span class="opacity-75"> ({DBState.db.personas[DBState.db.selectedPersona]?.name ?? 'User'})</span></span>
            </button>
        {/if}
        <FolderPickerList
            folders={DBState.db.personaFolders ?? []}
            itemFolderIds={DBState.db.personas.map(p => p.folderId)}
            itemSearchTexts={DBState.db.personas.map(p => `${p.name ?? ''}\n${p.note ?? ''}`)}
            placeholder={language.personaSearch}
        >
            {#snippet row(i)}
                {@const persona = DBState.db.personas[i]}
                <button onclick={() => select(i)}
                    class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 pl-7 cursor-pointer hover:bg-selected/30"
                    class:bg-selected={i === highlightIndex}>
                    <div class="h-7 w-7 shrink-0 overflow-hidden rounded-md bg-textcolor2">
                        {#if persona.icon}
                            {#await getCharImage(persona.icon, 'css') then im}
                                <div class="h-full w-full bg-cover bg-center" style={im}></div>
                            {/await}
                        {/if}
                    </div>
                    <span class="overflow-x-auto whitespace-nowrap w-full text-left">
                        <span class="font-medium">{persona.name}</span>
                        {#if persona.note}
                            <span class="opacity-75"> / {persona.note}</span>
                        {/if}
                    </span>
                </button>
            {/snippet}
        </FolderPickerList>
        <button class="mt-3 pt-2 shrink-0 border-t border-darkborderc flex items-center gap-2 text-sm text-textcolor2 hover:text-primary cursor-pointer"
            onclick={() => { close(); openSettings(SettingsRoute.Persona) }}>
            <SettingsIcon size={16}/><span>{language.personaManage}</span>
        </button>
    </div>
</div>

<style>
    .break-any{
        word-break: normal;
        overflow-wrap: anywhere;
    }
</style>
