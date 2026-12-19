<script lang="ts">
    // Chat module picker. Grouped by folder; folder management lives in
    // Settings → Modules. Each row has two scope buttons: chat scope and
    // character scope. Globally enabled modules show a globe instead.
    import { CircleCheckIcon, GlobeIcon, MessageSquareIcon, SettingsIcon, UserRoundIcon, Waypoints, XIcon } from "@lucide/svelte";
    import { language } from "src/lang";
    import FolderPickerList from "src/lib/UI/GUI/FolderPickerList.svelte";

    import { DBState, ReloadGUIPointer } from 'src/ts/stores.svelte';
    import { selectedCharID } from "src/ts/stores.svelte";
    import { openSettings, SettingsRoute } from "src/ts/routing";
    interface Props {
        close?: any;
        alertMode?: boolean;
    }

    let { close = (i:string) => {}, alertMode = false }: Props = $props();

    function currentChat() {
        const character = DBState.db.characters[$selectedCharID]
        return character?.chats?.[character.chatPage]
    }

    function toggleChatScope(moduleId: string) {
        const chat = currentChat()
        if (!chat) return
        chat.modules ??= []
        if (chat.modules.includes(moduleId)) chat.modules.splice(chat.modules.indexOf(moduleId), 1)
        else chat.modules.push(moduleId)
        chat.modules = chat.modules
        $ReloadGUIPointer += 1
    }

    function toggleCharacterScope(moduleId: string) {
        const character = DBState.db.characters[$selectedCharID]
        if (!character) return
        character.modules ??= []
        if (character.modules.includes(moduleId)) character.modules.splice(character.modules.indexOf(moduleId), 1)
        else character.modules.push(moduleId)
        $ReloadGUIPointer += 1
    }
</script>


<div class="absolute w-full h-full z-40 bg-black/50 flex justify-center items-center">
    <div class="bg-darkbg p-4 break-any rounded-md flex flex-col max-w-3xl w-full max-h-full overflow-y-auto max-sm:w-full max-sm:h-full max-sm:max-w-none max-sm:rounded-none">
        <div class="flex items-center text-textcolor">
            <h2 class="mt-0 mb-0 text-lg">{language.modules}</h2>
            <div class="grow flex justify-end">
                <button aria-label={language.close} class="text-textcolor2 hover:text-primary rounded-md p-1 cursor-pointer" onclick={() => {
                    close('')
                }}>
                    <XIcon size={24}/>
                </button>
            </div>
        </div>

        <span class="text-sm text-textcolor2">{language.chatModulesInfo}</span>

        <FolderPickerList
            folders={DBState.db.moduleFolders ?? []}
            itemFolderIds={DBState.db.modules.map(p => p.folderId)}
            itemSearchTexts={DBState.db.modules.map(p => `${p.name ?? ''}\n${p.description ?? ''}`)}
            empty={language.noModules}
        >
            {#snippet row(i)}
                {@const rmodule = DBState.db.modules[i]}
                {@const isGlobal = DBState.db.enabledModules.includes(rmodule.id)}
                {@const inChat = currentChat()?.modules?.includes(rmodule.id) ?? false}
                {@const inCharacter = DBState.db.characters[$selectedCharID]?.modules?.includes(rmodule.id) ?? false}
                <!-- Chat and character scope are separate buttons: the old
                     right-click / long-press toggle is not reachable on iOS
                     (Safari fires no contextmenu on long press). -->
                <div class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 pl-7">
                    {#if rmodule.mcp}
                        <Waypoints size={18} class="shrink-0 text-textcolor2" />
                    {/if}
                    <span class="min-w-0 grow truncate {!alertMode && isGlobal ? 'text-textcolor2' : ''}">{rmodule.name}</span>
                    {#if alertMode}
                        <button class="text-textcolor2 cursor-pointer hover:text-success transition-colors shrink-0" onclick={(e) => {
                            e.stopPropagation()
                            close(rmodule.id)
                        }}>
                            <CircleCheckIcon size={18}/>
                        </button>
                    {:else if isGlobal}
                        <!-- Globally enabled: always on, managed in Settings > Modules.
                             Shown explicitly so the row does not read as "off". -->
                        <span class="shrink-0 p-1 rounded-sm text-emerald-500 bg-emerald-500/15" title={language.moduleScopeGlobal} aria-label={language.moduleScopeGlobal}>
                            <GlobeIcon size={18}/>
                        </span>
                    {:else}
                        <button class="shrink-0 cursor-pointer p-1 rounded-sm {inChat ? 'text-blue-500 bg-blue-500/15' : 'text-textcolor2 hover:text-blue-400'}"
                            title={language.moduleScopeChat} aria-label={language.moduleScopeChat} aria-pressed={inChat}
                            onclick={(e) => { e.stopPropagation(); toggleChatScope(rmodule.id) }}>
                            <MessageSquareIcon size={18}/>
                        </button>
                        <button class="shrink-0 cursor-pointer p-1 rounded-sm {inCharacter ? 'text-violet-500 bg-violet-500/15' : 'text-textcolor2 hover:text-violet-400'}"
                            title={language.moduleScopeCharacter} aria-label={language.moduleScopeCharacter} aria-pressed={inCharacter}
                            onclick={(e) => { e.stopPropagation(); toggleCharacterScope(rmodule.id) }}>
                            <UserRoundIcon size={18}/>
                        </button>
                    {/if}
                </div>
            {/snippet}
        </FolderPickerList>
        <button class="mt-3 pt-2 shrink-0 w-full border-t border-darkborderc flex items-center gap-2 text-sm text-textcolor2 hover:text-primary cursor-pointer"
            onclick={() => { openSettings(SettingsRoute.Module); close('') }}>
            <SettingsIcon size={16}/><span>{language.moduleManage}</span>
        </button>
    </div>
</div>

<style>
    .break-any{
        word-break: normal;
        overflow-wrap: anywhere;
    }
</style>
