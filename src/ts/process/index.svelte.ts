import { get } from "svelte/store";
import { type character, type MessageGenerationInfo, type Chat, type MessagePresetInfo, changeToPreset, type Message, normalizeChat, type StreamingDisplayOptimizationMode } from "../storage/database.svelte";
import { DBState } from '../stores.svelte';
import { CharEmotion, selectedCharID } from "../stores.svelte";
import { ChatTokenizer, tokenize, tokenizeNum } from "../tokenizer";
import { language } from "../../lang";
import { alertError, notifyError } from "../alert";
import { parseChatML } from "../parser/chatML";
import { loadLoreBookV3Prompt } from "./lorebook.svelte";
import { findCharacterbyId, getAuthorNoteDefaultText, getPersonaPrompt, getUserName, isLastCharPunctuation, trimUntilPunctuation, parseToggleSyntax, prebuiltAssetCommand } from "../util";
import { requestChatData } from "./request/request";
import { stableDiff } from "./stableDiff";
import { processScript, processScriptFull, risuChatParser } from "./scripts";
import { exampleMessage } from "./exampleMessages";
import { sayTTS } from "./tts";
import { v4 } from "uuid";
import { runTrigger } from "./triggers";
import { HypaProcesser } from "./memory/hypamemory";
import { additionalInformations } from "./embedding/addinfo";
import { getInlayAsset } from "./files/inlays";
import { getGenerationModelString } from "./models/modelString";
import { runInlayScreen } from "./inlayScreen";
import { runImageEmbedding } from "./transformers";
import { runLuaEditTrigger } from "./scriptings";
import { getModelInfo, LLMFlags } from "../model/modellist";
import { resolveChatModelBinding, resolveClassicModelId, resolvePresetMaxOutputTokens, presetSupportsVision } from "./request/modelPresetBinding";
import { hypaMemoryV3 } from "./memory/hypav3";
import { getActiveHypaV3Preset } from "./memory/memoryPresets"
import { resolveModelPresetContextBudget } from "./request/contextBudget"
import { getModuleAssets, getModuleLorebooks, getModules, getModuleToggles, getModuleTriggers } from "./modules";
import { hydrateAssetListsForCbs, serializeForCbsScan } from "../parser/assetListHydration";
import { forageStorage, readImage, resolvePrioritizedAssetManifestNames } from "../globalApi.svelte";
import { getSendTarget, saveSendTargetIfHidden, type SendTarget } from "./sendTarget";
import { createSendContext, resolveSendTarget, snapshotPresetForChat, withSendContext, type ActiveSendContext } from "./sendContext";
import { pluginV2 } from "../plugins/plugins.svelte";
import { abortGeneration, chatGenKey, chatProcessStage, endGeneration, generationStates, isCharacterGenerating, isChatGenerating, onDatabaseRebased, registerAbort, setGenerationStage, startGeneration } from "./generationState";
import { claimPendingSend, clearPendingSend, registerPendingSend } from "./request/pendingSends";
import { writeContinuedMessage } from "./continueMessage";

export interface OpenAIChat{
    role: 'system'|'user'|'assistant'|'function'
    content: string
    memo?:string
    name?:string
    removable?:boolean
    attr?:string[]
    multimodals?: MultiModal[]
    thoughts?: string[]
    cachePoint?: boolean
}

function findMessageIndexByChatId(chat: Chat, chatId?: string){
    if(!chatId){
        return -1
    }

    return chat.message.findIndex((message) => message.chatId === chatId)
}

async function runChatOutputListeners(char: any, chat: any, characterIndex: number, chatIndex: number, messageIndex: number){
    if(pluginV2.chatOutput.size === 0){
        return
    }

    const charSnapshot = $state.snapshot(char)
    const chatSnapshot = $state.snapshot(chat)
    for(const listener of pluginV2.chatOutput){
        try {
            await listener({
                char: charSnapshot,
                chat: chatSnapshot,
                characterIndex,
                chatIndex,
                messageIndex,
            })
        }
        catch(e) {
            console.error(e)
        }
    }
}

export interface MultiModal{
    type:'image'|'video'|'audio'|'signature'
    base64:string,
    height?:number,
    width?:number
}

export interface requestTokenPart{
    name:string
    tokens:number
}

export { doingChat, chatProcessStage } from "./generationState"

// 403 (not loopback) and 503 (not a Termux environment) cannot change within
// a session, so remember the verdict instead of probing on every response.
let termuxNotifyUnavailable = false

export let requestTokenParts:{[key:string]:requestTokenPart[]} = {}
export let previewFormated:OpenAIChat[] = []
export let previewBody:string = ''

// Text that sendChat feeds to the synchronous parser, serialized so one scan
// covers all of it.
function promptCbsSources(char:character, chat:Chat, sendContext?: ActiveSendContext):string[] {
    const db = DBState.db
    const preset = sendContext?.presetSnapshot
    return [serializeForCbsScan([
        preset?.mainPrompt ?? db.mainPrompt,
        preset?.jailbreak ?? db.jailbreak,
        preset?.globalNote ?? db.globalNote,
        preset?.descriptionPrefix ?? db.descriptionPrefix,
        preset?.additionalPrompt ?? db.additionalPrompt,
        preset?.promptTemplate ?? db.promptTemplate,
        char.systemPrompt, char.replaceGlobalNote, char.desc, char.personality, char.scenario,
        char.firstMessage, char.alternateGreetings, char.exampleMessage, char.additionalText, char.depth_prompt,
        char.globalLore, char.triggerscript, chat?.note, chat?.localLore, chat?.message,
        // Injected into the prompt when the character opts in (see the
        // customimageinstruction handling below); it carries {{chardisplayasset}}.
        char.prebuiltAssetCommand ? prebuiltAssetCommand : '',
        withSendContext(sendContext, () => getPersonaPrompt()),
        withSendContext(sendContext, () => getModuleLorebooks()),
        withSendContext(sendContext, () => getModuleTriggers()),
    ])]
}

export async function sendChat(chatProcessIndex = -1, arg:Parameters<typeof runSendChat>[1] = {}):Promise<boolean> {
    const target = arg.target ? { ...arg.target } : getSendTarget()
    try {
        return await runSendChat(chatProcessIndex, { ...arg, target })
    }
    finally {
        if (!arg.preview && !arg.previewPrompt) saveSendTargetIfHidden(target)
    }
}

async function runSendChat(chatProcessIndex = -1,arg:{
    chatAdditonalTokens?:number,
    signal?:AbortSignal,
    continue?:boolean,
    usedContinueTokens?:number,
    preview?:boolean
    previewPrompt?:boolean
    responseStartedAt?:number
    target?:SendTarget
    sendContext?:ActiveSendContext
    resume?:{ generationId: string | null }
} = {}):Promise<boolean> {

    // Callers without a signal (multisend, commands, dev tools) get an
    // internal controller that is registered with the generation entry below,
    // so abortGeneration() reaches every send, not only UI-initiated ones.
    const internalAbort = arg.signal ? null : new AbortController()
    const abortSignal = arg.signal ?? internalAbort.signal
    const responseStartedAt = arg.responseStartedAt ?? performance.now()
    
    // NOTE: `throwError()` can be called before these are populated (e.g. HypaV3 early validation errors).
    // Keep them declared up-front to avoid TDZ ReferenceErrors in production builds.
    let selectedChar = -1
    let selectedChat = -1
    let currentChar:character
    let generationInfo:MessageGenerationInfo|undefined = undefined
    let sendCtx: ActiveSendContext | undefined = arg.sendContext

    const stageTimings = {
        stage1Start: 0,
        stage2Start: 0,
        stage3Start: 0,
        stage4Start: 0,
        stage1Duration: 0,
        stage2Duration: 0,
        stage3Duration: 0,
        stage4Duration: 0
    }

    let isAborted = false
    let findCharCache:{[key:string]:character} = {}
    function findCharacterbyIdwithCache(id:string){
        const d = findCharCache[id]
        if(!!d){
            return d
        }
        else{
            const r = findCharacterbyId(id)
            findCharCache[id] = r
            return r
        }
    }


    function runCurrentChatFunction(chat:Chat){
        chat.message = chat.message.map((v) => {
            v.data = withSendContext(sendCtx, () => risuChatParser(v.data, {chara: currentChar, runVar: true}))
            return v
        })
        return chat
    }

    function reformatContent(data:string){
        if(chatProcessIndex === -1){
            return data.trim()
        }
        return data.trim()
    }

    function getTarget(){
        const resolved = sendCtx ? resolveSendTarget(sendCtx) : null
        if(resolved){
            selectedChar = resolved.charIndex
            selectedChat = resolved.chatIndex
            currentChar = resolved.char
        }
        return resolved
    }

    function throwError(error:string){
        if(!DBState?.db?.inlayErrorResponse){
            alertError(error)
            return
        }

        try{
            const db = DBState.db

            const resolvedTarget = getTarget()
            // Prefer id-resolved target, then already-resolved selection, then live stores.
            const sc = resolvedTarget ? resolvedTarget.charIndex : (selectedChar >= 0 ? selectedChar : get(selectedCharID))
            const charRoom = resolvedTarget?.char ?? db.characters?.[sc]
            if(!charRoom){
                alertError(error)
                return
            }
            const st = resolvedTarget ? resolvedTarget.chatIndex : (selectedChat >= 0 ? selectedChat : charRoom.chatPage)
            const chatRoom = resolvedTarget?.chat ?? charRoom.chats?.[st]
            if(!chatRoom || !Array.isArray(chatRoom.message)){
                alertError(error)
                return
            }

            const messages = chatRoom.message
            const last = messages[messages.length - 1]
            const suffix = `\n\`\`\`risuerror\n${error}\n\`\`\``

            if(last?.role === 'char'){
                last.data += suffix
                return
            }

            const m:Message = {
                role: 'char',
                data: `\`\`\`risuerror\n${error}\n\`\`\``,
                time: Date.now(),
            }
            if(currentChar?.chaId){
                m.saying = currentChar.chaId
            }
            if(generationInfo){
                m.generationInfo = generationInfo
            }
            messages.push(m)
            return
        }
        catch(e){
            console.error(e)
            alertError(error)
            return
        }
    }

    // Concurrency guard, per chat AND per character: block a new send when THIS
    // chat or ANY chat of this character is already generating. Other characters
    // run independently. Keyed by real chat id; see generationState.ts.
    const sendTarget = arg.target ? { ...arg.target } : getSendTarget()
    const resolvedGuardTarget = sendTarget.chaId ? resolveSendTarget(sendTarget) : null
    if (sendTarget.chaId && !resolvedGuardTarget) return false
    const guardChar = resolvedGuardTarget?.char ?? DBState.db.characters[get(selectedCharID)]
    const guardChat = resolvedGuardTarget?.chat ?? guardChar?.chats?.[guardChar?.chatPage]
    const guardChaId = sendTarget.chaId ?? guardChar?.chaId
    const realChatId = sendTarget.chatId ?? guardChat?.id
    const genKey = chatGenKey(realChatId)
    const resumeTail = arg.resume ? guardChat?.message?.at(-1) : undefined
    const resumeTailId = resumeTail?.chatId
    const resumeTailData = resumeTail?.data
    if (arg.resume && (!sendTarget.chaId || !realChatId || guardChat?._placeholder || resumeTail?.role !== 'user')) return false

    if(isChatGenerating(genKey) || (!arg.preview && !arg.previewPrompt && guardChaId && isCharacterGenerating(guardChaId))){
        return false
    }
    const generationId = v4()
    const ownsGeneration = () => get(generationStates).get(genKey)?.generationId === generationId
    let pendingCleared = false
    let pendingRegistered = false
    const clearOwnPendingSend = () => {
        const owner = get(generationStates).get(genKey)
        if (pendingRegistered && !pendingCleared && realChatId && (!owner || owner.generationId === generationId)) {
            pendingCleared = true
            clearPendingSend(realChatId, generationId)
        }
    }
    if (internalAbort) registerAbort(genKey, internalAbort)
    startGeneration(genKey, generationId, { chaId: guardChaId })
    try {
    setGenerationStage(genKey, 0)
    if (arg.resume) {
        if (!realChatId || abortSignal.aborted) return false
        const claimed = await claimPendingSend(realChatId, arg.resume.generationId)
        const target = resolveSendTarget(sendTarget)
        const last = target?.chat?.message?.at(-1)
        if (!claimed || abortSignal.aborted || !ownsGeneration() || !target || target.chat._placeholder
            || last?.role !== 'user' || last.data !== resumeTailData
            || (resumeTailId ? last.chatId !== resumeTailId : last !== resumeTail)) return false
    }
    // Resumable-send tombstone (pendingSends.ts): registered BEFORE the
    // pipeline so a tab death anywhere in it (translate → memory → request)
    // leaves the marker; cleared on every conclude path. Previews never
    // register (they end without a message, which would read as resumable).
    // No-op unless the server-side requests toggle is on.
    if (realChatId && !arg.preview && !arg.previewPrompt) {
        registerPendingSend(realChatId, generationId)
        pendingRegistered = true
    }
    // Module-scoped result of the last preview: cleared up front so a failed
    // preview cannot hand the previous prompt to the caller as if it were new.
    if (arg.previewPrompt) {
        previewBody = ''
    }

    if(chatProcessIndex === -1 && DBState.db.presetChain){
        const names = DBState.db.presetChain.split(',').map((v) => v.trim())
        const randomSelect = Math.floor(Math.random() * names.length)
        const ele = names[randomSelect]

        const findId = DBState.db.botPresets.findIndex((v) => {
            return v.name === ele
        })

        if(findId === -1){
            notifyError(`Cannot find preset: ${ele}`, { source: 'preset' })
        }
        else{
            changeToPreset(findId, true)
        }
    }

    DBState.db.statics.messages += 1
    const preTarget = sendChaFallback(sendTarget)
    function sendChaFallback(t: SendTarget) {
        const res = t.chaId ? resolveSendTarget(t) : null
        if (res) return res
        const sc = get(selectedCharID)
        const c = DBState.db.characters[sc]
        const st = c?.chatPage ?? -1
        const ch = c?.chats?.[st]
        return c && ch ? { char: c, chat: ch, charIndex: sc, chatIndex: st } : null
    }
    if (!preTarget) {
        clearOwnPendingSend()
        return false
    }
    selectedChar = preTarget.charIndex
    selectedChat = preTarget.chatIndex
    currentChar = preTarget.char
    const nowChatroom = preTarget.char
    nowChatroom.lastInteraction = Date.now()
    sendCtx = arg.sendContext
        ? { ...arg.sendContext, generationId }
        : createSendContext(preTarget.char, preTarget.chat, DBState.db, generationId)
    const preset = sendCtx.presetSnapshot ?? snapshotPresetForChat(preTarget.chat, DBState.db)
    // Re-resolve indices by id on database rebase (e.g. cross-device sync or conflict).
    {
        const sendChaId = nowChatroom.chaId
        const sendChatId = preTarget.chat?.id
        onDatabaseRebased(genKey, () => {
            const resolved = resolveSendTarget({ chaId: sendChaId, chatId: sendChatId })
            if (!resolved) {
                // Deactivated on another device mid-generation. The rebase
                // aborts such generations and waits for them to end BEFORE
                // swapping the database (globalApi), so this branch is only
                // reached if that wait timed out; abort again as a last
                // resort and leave the indices (the old target object is
                // gone either way).
                abortGeneration(genKey)
                return
            }
            selectedChar = resolved.charIndex
            selectedChat = resolved.chatIndex
            currentChar = resolved.char
        })
    }
    // Block send if chat is still a placeholder (hydration not complete)
    if (preTarget.chat?._placeholder) {
        alertError('Chat is still loading. Please wait a moment.')
        endGeneration(genKey, { generationId })
        clearOwnPendingSend()
        return false
    }
    preTarget.chat.message = preTarget.chat.message.map((v) => {
        v.chatId = v.chatId ?? v4()
        return v
    })
    
    let promptInfo: MessagePresetInfo = {}
    let initialPresetNameForPromptInfo = null
    let initialPromptTogglesForPromptInfo: {
        key: string,
        value: string,
    }[] = []
    if(preset.promptInfoInsideChat){
        initialPresetNameForPromptInfo = preset.presetName
        initialPromptTogglesForPromptInfo = parseToggleSyntax(preset.customPromptTemplateToggle + withSendContext(sendCtx, () => getModuleToggles()))
            .flatMap(toggle => {
                const raw = sendCtx?.toggleSnapshot?.[`toggle_${toggle.key}`] ?? DBState.db.globalChatVariables[`toggle_${toggle.key}`]
                if (toggle.type === 'select' || toggle.type === 'text') {
                    return [{ key: toggle.value, value: toggle.options[raw] }];
                }
                if (raw === '1') {
                    return [{ key: toggle.value, value: 'ON' }];
                }
                return [];
            })

        promptInfo = {
            promptName: initialPresetNameForPromptInfo,
            promptToggles: initialPromptTogglesForPromptInfo,
        }
    }

    // The classic model the main request goes to (a slot-pinned legacy model
    // included); the preset/global aiModel when the main slot is a ModelPreset.
    const mainModel = resolveClassicModelId(preTarget.chat, 'model') ?? preset.aiModel ?? DBState.db.aiModel
    currentChar = nowChatroom

    // Everything below runs the synchronous parser (messages, prompt, lorebook,
    // triggers). Asset-list CBS in any of those sources needs its manifests
    // loaded first — same rule as the display path (#82).
    await hydrateAssetListsForCbs(currentChar, promptCbsSources(currentChar, preTarget.chat, sendCtx))

    const targetAfterHydrate = getTarget()
    if(!targetAfterHydrate || abortSignal.aborted || !ownsGeneration()){
        clearOwnPendingSend()
        return false
    }
    let currentChat = runCurrentChatFunction(targetAfterHydrate.chat)
    DBState.db.characters[selectedChar].chats[selectedChat] = currentChat
    let maxContextTokens = preset.maxContext
    // Output-token reservation for the context budget. Defaults to the preset/global
    // maxResponse, overridden below when this chat is bound to a ModelPreset.
    let maxResponseTokens = preset.maxResponse
    let presetVisionCapable = false
    // Where maxContextTokens came from, for the token-limit errors below:
    // users cannot otherwise tell a registry context-window cap from their
    // own settings.
    let maxContextSource = 'global max context setting'
    // When this chat is bound to a ModelPreset, use the preset's own input
    // budget (preset.maxContext, default 65000) instead of the global
    // db.maxContext — clamped to the model's context window when known.
    // Without this, a small global maxContext blocks large-context presets.
    const mainBinding = resolveChatModelBinding(currentChat, 'model')
    if (mainBinding.kind === 'modelPreset') {
        const contextBudget = resolveModelPresetContextBudget(
            mainBinding.preset,
            mainBinding.preset.profileSnapshot.limits?.contextWindowTokens,
        )
        maxContextTokens = contextBudget.maxContextTokens
        maxContextSource = contextBudget.source
        // Reserve output tokens from the preset's own max-output setting
        // rather than db.maxResponse — the legacy global value can be a
        // stray figure (e.g. 65535 carried over from an imported prompt
        // preset) that would eat the whole context window and make even the
        // first message fail with a false "too much token" error.
        const presetOut = resolvePresetMaxOutputTokens(mainBinding.preset)
        if (presetOut !== undefined) maxResponseTokens = presetOut
        presetVisionCapable = presetSupportsVision(mainBinding.preset)
    }
    const tokenizer = mainBinding.kind === 'modelPreset'
        ? ChatTokenizer.forPreset(mainBinding.preset, arg.chatAdditonalTokens, presetVisionCapable)
        : new ChatTokenizer(arg.chatAdditonalTokens ?? (mainModel.startsWith('gpt') ? 5 : 3),
            mainModel.startsWith('gpt') ? 'noName' : 'name', mainModel)

    setGenerationStage(genKey, 1)
    stageTimings.stage1Start = Date.now()
    let unformated = {
        'main':([] as OpenAIChat[]),
        'jailbreak':([] as OpenAIChat[]),
        'chats':([] as OpenAIChat[]),
        'lorebook':([] as OpenAIChat[]),
        'globalNote':([] as OpenAIChat[]),
        'authorNote':([] as OpenAIChat[]),
        'lastChat':([] as OpenAIChat[]),
        'description':([] as OpenAIChat[]),
        'postEverything':([] as OpenAIChat[]),
        'personaPrompt':([] as OpenAIChat[])
    }

    let promptTemplate = safeStructuredClone(preset.promptTemplate)
    const usingPromptTemplate = !!promptTemplate
    if(promptTemplate){
        let hasPostEverything = false
        for(const card of promptTemplate){
            if(card.type === 'postEverything'){
                hasPostEverything = true
                break
            }
        }

        if(!hasPostEverything){
            promptTemplate.push({
                type: 'postEverything'
            })
        }
    }
    if(currentChar.utilityBot && (!(usingPromptTemplate && preset.promptSettings.utilOverride))){
        promptTemplate = [
            {
              "type": "plain",
              "text": "",
              "role": "system",
              "type2": "main"
            },
            {
              "type": "description",
            },
            {
              "type": "lorebook",
            },
            {
              "type": "chat",
              "rangeStart": 0,
              "rangeEnd": "end"
            },
            {
              "type": "plain",
              "text": "",
              "role": "system",
              "type2": "globalNote"
            },
            {
                'type': "postEverything"
            }
        ]
    }

    if((!currentChar.utilityBot) && (!promptTemplate)){
        const mainp = currentChar.systemPrompt?.replaceAll('{{original}}', preset.mainPrompt) || preset.mainPrompt


        function formatPrompt(data:string){
            if(!data.startsWith('@@')){
                data = "@@system\n" + data
            }
            const parts = data.split(/@@@?(user|assistant|system)\n/);
  
            // Initialize empty array for the chat objects
            const chatObjects: OpenAIChat[] = [];
            
            // Loop through the parts array two elements at a time
            for (let i = 1; i < parts.length; i += 2) {
              const role = parts[i] as 'user' | 'assistant' | 'system';
              const content = parts[i + 1]?.trim() || '';
              chatObjects.push({ role, content });
            }

            return chatObjects;
        }

        unformated.main.push(...withSendContext(sendCtx, () => formatPrompt(risuChatParser(mainp + ((preset.additionalPrompt === '' || (!preset.promptPreprocess)) ? '' : `\n${preset.additionalPrompt}`), {chara: currentChar}))))
    
        if(preset.jailbreakToggle){
            unformated.jailbreak.push(...withSendContext(sendCtx, () => formatPrompt(risuChatParser(preset.jailbreak, {chara: currentChar}))))
        }
    
        unformated.globalNote.push(...withSendContext(sendCtx, () => formatPrompt(risuChatParser(currentChar.replaceGlobalNote?.replaceAll('{{original}}', preset.globalNote) || preset.globalNote, {chara:currentChar}))))
    }

    let baseDescriptionPrompt:OpenAIChat|null = null
    let beforeDescriptionPrompts:OpenAIChat[] = []
    let afterDescriptionPrompts:OpenAIChat[] = []

    if(currentChat.note){
        unformated.authorNote.push({
            role: 'system',
            content: withSendContext(sendCtx, () => risuChatParser(currentChat.note, {chara: currentChar}))
        })
    }
    else{
        const defaultNote = withSendContext(sendCtx, () => getAuthorNoteDefaultText())
        if(defaultNote !== ''){
            unformated.authorNote.push({
                role: 'system',
                content: withSendContext(sendCtx, () => risuChatParser(defaultNote, {chara: currentChar}))
            })
        }
    }

    if(preset.chainOfThought && (!(usingPromptTemplate && preset.promptSettings.customChainOfThought))){
        unformated.postEverything.push({
            role: 'system',
            content: `<instruction> - before respond everything, Think step by step as a ai assistant how would you respond inside <Thoughts> xml tag. this must be less than 5 paragraphs.</instruction>`
        })
    }

    {
        let description = withSendContext(sendCtx, () => risuChatParser((preset.promptPreprocess ? preset.descriptionPrefix: '') + currentChar.desc, {chara: currentChar}))

        const additionalInfo = await additionalInformations(currentChar, currentChat)

        if(additionalInfo){
            description += '\n\n' + withSendContext(sendCtx, () => risuChatParser(additionalInfo, {chara:currentChar}))
        }

        if(currentChar.personality){
            description += withSendContext(sendCtx, () => risuChatParser("\n\nDescription of {{char}}: " + currentChar.personality, {chara: currentChar}))
        }

        if(currentChar.scenario){
            description += withSendContext(sendCtx, () => risuChatParser("\n\nCircumstances and context of the dialogue: " + currentChar.scenario, {chara: currentChar}))
        }

        baseDescriptionPrompt = {
            role: 'system',
            content: description
        }
        unformated.description.push(baseDescriptionPrompt)

    }

    const lorepmt = await loadLoreBookV3Prompt(sendCtx)

    const positionRegex = /{{position::(.+?)}}/g
    const replaceposition = (text:string):{text:string, replaced:boolean} => {
        let replaced = false
        const result = text.replace(positionRegex, (match, p1) => {
            replaced = true
            const posMatch = 'pt_' + p1
            const matchingPrompts: string[] = []
            for (const v of lorepmt.actives) {
                if (v.pos === posMatch) {
                    matchingPrompts.push(v.prompt)
                }
            }
            return matchingPrompts.join('\n')
        })
        return {text: result, replaced}
    }

    // maxDepth controls how many levels of nesting are resolved. Currently set to 5, adjust if needed.
    const resolvePosition = (text:string, maxDepth:number = 5) => {
        let result = text
        for(let i=0; i<maxDepth;i++) {
            const r = replaceposition(result)
            result = r.text
            if(!r.replaced) break
        }
        result = result.replace(positionRegex, '')
        return result
    }

    const normalActives = lorepmt.actives.filter(v => {
        return v.pos === '' && v.inject === null
    })
    console.log(normalActives)

    for(const lorebook of normalActives){
        unformated.lorebook.push({
            role: lorebook.role,
            content: withSendContext(sendCtx, () => risuChatParser(resolvePosition(lorebook.prompt), {chara: currentChar}))
        })
    }

    const descActives = lorepmt.actives.filter(v => {
        return v.pos === 'after_desc' || v.pos === 'before_desc' || v.pos === 'personality' || v.pos === 'scenario'
    })

    for(const lorebook of descActives){
        const c = {
            role: lorebook.role,
            content: withSendContext(sendCtx, () => risuChatParser(resolvePosition(lorebook.prompt), {chara: currentChar}))
        }
        if(lorebook.pos === 'before_desc'){
            beforeDescriptionPrompts.unshift(c)
            unformated.description.unshift(c)
        }
        else{
            afterDescriptionPrompts.push(c)
            unformated.description.push(c)
        }
    }

    const personaPromptText = withSendContext(sendCtx, () => getPersonaPrompt())
    if(personaPromptText){
        unformated.personaPrompt.push({
            role: 'system',
            content: withSendContext(sendCtx, () => risuChatParser(personaPromptText, {chara: currentChar}))
        })
    }
    
    if(currentChar.inlayViewScreen){
        if(currentChar.viewScreen === 'emotion'){
            unformated.postEverything.push({
                role: 'system',
                content: currentChar.newGenData.emotionInstructions.replaceAll('{{slot}}', currentChar.emotionImages.map((v) => v[0]).join(', '))
            })
        }
        if(currentChar.viewScreen === 'imggen'){
            unformated.postEverything.push({
                role: 'system',
                content: currentChar.newGenData.instructions
            })
        }
    }

    const postEverythingLorebooks = lorepmt.actives.filter(v => {
        return v.pos === 'depth' && v.depth === 0 && v.role !== 'assistant'
    })
    for(const lorebook of postEverythingLorebooks){
        unformated.postEverything.push({
            role: lorebook.role,
            content: withSendContext(sendCtx, () => risuChatParser(resolvePosition(lorebook.prompt), {chara: currentChar}))
        })
    }

    //Since assistant needs to be prefill, we need to add assistant lorebooks after user/system lorebooks
    const postEverythingAssistantLorebooks = lorepmt.actives.filter(v => {
        return v.pos === 'depth' && v.depth === 0 && v.role === 'assistant'
    })

    const injectionLorebooks = lorepmt.actives.filter(v => {
        return v.inject && !v.inject.lore
    })

    const injectionLorePosSet = new Set<string>()
    for(const lorebook of injectionLorebooks){
        injectionLorePosSet.add(lorebook.inject.location)
    }
    
    for(const lorebook of postEverythingAssistantLorebooks){
        unformated.postEverything.push({
            role: lorebook.role,
            content: withSendContext(sendCtx, () => risuChatParser(resolvePosition(lorebook.prompt), {chara: currentChar}))
        })
    }

    //await tokenize currernt
    let currentTokens = maxResponseTokens
    let supaMemoryCardUsed = false
    
    //for unexpected error
    currentTokens += 50
    
    const positionParser = (text:string, loc:string) => {
        console.log(injectionLorePosSet)
        if(injectionLorePosSet.has(loc)){
            const matchings = injectionLorebooks.filter(v => {
                return v.inject.location === loc
            })
            for(const lore of matchings){
                switch(lore.inject.operation){
                    case 'append':{
                        text += ' ' + lore.prompt
                        break
                    }
                    case 'prepend':{
                        text = lore.prompt + ' ' + text
                        break
                    }
                    case 'replace':{
                        text = text.replace(lore.inject.param, lore.prompt)
                        break
                    }
                }
            }
        }

        return resolvePosition(text)
    }

    let hasCachePoint = false
    const convertPromptRole = {
        "system": "system",
        "user": "user",
        "bot": "assistant",
    } as const

    function applyPromptBlockRole(chats:OpenAIChat[], role?: 'user'|'bot'|'system'){
        console.log("Applying ", chats, role)
        if(!role){
            return
        }
        for(const chat of chats){
            chat.role = convertPromptRole[role]
        }
    }

    function getDescriptionPrompts(role?: 'user'|'bot'|'system'){
        const pmt = [
            ...safeStructuredClone(beforeDescriptionPrompts),
            ...(baseDescriptionPrompt ? [safeStructuredClone(baseDescriptionPrompt)] : []),
            ...safeStructuredClone(afterDescriptionPrompts)
        ]
        if(baseDescriptionPrompt){
            applyPromptBlockRole([pmt[beforeDescriptionPrompts.length]], role)
        }
        return pmt
    }

    if(promptTemplate){
        const template = promptTemplate

        async function tokenizeChatArray(chats:OpenAIChat[]){
            for(const chat of chats){
                const tokens = await tokenizer.tokenizeChat(chat)
                currentTokens += tokens
            }
        }

        for(const card of template){
            switch(card.type){
                case 'persona':{
                    let pmt = safeStructuredClone(unformated.personaPrompt)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(positionParser(card.innerFormat,card.type), {chara: currentChar})).replace('{{slot}}', pmt[i].content)
                        }
                    }

                    await tokenizeChatArray(pmt)
                    break
                }
                case 'description':{
                    let pmt = getDescriptionPrompts(card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(positionParser(card.innerFormat,card.type), {chara: currentChar})).replace('{{slot}}', pmt[i].content)
                        }
                    }

                    await tokenizeChatArray(pmt)
                    break
                }
                case 'authornote':{
                    let pmt = safeStructuredClone(unformated.authorNote)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(positionParser(card.innerFormat,card.type), {chara: currentChar})).replace('{{slot}}', pmt[i].content || card.defaultText || '')
                        }
                    }

                    await tokenizeChatArray(pmt)
                    break
                }
                case 'lorebook':{
                    await tokenizeChatArray(unformated.lorebook)
                    break
                }
                case 'postEverything':{
                    await tokenizeChatArray(unformated.postEverything)
                    if(usingPromptTemplate && preset.promptSettings.postEndInnerFormat){
                        await tokenizeChatArray([{
                            role: 'system',
                            content: preset.promptSettings.postEndInnerFormat
                        }])
                    }
                    break
                }
                case 'plain':
                case 'jailbreak':
                case 'cot':{
                    if((!preset.jailbreakToggle) && (card.type === 'jailbreak')){
                        continue
                    }
                    if((!preset.chainOfThought) && (card.type === 'cot')){
                        continue
                    }

                    const posType = card.type === 'plain' ? card.type2 : card.type
                    let content = positionParser(card.text, posType)

                    if(card.type2 === 'globalNote'){
                        if(currentChar.replaceGlobalNote){
                            content = positionParser(currentChar.replaceGlobalNote, posType).replaceAll('{{original}}', content)
                        }
                        
                        if(currentChar.prebuiltAssetCommand && !card.text.includes('{{//@customimageinstruction}}')){
                            content += prebuiltAssetCommand
                        }
                        content = withSendContext(sendCtx, () => risuChatParser(content, {chara: currentChar, role: card.role}))
                    }
                    else if(card.type2 === 'main'){
                        content = withSendContext(sendCtx, () => risuChatParser(content, {chara: currentChar, role: card.role}))
                    }
                    else{
                        content = withSendContext(sendCtx, () => risuChatParser(content, {chara: currentChar, role: card.role}))
                    }

                    const prompt:OpenAIChat ={
                        role: convertPromptRole[card.role],
                        content: content
                    }

                    await tokenizeChatArray([prompt])
                    break
                }
                case 'chatML':{
                    let prompts = parseChatML(card.text)
                    await tokenizeChatArray(prompts)
                    break
                }
                case 'chat':{
                    let start = card.rangeStart
                    let end = (card.rangeEnd === 'end') ? unformated.chats.length : card.rangeEnd
                    if(start === -1000){
                        start = 0
                        end = unformated.chats.length
                    }
                    if(start < 0){
                        start = unformated.chats.length + start
                        if(start < 0){
                            start = 0
                        }
                    }
                    if(end < 0){
                        end = unformated.chats.length + end
                        if(end < 0){
                            end = 0
                        }
                    }
                    
                    if(start >= end){
                        break
                    }
                    let chats = unformated.chats.slice(start, end)

                    if(usingPromptTemplate && preset.promptSettings.sendChatAsSystem && (!card.chatAsOriginalOnSystem)){
                        chats = systemizeChat(chats)
                    }
                    await tokenizeChatArray(chats)
                    break
                }
                case 'memory':{
                    supaMemoryCardUsed = true
                    break
                }
                case 'cache':{
                    hasCachePoint = true
                    break
                }
            }
        }
    }
    else{
        for(const key in unformated){
            const chats = unformated[key] as OpenAIChat[]
            for(const chat of chats){
                currentTokens += await tokenizer.tokenizeChat(chat)
            }
        }
    }
    
    const examples = withSendContext(sendCtx, () => exampleMessage(currentChar, getUserName()))

    for(const example of examples){
        currentTokens += await tokenizer.tokenizeChat(example)
    }

    let chats:OpenAIChat[] = examples

    if(!mainModel.startsWith('novelai') && !preset.promptSettings?.trimStartNewChat){
        chats.push({
            role: 'system',
            content: '[Start a new chat]',
            memo: "NewChat"
        })
    }

    
    let msReseted = false
    const makeMs = (currentChat:Chat) => {
        let mss:Message[] = []
        msReseted = false
        for(let i=currentChat.message.length -1;i>=0;i--){
            const d = currentChat.message[i]
            if(d.disabled === true){
                continue
            }
            if(d.disabled === 'allBefore'){
                msReseted = true
                break
            }
            mss.unshift(d)
        }
        return mss
    }

    let ms:Message[] = makeMs(currentChat)

    if(!msReseted && !currentChat.firstMessageDisabled){
        const charForFirst = getTarget()?.char ?? currentChar
        const firstMsg = currentChat.fmIndex === -1 ? charForFirst.firstMessage : charForFirst.alternateGreetings[currentChat.fmIndex]

        const chat:OpenAIChat = {
            role: 'assistant',
            content: await (processScript(charForFirst,
                withSendContext(sendCtx, () => risuChatParser(firstMsg, {chara: currentChar})),
            'editprocess', {}, sendCtx))
        }

        if(usingPromptTemplate && preset.promptSettings.sendName){
            chat.content = `${currentChar.name}: ${chat.content}`
            chat.attr = ['nameAdded']
        }
        chats.push(chat)
        currentTokens += await tokenizer.tokenizeChat(chat)
    }
    
    console.log('Prepared messages for token calculation:', ms)

    const triggerResult = await runTrigger(currentChar, 'start', {chat: currentChat, sendContext: sendCtx})
    if(abortSignal.aborted || !ownsGeneration()){
        clearOwnPendingSend()
        return false
    }
    if(triggerResult){
        currentChat = triggerResult.chat
        const afterStartTrigger = getTarget()
        if(afterStartTrigger){
            DBState.db.characters[afterStartTrigger.charIndex].chats[afterStartTrigger.chatIndex] = currentChat
        }
        ms = makeMs(currentChat)
        currentTokens += triggerResult.tokens
        if(triggerResult.stopSending){
            endGeneration(genKey, { generationId })
            clearOwnPendingSend()
            return false
        }
    }

    let index = 0
    for(const msg of ms){
        const charForMsg = getTarget()?.char ?? currentChar
        let formatedChat = (await processScriptFull(charForMsg, withSendContext(sendCtx, () => risuChatParser(msg.data, {chara: currentChar, role: msg.role})), 'editprocess', index, {
            chatRole: msg.role,
        }, sendCtx)).data
        let name = ''
        if(msg.role === 'char'){
            if(msg.saying){
                name = `${findCharacterbyIdwithCache(msg.saying).name}`
            }
            else{
                name = `${currentChar.name}`
            }
        }
        else if(msg.role === 'user'){
            name = `${withSendContext(sendCtx, () => getUserName())}`
        }
        if(!msg.chatId){
            msg.chatId = v4()
        }
        let inlays:string[] = []
        if(msg.role === 'char'){
            formatedChat = formatedChat.replace(/\{\{(inlay|inlayed|inlayeddata)::([^\r\n{}]+)\}\}/g, (
                match: string,
                p1: string,
                p2: string
            ) => {
                if(p2 && p1 === 'inlayeddata'){
                    inlays.push(p2)
                }
                return ''
            })
        }
        else{
            const inlayMatch = formatedChat.match(/\{\{(inlay|inlayed|inlayeddata)::([^\r\n{}]+)\}\}/g)
            if(inlayMatch){
                for(const inlay of inlayMatch){
                    inlays.push(inlay)
                }
            }
        }

        let multimodal:MultiModal[] = []
        const modelinfo = getModelInfo(mainModel)
        if(inlays.length > 0){
            for(const inlay of inlays){
                const inlayName = inlay.replace('{{inlayed::', '').replace('{{inlay::', '').replace('}}', '').replace('{{inlayeddata::', '')
                const inlayData = await getInlayAsset(inlayName)
                if(inlayData?.type === 'image'){
                    if(modelinfo.flags.includes(LLMFlags.hasImageInput) || presetVisionCapable){
                        multimodal.push({
                            type: 'image',
                            base64: inlayData.data,
                            width: inlayData.width,
                            height: inlayData.height
                        })
                    }
                    else{
                        const captionResult = await runImageEmbedding(inlayData.data) 
                        formatedChat += `[${captionResult[0].generated_text}]`
                    }
                }
                if(inlayData?.type === 'video' || inlayData?.type === 'audio'){
                    if(multimodal.length === 0){
                        multimodal.push({
                            type: inlayData.type,
                            base64: inlayData.data
                        })
                    }
                }
                if(inlayData?.type === 'signature'){
                    multimodal.push({
                        type: 'signature',
                        base64: inlayData.data
                    })
                }
                formatedChat = formatedChat.replace(inlay, '')
            }
        }

        let attr:string[] = []
        let role:'user'|'assistant'|'system' = msg.role === 'user' ? 'user' : 'assistant'

        if(usingPromptTemplate && preset.promptSettings.sendName){
            const form = preset.groupTemplate || `<{{char}}\'s Message>\n{{slot}}\n</{{char}}\'s Message>`
            formatedChat = withSendContext(sendCtx, () => risuChatParser(form, {chara: currentChar.name})).replace('{{slot}}', formatedChat)
        }
        let thoughts:string[] = []
        const maxThoughtDepth = preset.promptSettings?.maxThoughtTagDepth ?? -1
        formatedChat = formatedChat.replace(/<Thoughts>(.+)<\/Thoughts>/gms, (match, p1) => {
            if(maxThoughtDepth === -1 || (maxThoughtDepth - ms.length) <= index){
                thoughts.push(p1)
            }
            return ''
        })

        const assetPromises:Promise<void>[] = []
        formatedChat = formatedChat.replace(/\{\{asset_?prompt::(.+?)\}\}/gmsiu, (match, p1) => {
            const moduleAssets = withSendContext(sendCtx, () => getModuleAssets())
            const assets = (currentChar.additionalAssets ?? []).concat(moduleAssets)
            const asset = assets.find(v => {
                return v[0] === p1
            })
            if(asset){
                assetPromises.push((async () => {
                    const assetDataBuf = await readImage(asset[1])
                    multimodal.push({
                        type: "image",
                        base64: `data:image/png;base64,${Buffer.from(assetDataBuf).toString('base64')}`
                    })
                })())
            }
            else {
                const moduleManifests = withSendContext(sendCtx, () => getModules())
                    .map((module) => module?.assetManifest)
                    .filter((manifest) => !!manifest)
                if (moduleManifests.length > 0 || currentChar.additionalAssetManifest || p1 === 'icon') {
                    assetPromises.push((async () => {
                        // The legacy array path above matches asset_prompt names
                        // exactly; keep the manifest path at the same strictness.
                        const resolved = await resolvePrioritizedAssetManifestNames(
                            currentChar.additionalAssetManifest,
                            moduleManifests,
                            [p1],
                            { fuzzy: false },
                        )
                        const path = resolved[p1.toLocaleLowerCase()]?.path
                        const source = path || (p1 === 'icon' ? currentChar.image ?? '' : '')
                        if (!source) return
                        const assetDataBuf = await readImage(source)
                        multimodal.push({
                            type: "image",
                            base64: `data:image/png;base64,${Buffer.from(assetDataBuf).toString('base64')}`
                        })
                    })())
                }
            }
            return ''          
        })
        await Promise.all(assetPromises)

        const chat:OpenAIChat = {
            role: role,
            content: formatedChat,
            memo: msg.chatId,
            attr: attr,
            multimodals: multimodal,
            thoughts: thoughts
        }
        if(chat.multimodals.length === 0){
            delete chat.multimodals
        }
        chats.push(chat)
        currentTokens += await tokenizer.tokenizeChat(chat)
        index++
    }
    console.log(JSON.stringify(chats, null, 2))

    const depthPrompts = lorepmt.actives.filter(v => {
        return (v.pos === 'depth' && v.depth > 0) || v.pos === 'reverse_depth'
    })

    for(const depthPrompt of depthPrompts){
        const chat:OpenAIChat = {
            role: depthPrompt.role,
            content: withSendContext(sendCtx, () => risuChatParser(resolvePosition(depthPrompt.prompt), {chara: currentChar}))
        }
        currentTokens += await tokenizer.tokenizeChat(chat)
    }
    
    const hypaChar = getTarget()?.char ?? currentChar
    const hypaChat = getTarget()?.chat ?? currentChat
    if(getActiveHypaV3Preset(DBState.db, hypaChar, hypaChat)){
        stageTimings.stage1Duration = Date.now() - stageTimings.stage1Start
        setGenerationStage(genKey, 2)
        stageTimings.stage2Start = Date.now()
        console.log("Current chat's hypaV3 Data: ", hypaChat.hypaV3Data)
        const sp = await hypaMemoryV3(chats, currentTokens, maxContextTokens, hypaChat, hypaChar, tokenizer, abortSignal, sendCtx)
        const afterHypa = getTarget()
        if(sp.error){
            // Save new summary
            if (sp.memory) {
                currentChat.hypaV3Data = sp.memory
                if (afterHypa) {
                    afterHypa.chat.hypaV3Data = currentChat.hypaV3Data
                }
            }
            console.log(sp)
            throwError(sp.error + "\n\nMax context source: " + maxContextSource)
            clearOwnPendingSend()
            return false
        }
        chats = sp.chats
        currentTokens = sp.currentTokens
        currentChat.hypaV3Data = sp.memory ?? currentChat.hypaV3Data
        if (afterHypa) {
            afterHypa.chat.hypaV3Data = currentChat.hypaV3Data
            currentChat = afterHypa.chat
        }
        console.log("[Expected to be updated] chat's HypaV3Data: ", currentChat.hypaV3Data)
        stageTimings.stage2Duration = Date.now() - stageTimings.stage2Start
        setGenerationStage(genKey, 1)
    }
    else{
        stageTimings.stage1Duration = Date.now() - stageTimings.stage1Start
        while(currentTokens > maxContextTokens){
            if(chats.length <= 1){
                // Spell out the budget: most reports of this error are a stray
                // max-response (e.g. 65535 from an imported prompt preset) or
                // a max-context far below the prompt, which the user can fix.
                throwError(language.errors.toomuchtoken + "\n\nRequired Tokens: " + currentTokens + " / Max Context: " + maxContextTokens + " / Reserved Output: " + maxResponseTokens + "\nMax context source: " + maxContextSource)

                clearOwnPendingSend()
                return false
            }

            currentTokens -= await tokenizer.tokenizeChat(chats[0])
            chats.splice(0, 1)
        }
    }

    let biases:[string,number][] = preset.bias.concat(currentChar.bias).map((v) => {
        return [withSendContext(sendCtx, () => risuChatParser(v[0].replaceAll("\\n","\n").replaceAll("\\r","\r").replaceAll("\\\\","\\"), {chara: currentChar})),v[1]]
    })

    let memories:OpenAIChat[] = []



    if(!promptTemplate){
        unformated.lastChat.push(chats[chats.length - 1])
        chats.splice(chats.length - 1, 1)
    }

    unformated.chats = chats.map((v) => {
        if(v.memo !== 'supaMemory' && v.memo !== 'hypaMemory'){
            v.removable = true
        }
        else if(supaMemoryCardUsed){
            memories.push(v)
            return {
                role: 'system',
                content: '',
            } as OpenAIChat
        }
        else{
            v.content = `<Previous Conversation>${v.content}</Previous Conversation>`
        }
        return v
    }).filter((v) => {
        return v.content.trim() !== '' || (v.multimodals && v.multimodals.length > 0)
    })

    for(const depthPrompt of depthPrompts){
        const chat:OpenAIChat = {
            role: depthPrompt.role,
            content: withSendContext(sendCtx, () => risuChatParser(resolvePosition(depthPrompt.prompt), {chara: currentChar}))
        }
        const depth = depthPrompt.pos === 'depth' ? (depthPrompt.depth) : (unformated.chats.length - depthPrompt.depth)
        unformated.chats.splice(depth,0,chat)
    }

    if(triggerResult){
        if(triggerResult.additonalSysPrompt.promptend){
            unformated.postEverything.push({
                role: 'system',
                content: triggerResult.additonalSysPrompt.promptend
            })
        }
        if(triggerResult.additonalSysPrompt.historyend){
            unformated.lastChat.push({
                role: 'system',
                content: triggerResult.additonalSysPrompt.historyend
            })
        }
        if(triggerResult.additonalSysPrompt.start){
            unformated.lastChat.unshift({
                role: 'system',
                content: triggerResult.additonalSysPrompt.start
            })
        }
    }

    
    //make into one

    let formated:OpenAIChat[] = []
    const formatOrder = safeStructuredClone(preset.formatingOrder)
    if(formatOrder){
        formatOrder.push('postEverything')
    }

    //continue chat model
    if(arg.continue && (mainModel.startsWith('claude') || mainModel.startsWith('gpt') || mainModel.startsWith('openrouter') || mainModel.startsWith('reverse_proxy'))){
        unformated.postEverything.push({
            role: 'system',
            content: '[Continue the last response]'
        })
    }

    function pushPrompts(cha:OpenAIChat[]){
        for(const chat of cha){
            if(!chat.content.trim() && !(chat.multimodals && chat.multimodals.length > 0)){
                continue
            }
            if(!(mainModel.startsWith('gpt') || mainModel.startsWith('claude') || mainModel === 'openrouter' || mainModel === 'reverse_proxy')){
                formated.push(chat)
                continue
            }
            if(chat.role === 'system'){
                const endf = formated.at(-1)
                if(endf && endf.role === 'system' && endf.memo === chat.memo && endf.name === chat.name){
                    formated[formated.length - 1].content += '\n\n' + chat.content
                }
                else{
                    formated.push(chat)
                }
                formated.at(-1).content += ''
            }
            else{
                formated.push(chat)
            }
        }
    }

    let promptBodyformatedForChatStore: OpenAIChat[] = []
    function pushPromptInfoBody(role: "function" | "system" | "user" | "assistant", fmt: string, promptBody: OpenAIChat[]) {
        if(!fmt.trim()){
            return
        }
        promptBody.push({
            role: role,
            content: withSendContext(sendCtx, () => risuChatParser(fmt)),
        })
    }

    if(promptTemplate){
        const template = promptTemplate

        for(const card of template){
            switch(card.type){
                case 'persona':{
                    let pmt = safeStructuredClone(unformated.personaPrompt)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(positionParser(card.innerFormat,card.type), {chara: currentChar})).replace('{{slot}}', pmt[i].content)

                            if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'description':{
                    let pmt = getDescriptionPrompts(card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(positionParser(card.innerFormat,card.type), {chara: currentChar})).replace('{{slot}}', pmt[i].content)
                            
                            if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'authornote':{
                    let pmt = safeStructuredClone(unformated.authorNote)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(positionParser(card.innerFormat,card.type), {chara: currentChar})).replace('{{slot}}', pmt[i].content || card.defaultText || '')
                            
                            if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'lorebook':{
                    pushPrompts(unformated.lorebook)
                    break
                }
                case 'postEverything':{
                    pushPrompts(unformated.postEverything)
                    if(usingPromptTemplate && preset.promptSettings.postEndInnerFormat){
                        pushPrompts([{
                            role: 'system',
                            content: preset.promptSettings.postEndInnerFormat
                        }])
                    }
                    break
                }
                case 'plain':
                case 'jailbreak':
                case 'cot':{
                    if((!preset.jailbreakToggle) && (card.type === 'jailbreak')){
                        continue
                    }
                    if((!preset.chainOfThought) && (card.type === 'cot')){
                        continue
                    }

                    const posType = card.type === 'plain' ? card.type2 : card.type
                    let content = positionParser(card.text, posType)

                    if(card.type2 === 'globalNote'){
                        if(currentChar.replaceGlobalNote){
                            content = positionParser(currentChar.replaceGlobalNote, posType).replaceAll('{{original}}', content)
                        }
                        if(currentChar.prebuiltAssetCommand && !card.text.includes('{{//@customimageinstruction}}')){
                            content += prebuiltAssetCommand
                        }
                        content = withSendContext(sendCtx, () => risuChatParser(content, {chara: currentChar, role: card.role}))
                    }
                    else if(card.type2 === 'main'){
                        content = withSendContext(sendCtx, () => risuChatParser(content, {chara: currentChar, role: card.role}))
                    }
                    else{
                        content = withSendContext(sendCtx, () => risuChatParser(content, {chara: currentChar, role: card.role}))
                    }

                    const prompt:OpenAIChat ={
                        role: convertPromptRole[card.role],
                        content: content
                    }

                    if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat && card.type2 !== 'globalNote'){
                        pushPromptInfoBody(prompt.role, prompt.content, promptBodyformatedForChatStore)
                    }

                    pushPrompts([prompt])
                    break
                }
                case 'chatML':{
                    let prompts = parseChatML(card.text)
                    pushPrompts(prompts)
                    break
                }
                case 'chat':{
                    let start = card.rangeStart
                    let end = (card.rangeEnd === 'end') ? unformated.chats.length : card.rangeEnd
                    if(start === -1000){
                        start = 0
                        end = unformated.chats.length
                    }
                    if(start < 0){
                        start = unformated.chats.length + start
                        if(start < 0){
                            start = 0
                        }
                    }
                    if(end < 0){
                        end = unformated.chats.length + end
                        if(end < 0){
                            end = 0
                        }
                    }
                    
                    if(start >= end){
                        break
                    }

                    let chats = unformated.chats.slice(start, end)
                    if(usingPromptTemplate && preset.promptSettings.sendChatAsSystem && (!card.chatAsOriginalOnSystem)){
                        chats = systemizeChat(chats)
                    }
                    pushPrompts(chats)

                    if(preset.automaticCachePoint && !hasCachePoint){
                        let pointer = formated.length - 1
                        let depthRemaining = 3
                        while(pointer >= 0){
                            if(depthRemaining === 0){
                                break
                            }
                            if(formated[pointer].role === 'user'){
                                formated[pointer].cachePoint = true
                                depthRemaining--
                            }
                            pointer--
                        }
                    }
                    break
                }
                case 'memory':{
                    let pmt = safeStructuredClone(memories)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = withSendContext(sendCtx, () => risuChatParser(card.innerFormat, {chara: currentChar})).replace('{{slot}}', pmt[i].content)

                            if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'cache':{
                    let pointer = formated.length - 1
                    let depthRemaining = card.depth
                    while(pointer >= 0){
                        if(depthRemaining === 0){
                            break
                        }
                        if(formated[pointer].role === card.role || card.role === 'all'){
                            formated[pointer].cachePoint = true
                            depthRemaining--
                        }
                        pointer--
                    }
                    break
                }
            }
        }
    }
    else{
        for(let i=0;i<formatOrder.length;i++){
            const cha = unformated[formatOrder[i]]
            pushPrompts(cha)
        }
    }


    formated = formated.map((v) => {
        v.content = v.content.trim()
        return v
    })

    if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat){
        promptBodyformatedForChatStore = promptBodyformatedForChatStore.map((v) => {
            v.content = v.content.trim()
            return v
        })
    }


    if(currentChar.depth_prompt && currentChar.depth_prompt.prompt && currentChar.depth_prompt.prompt.length > 0){
        //depth_prompt
        const depthPrompt = currentChar.depth_prompt
        formated.splice(formated.length - depthPrompt.depth, 0, {
            role: 'system',
            content: withSendContext(sendCtx, () => risuChatParser(depthPrompt.prompt, {chara: currentChar}))
        })
    }

    formated = await runLuaEditTrigger(currentChar, 'editRequest', formated, undefined, currentChat, sendCtx)

    if(preset.promptInfoInsideChat && preset.promptTextInfoInsideChat){
        promptBodyformatedForChatStore = await runLuaEditTrigger(currentChar, 'editRequest', promptBodyformatedForChatStore, undefined, currentChat, sendCtx)
        promptInfo.promptText = promptBodyformatedForChatStore
    }

    //token rechecking
    let inputTokens = 0

    for(const chat of formated){
        inputTokens += await tokenizer.tokenizeChat(chat)
    }

    if(inputTokens > maxContextTokens){
        let pointer = 0
        while(inputTokens > maxContextTokens){
            if(pointer >= formated.length){
                throwError(language.errors.toomuchtoken + "\n\nAt token rechecking. Required Tokens: " + inputTokens + " / Max Context: " + maxContextTokens + " / Reserved Output: " + maxResponseTokens + "\nMax context source: " + maxContextSource)
                clearOwnPendingSend()
                return false
            }
            if(formated[pointer].removable){
                inputTokens -= await tokenizer.tokenizeChat(formated[pointer])
                formated[pointer].content = ''
            }
            pointer++
        }
        formated = formated.filter((v) => {
            return v.content !== ''  || (v.multimodals && v.multimodals.length > 0)
        })
    }

    //estimate tokens
    let outputTokens = maxResponseTokens
    if(inputTokens + outputTokens > maxContextTokens){
        outputTokens = maxContextTokens - inputTokens
    }
    // generationId minted at the top of sendChat (registered in the
    // generation-state map alongside the real chat id).
    const generationModel = withSendContext(sendCtx, () => getGenerationModelString(undefined, currentChat))

    generationInfo = {
        model: generationModel,
        generationId: generationId,
        inputTokens: inputTokens,
        outputTokens: outputTokens,
        maxContext: maxContextTokens,
        stageTiming: {
            stage1: stageTimings.stage1Duration,
            stage2: stageTimings.stage2Duration,
            stage3: 0,
            stage4: 0
        }
    }

    // Continue writes into the previous reply: stamp it with THIS
    // generation's id up front so recovery attributes a mid-continue death to
    // the continued message (fill/skip) instead of inserting a duplicate.
    if(arg.continue && !arg.preview && !arg.previewPrompt){
        const contMsgs = getTarget()?.chat?.message ?? []
        if(contMsgs.length > 0){
            contMsgs[contMsgs.length - 1].generationInfo = generationInfo
        }
    }

    setGenerationStage(genKey, 3)
    stageTimings.stage3Start = Date.now()
    if(arg.preview){
        previewFormated = formated
        return true
    }

    // Stopped while an earlier stage was still running (possibly force-released
    // by stopGeneration): do not fire the main request for a dead send.
    // (Cast keeps TS from narrowing the post-request check below to `false`.)
    if((abortSignal as AbortSignal).aborted){
        clearOwnPendingSend()
        return false
    }

    const reqTarget = getTarget()
    const reqChar = reqTarget?.char ?? currentChar
    const reqChat = reqTarget?.chat ?? currentChat
    const req = await requestChatData({
        formated: formated,
        biasString: biases,
        currentChar: reqChar,
        targetChat: reqChat,
        sendContext: sendCtx,
        useStreaming: true,
        isGroupChat: false,
        bias: {},
        continue: arg.continue,
        chatId: generationId,
        realChatId: realChatId,
        imageResponse: preset.outputImageModal,
        previewBody: arg.previewPrompt,
        escape: reqChar.type === 'character' && reqChar.escapeOutput,
        rememberToolUsage: DBState.db.rememberToolUsage,
        generationInfo,
    }, 'model', abortSignal)

    console.log(req)
    if(req.model){
        // Preset requests carry a user-facing label; the wire model id then
        // moves to generationInfo.modelId so both survive on the message.
        generationInfo.model = req.modelLabel ?? withSendContext(sendCtx, () => getGenerationModelString(req.model, getTarget()?.chat ?? currentChat))
        if(req.modelLabel) generationInfo.modelId = req.model
        console.log(generationInfo.model, req.model)
    }

    if(arg.previewPrompt && req.type === 'success'){
        previewBody = req.result
        return true
    }

    let result = ''
    let emoChanged = false
    let resendChat = false
    
    if(abortSignal.aborted === true){
        clearOwnPendingSend()
        return false
    }
    if(req.type === 'fail'){
        throwError(req.result)
        clearOwnPendingSend()
        return false
    }
    else if(req.type === 'streaming'){
        const reader = req.result.getReader()
        const streamStartTarget = getTarget()
        if(!streamStartTarget){
            await reader.cancel().catch(() => {})
            reader.releaseLock()
            clearOwnPendingSend()
            return false
        }
        let msgIndex = streamStartTarget.chat.message.length
        let prefix = ''
        if(arg.continue){
            msgIndex -= 1
            const outputMessage = streamStartTarget.chat.message[msgIndex]
            prefix = outputMessage.data
        }
        else{
            streamStartTarget.chat.message.push({
                role: 'char',
                data: "",
                saying: currentChar.chaId,
                time: Date.now(),
                generationInfo,
                promptInfo,
                chatId: generationId,
            })
        }
        const outputMessageId = streamStartTarget.chat.message[msgIndex]?.chatId
        const performanceMode: StreamingDisplayOptimizationMode = DBState.db.streamingDisplayOptimizationMode ?? 'balanced'
        streamStartTarget.chat.isStreaming = true
        streamStartTarget.chat.activeStreamingDisplayOptimizationMode = performanceMode
        streamStartTarget.char.reloadKeys += 1
        let lastResponseChunk:{[key:string]:string} = {}
        let streamAborted:boolean = abortSignal.aborted
        let receivedStreamingResult = false
        const deferStreamingPostProcessing = performanceMode === 'strong'
        const coalesceStreamingDisplay = performanceMode === 'balanced' || performanceMode === 'strong'
        const streamingDisplayFlushDelay = 125
        let pendingStreamingResult: string | null = null
        let streamingFlushTimer: ReturnType<typeof setTimeout> | null = null
        let streamingFlushFrame: number | null = null
        let streamingFlushPromise: Promise<void> | null = null
        let streamingFlushQueued = false
        let streamingFlushError: unknown = null
        const clearStreamingFlushSchedule = () => {
            if(streamingFlushTimer !== null){
                clearTimeout(streamingFlushTimer)
                streamingFlushTimer = null
            }
            if(streamingFlushFrame !== null){
                cancelAnimationFrame(streamingFlushFrame)
                streamingFlushFrame = null
            }
        }
        const flushStreamingDisplay = async () => {
            clearStreamingFlushSchedule()
            if(streamingFlushPromise){
                streamingFlushQueued = true
                return streamingFlushPromise
            }
            streamingFlushPromise = (async () => {
                do {
                    streamingFlushQueued = false
                    const nextResult = pendingStreamingResult
                    pendingStreamingResult = null
                    if(nextResult === null){
                        continue
                    }
                    const live = getTarget()
                    if(!ownsGeneration() || !live || !live.chat.message[msgIndex]){
                        continue
                    }
                    if(deferStreamingPostProcessing){
                        live.chat.message[msgIndex].data = reformatContent(prefix + nextResult)
                        live.char.reloadKeys += 1
                        continue
                    }
                    let result2 = await processScriptFull(live.char, reformatContent(prefix + nextResult), 'editoutput', msgIndex, undefined, sendCtx)
                    const postLive = getTarget()
                    if(ownsGeneration() && postLive?.chat.message[msgIndex]){
                        postLive.chat.message[msgIndex].data = result2.data
                        postLive.char.reloadKeys += 1
                    }
                    emoChanged = result2.emoChanged
                } while(streamingFlushQueued || pendingStreamingResult !== null)
            })().finally(() => {
                streamingFlushPromise = null
            })
            return streamingFlushPromise
        }
        const scheduleStreamingDisplayFlush = () => {
            if(streamingFlushTimer !== null || streamingFlushFrame !== null){
                return
            }
            streamingFlushTimer = setTimeout(() => {
                streamingFlushTimer = null
                streamingFlushFrame = requestAnimationFrame(() => {
                    streamingFlushFrame = null
                    void flushStreamingDisplay().catch((error) => {
                        streamingFlushError ??= error
                        void reader.cancel().catch(() => {})
                    })
                })
            }, streamingDisplayFlushDelay)
        }
        const abortReader = () => {
            streamAborted = true
            void reader.cancel().catch(() => {})
        }
        abortSignal.addEventListener('abort', abortReader, { once: true })
        try {
            while(streamAborted === false){
                let readed: ReadableStreamReadResult<{ [key: string]: string }>
                try {
                    readed = await reader.read()
                }
                catch(error){
                    if(abortSignal.aborted || streamAborted){
                        streamAborted = true
                        break
                    }
                    throw error
                }
                if(readed.value){
                    receivedStreamingResult = true
                    lastResponseChunk = readed.value
                    const firstChunkKey = Object.keys(lastResponseChunk)[0]
                    result = lastResponseChunk[firstChunkKey]
                    if(!result){
                        result = ''
                    }
                    if(preset.removeIncompleteResponse){
                        result = trimUntilPunctuation(result)
                    }
                    if(coalesceStreamingDisplay){
                        pendingStreamingResult = result
                        scheduleStreamingDisplayFlush()
                    }
                    else{
                        const live = getTarget()
                        if(live?.chat.message[msgIndex]){
                            let result2 = await processScriptFull(live.char, reformatContent(prefix + result), 'editoutput', msgIndex, undefined, sendCtx)
                            const postLive = getTarget()
                            if(ownsGeneration() && postLive?.chat.message[msgIndex]){
                                postLive.chat.message[msgIndex].data = result2.data
                                postLive.char.reloadKeys += 1
                            }
                            emoChanged = result2.emoChanged
                        }
                    }
                }
                if(readed.done){
                    break
                }
            }
        }
        finally {
            abortSignal.removeEventListener('abort', abortReader)
            try {
                if(coalesceStreamingDisplay){
                    try {
                        await flushStreamingDisplay()
                    }
                    catch(error){
                        streamingFlushError ??= error
                    }
                }
                if(streamingFlushError !== null){
                    throw streamingFlushError
                }
                // A user Stop still post-processes the partial reply as before;
                // only skip when the target message no longer exists (the
                // character was deactivated elsewhere during a rebase).
                const deferTarget = getTarget()
                if(ownsGeneration() && deferStreamingPostProcessing && receivedStreamingResult && deferTarget?.chat?.message?.[msgIndex]){
                    let result2 = await processScriptFull(deferTarget.char, reformatContent(prefix + result), 'editoutput', msgIndex, undefined, sendCtx)
                    const postDefer = getTarget()
                    if(ownsGeneration() && postDefer?.chat?.message?.[msgIndex]){
                        postDefer.chat.message[msgIndex].data = result2.data
                    }
                    emoChanged = result2.emoChanged
                }
            }
            finally {
                const target = getTarget()
                if((ownsGeneration() || !get(generationStates).has(genKey)) && target?.chat){
                    target.chat.isStreaming = false
                    target.chat.activeStreamingDisplayOptimizationMode = undefined
                    target.char.reloadKeys += 1
                }
                await reader.cancel().catch(() => {})
                try { reader.releaseLock() } catch {}
            }
        }

        if(streamAborted || abortSignal.aborted){
            clearOwnPendingSend()
            return false
        }

        const postStreamTarget = getTarget()
        if(!postStreamTarget){
            clearOwnPendingSend()
            return false
        }
        DBState.db.characters[postStreamTarget.charIndex].chats[postStreamTarget.chatIndex] = runCurrentChatFunction(postStreamTarget.chat)
        currentChat = DBState.db.characters[postStreamTarget.charIndex].chats[postStreamTarget.chatIndex]
        const triggerResult = await runTrigger(postStreamTarget.char, 'output', {chat:currentChat, sendContext: sendCtx})
        const afterOutTrigger = getTarget()
        if(abortSignal.aborted || !ownsGeneration()){
            clearOwnPendingSend()
            return false
        }
        if(triggerResult && triggerResult.chat){
            currentChat = normalizeChat(triggerResult.chat)
            if(afterOutTrigger){
                DBState.db.characters[afterOutTrigger.charIndex].chats[afterOutTrigger.chatIndex] = currentChat
            }
        }
        if(triggerResult && triggerResult.sendAIprompt){
            resendChat = true
        }
        if(afterOutTrigger){
            currentChat = DBState.db.characters[afterOutTrigger.charIndex].chats[afterOutTrigger.chatIndex]
        }
        const inlayMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
        const outputMessage = currentChat.message[inlayMessageIndex]
        if(outputMessage){
            const inlayr = withSendContext(sendCtx, () => runInlayScreen(currentChar, outputMessage.data))
            outputMessage.data = inlayr.text
            const preInlayTarget = getTarget()
            if(preInlayTarget){
                DBState.db.characters[preInlayTarget.charIndex].chats[preInlayTarget.chatIndex] = currentChat
            }
            if(inlayr.promise){
                const t = await inlayr.promise
                const asyncInlayTarget = getTarget()
                if(asyncInlayTarget){
                    currentChat = asyncInlayTarget.chat
                    const asyncInlayMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
                    if(asyncInlayMessageIndex !== -1){
                        currentChat.message[asyncInlayMessageIndex].data = t
                        DBState.db.characters[asyncInlayTarget.charIndex].chats[asyncInlayTarget.chatIndex] = currentChat
                    }
                }
            }
        }
        const postInlayTarget = getTarget()
        if(postInlayTarget){
            currentChat = postInlayTarget.chat
            currentChar = postInlayTarget.char
            const listenerMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
            await runChatOutputListeners(currentChar, currentChat, postInlayTarget.charIndex, postInlayTarget.chatIndex, listenerMessageIndex)
        }
        if(DBState.db.ttsAutoSpeech){
            await sayTTS(currentChar, result)
        }
    }
    else{
        const msgs = (req.type === 'success') ? [['char',req.result]] as const 
                    : (req.type === 'multiline') ? req.result
                    : []
        let mrerolls:string[] = []
        let outputMessageIndex = -1
        let outputMessageId: string | undefined
        for(let i=0;i<msgs.length;i++){
            const stepTarget = getTarget()
            if(!stepTarget) break
            let msg = msgs[i]
            let mess = msg[1]
            let msgIndex = stepTarget.chat.message.length
            let result2 = await processScriptFull(stepTarget.char, reformatContent(mess), 'editoutput', msgIndex, undefined, sendCtx)
            if(i === 0 && arg.continue){
                msgIndex -= 1
                const beforeTarget = getTarget()
                const beforeChat = beforeTarget?.chat.message[msgIndex]
                if(beforeTarget && beforeChat){
                    result2 = await processScriptFull(beforeTarget.char, reformatContent(beforeChat.data + mess), 'editoutput', msgIndex, undefined, sendCtx)
                }
            }
            if(preset.removeIncompleteResponse){
                result2.data = trimUntilPunctuation(result2.data)
            }
            result = result2.data
            const inlayChar = getTarget()?.char ?? currentChar
            const inlayResult = withSendContext(sendCtx, () => runInlayScreen(inlayChar, result))
            result = inlayResult.text
            emoChanged = result2.emoChanged
            const writeTarget = getTarget()
            if(!writeTarget || abortSignal.aborted || !ownsGeneration()) break
            if(i === 0 && arg.continue){
                // In place, keeping the original chatId — see the continue restamp note.
                writeContinuedMessage(writeTarget.chat.message, msgIndex, {
                    role: 'char',
                    data: result,
                    saying: currentChar.chaId,
                    time: Date.now(),
                    generationInfo,
                    promptInfo,
                }, generationId)
                if(inlayResult.promise){
                    const p = await inlayResult.promise
                    const postInlay = getTarget()
                    if(postInlay?.chat.message[msgIndex]){
                        postInlay.chat.message[msgIndex].data = p
                    }
                }
                outputMessageIndex = msgIndex
                outputMessageId = (getTarget() ?? writeTarget).chat.message[msgIndex]?.chatId
            }
            else if(i===0){
                writeTarget.chat.message.push({
                    role: msg[0],
                    data: result,
                    saying: currentChar.chaId,
                    time: Date.now(),
                    generationInfo,
                    promptInfo,
                    chatId: generationId,
                })
                const ind = writeTarget.chat.message.length - 1
                if(inlayResult.promise){
                    const p = await inlayResult.promise
                    const postInlay = getTarget()
                    if(postInlay?.chat.message[ind]){
                        postInlay.chat.message[ind].data = p
                    }
                }
                mrerolls.push(result)
                outputMessageIndex = ind
                outputMessageId = (getTarget() ?? writeTarget).chat.message[ind]?.chatId
            }
            else{
                mrerolls.push(result)
            }
            const reloadTarget = getTarget()
            if(reloadTarget){
                reloadTarget.char.reloadKeys += 1
            }
            if(DBState.db.ttsAutoSpeech){
                await sayTTS(getTarget()?.char ?? currentChar, result)
            }
        }

        if(abortSignal.aborted || !ownsGeneration()){
            clearOwnPendingSend()
            return false
        }
        const preOutTarget = getTarget()
        if(preOutTarget){
            DBState.db.characters[preOutTarget.charIndex].chats[preOutTarget.chatIndex] = runCurrentChatFunction(preOutTarget.chat)
            currentChat = DBState.db.characters[preOutTarget.charIndex].chats[preOutTarget.chatIndex]

            const triggerResult = await runTrigger(preOutTarget.char, 'output', {chat:currentChat, sendContext: sendCtx})
            const postOutTarget = getTarget()
            if(abortSignal.aborted || !ownsGeneration()){
                clearOwnPendingSend()
                return false
            }
            if(triggerResult && triggerResult.chat && postOutTarget){
                DBState.db.characters[postOutTarget.charIndex].chats[postOutTarget.chatIndex] = normalizeChat(triggerResult.chat)
            }
            if(triggerResult && triggerResult.sendAIprompt){
                resendChat = true
            }
            const finalNonStreamTarget = getTarget()
            if(finalNonStreamTarget){
                currentChat = finalNonStreamTarget.chat
                currentChar = finalNonStreamTarget.char
                if(outputMessageId){
                    outputMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
                    await runChatOutputListeners(currentChar, currentChat, finalNonStreamTarget.charIndex, finalNonStreamTarget.chatIndex, outputMessageIndex)
                }
            }
        }
    }

    if(abortSignal.aborted || !ownsGeneration()){
        clearOwnPendingSend()
        return false
    }

    let needsAutoContinue = false
    const resultTokens = await tokenize(result) + (arg.usedContinueTokens || 0)
    if(preset.autoContinueMinTokens > 0 && resultTokens < preset.autoContinueMinTokens){
        needsAutoContinue = true
    }

    if(preset.autoContinueChat && (!isLastCharPunctuation(result))){
        //if result doesn't end with punctuation or special characters, auto continue
        needsAutoContinue = true
    }

    if(abortSignal.aborted || !ownsGeneration()){
        clearOwnPendingSend()
        return false
    }
    if(needsAutoContinue){
        endGeneration(genKey, { keepPendingAbort: true, generationId })
        return await sendChat(chatProcessIndex, {
            responseStartedAt,
            chatAdditonalTokens: arg.chatAdditonalTokens,
            continue: true,
            signal: abortSignal,
            usedContinueTokens: resultTokens,
            target: { chaId: sendCtx.chaId, chatId: sendCtx.chatId },
            sendContext: sendCtx,
        })
    }

    const igp = withSendContext(sendCtx, () => risuChatParser(preset.igpPrompt ?? ""))

    // Stop can land while the output triggers above were still running.
    if(igp && !abortSignal.aborted){
        const igpFormated = parseChatML(igp)
        const igpTarget = getTarget()
        const rq = await requestChatData({
            formated: igpFormated,
            bias: {},
            currentChar: igpTarget?.char ?? currentChar,
            targetChat: igpTarget?.chat ?? currentChat,
            sendContext: sendCtx,
        },'emotion', abortSignal)

        const postIgpTarget = getTarget()
        if(!abortSignal.aborted && rq.type === 'success' && typeof rq.result === 'string' && postIgpTarget){
            const msgs = postIgpTarget.chat.message
            if(msgs.length > 0){
                msgs[msgs.length - 1].data += rq.result
            }
        }
    }

    stageTimings.stage3Duration = Date.now() - stageTimings.stage3Start

    if(generationInfo.stageTiming) {
        generationInfo.stageTiming.stage3 = stageTimings.stage3Duration
    }
    setGenerationStage(genKey, 4)
    stageTimings.stage4Start = Date.now()

    if(abortSignal.aborted || !ownsGeneration()){
        clearOwnPendingSend()
        return false
    }
    if(resendChat){
        stageTimings.stage4Duration = Date.now() - stageTimings.stage4Start
        
        if(generationInfo.stageTiming) {
            generationInfo.stageTiming.stage1 = stageTimings.stage1Duration
            generationInfo.stageTiming.stage2 = stageTimings.stage2Duration
            generationInfo.stageTiming.stage3 = stageTimings.stage3Duration
            generationInfo.stageTiming.stage4 = stageTimings.stage4Duration
        }
        
        const resendTarget = getTarget()
        const resendMsgs = resendTarget?.chat?.message
        const lastMessageIndex = resendMsgs ? resendMsgs.length - 1 : -1
        if(resendMsgs && lastMessageIndex >= 0 && resendMsgs[lastMessageIndex].generationInfo) {
            resendMsgs[lastMessageIndex].generationInfo = generationInfo
        }
        
        endGeneration(genKey, { keepPendingAbort: true, generationId })
        return await sendChat(chatProcessIndex, {
            responseStartedAt,
            signal: abortSignal,
            target: { chaId: sendCtx.chaId, chatId: sendCtx.chatId },
            sendContext: sendCtx,
        })
    }

    if(DBState.db.notification){
        void (async () => {
            let termuxNotified = false

            if(!termuxNotifyUnavailable){
                try {
                    const elapsedMs = performance.now() - responseStartedAt
                    const response = await fetch('/api/termux-notify', {
                        method: 'POST',
                        headers: {
                            'Content-Type': 'application/json',
                            'risu-auth': await forageStorage.createAuth()
                        },
                        body: JSON.stringify({
                            elapsedMs,
                            character: currentChar?.name ?? ''
                        })
                    })

                    if(response.status === 403 || response.status === 503){
                        termuxNotifyUnavailable = true
                    }
                    termuxNotified = response.ok
                } catch {}
            }

            if(termuxNotified){
                return
            }

            try {
                const permission = await Notification.requestPermission()
                if(permission === 'granted'){
                    const noti = new Notification('Risuai', {
                        body: result
                    })
                    noti.onclick = () => {
                        window.focus()
                    }
                }
            } catch (error) {

            }
        })()
    }

    if(req.special){
        if(req.special.emotion){
            let charemotions = get(CharEmotion)
            let currentEmotion = currentChar.emotionImages

            let tempEmotion = charemotions[currentChar.chaId]
            if(!tempEmotion){
                tempEmotion = []
            }
            if(tempEmotion.length > 4){
                tempEmotion.splice(0, 1)
            }

            for(const emo of currentEmotion){
                if(emo[0] === req.special.emotion){
                    const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                    tempEmotion.push(emos)
                    charemotions[currentChar.chaId] = tempEmotion
                    CharEmotion.set(charemotions)
                    emoChanged = true
                    break
                }
            }
        }
    }

    const tailTarget = getTarget()
    if(tailTarget){
        currentChar = tailTarget.char
    }
    if(!currentChar.inlayViewScreen){
        if(currentChar.viewScreen === 'emotion' && (!emoChanged) && (abortSignal.aborted === false)){

            let currentEmotion = currentChar.emotionImages
            let emotionList = currentEmotion.map((a) => {
                return a[0]
            })
            let charemotions = get(CharEmotion)

            let tempEmotion = charemotions[currentChar.chaId]
            if(!tempEmotion){
                tempEmotion = []
            }
            if(tempEmotion.length > 4){
                tempEmotion.splice(0, 1)
            }

            if(DBState.db.emotionProcesser === 'embedding'){
                const hypaProcesser = new HypaProcesser()
                await hypaProcesser.addText(emotionList.map((v) => 'emotion:' + v))
                let searched = (await hypaProcesser.similaritySearchScored(result)).map((v) => {
                    v[0] = v[0].replace("emotion:",'')
                    return v
                })

                //give panaltys
                for(let i =0;i<tempEmotion.length;i++){
                    const emo = tempEmotion[i]
                    //give panalty index
                    const index = searched.findIndex((v) => {
                        return v[0] === emo[0]
                    })

                    const modifier = ((5 - ((tempEmotion.length - (i + 1))))) / 200

                    if(index !== -1){
                        searched[index][1] -= modifier
                    }
                }

                //make a sorted array by score
                const emoresult = searched.sort((a,b) => {
                    return b[1] - a[1]
                }).map((v) => {
                    return v[0]
                })

                for(const emo of currentEmotion){
                    if(emo[0] === emoresult[0]){
                        const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                        tempEmotion.push(emos)
                        charemotions[currentChar.chaId] = tempEmotion
                        CharEmotion.set(charemotions)
                        break
                    }
                }

                

                clearOwnPendingSend()
                return true
            }

            function shuffleArray(array:string[]) {
                for (let i = array.length - 1; i > 0; i--) {
                    const j = Math.floor(Math.random() * (i + 1));
                    [array[i], array[j]] = [array[j], array[i]];
                }
                return array
            }

            let emobias:{[key:number]:number} = {}

            for(const emo of emotionList){
                const tokens = await tokenizeNum(emo)
                for(const token of tokens){
                    emobias[token] = 10
                }
            }

            for(let i =0;i<tempEmotion.length;i++){
                const emo = tempEmotion[i]

                const tokens = await tokenizeNum(emo[0])
                const modifier = 20 - ((tempEmotion.length - (i + 1)) * (20/4))

                for(const token of tokens){
                    emobias[token] -= modifier
                    if(emobias[token] < -100){
                        emobias[token] = -100
                    }
                }
            }        

            const promptbody:OpenAIChat[] = [
                {
                    role:'system',
                    content: `${DBState.db.emotionPrompt2 || "From the list below, choose a word that best represents a character's outfit description, action, or emotion in their dialogue. Prioritize selecting words related to outfit first, then action, and lastly emotion. Print out the chosen word."}\n\n list: ${shuffleArray(emotionList).join(', ')} \noutput only one word.`
                },
                {
                    role: 'user',
                    content: `"Good morning, Master! Is there anything I can do for you today?"`
                },
                {
                    role: 'assistant',
                    content: 'happy'
                },
                {
                    role: 'user',
                    content: result
                },
            ]

            const emoTarget = getTarget()
            const rq = await requestChatData({
                formated: promptbody,
                bias: emobias,
                currentChar: emoTarget?.char ?? currentChar,
                targetChat: emoTarget?.chat ?? currentChat,
                sendContext: sendCtx,
                maxTokens: 30,
            }, 'emotion', abortSignal)

            if(rq.type === 'fail'){
                clearOwnPendingSend()
                if(abortSignal.aborted){
                    return true
                }
                throwError(rq.result)
                return true
            }
            if(rq.type === 'streaming' || rq.type === 'multiline'){
                clearOwnPendingSend()
                if(abortSignal.aborted){
                    return true
                }
                throwError('Unexpected response type')
                return true
            }
            else{
                emotionList = currentEmotion.map((a) => {
                    return a[0]
                })
                try {
                    const emotion:string = rq.result.replace(/ |\n/g,'').trim().toLocaleLowerCase()
                    let emotionSelected = false
                    for(const emo of currentEmotion){
                        if(emo[0] === emotion){
                            const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                            tempEmotion.push(emos)
                            charemotions[currentChar.chaId] = tempEmotion
                            CharEmotion.set(charemotions)
                            emotionSelected = true
                            break
                        }
                    }
                    if(!emotionSelected){
                        for(const emo of currentEmotion){
                            if(emotion.includes(emo[0])){
                                const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                                tempEmotion.push(emos)
                                charemotions[currentChar.chaId] = tempEmotion
                                CharEmotion.set(charemotions)
                                emotionSelected = true
                                break
                            }
                        }
                    }
                    if(!emotionSelected && emotionList.includes('neutral')){
                        const emo = currentEmotion[emotionList.indexOf('neutral')]
                        const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                        tempEmotion.push(emos)
                        charemotions[currentChar.chaId] = tempEmotion
                        CharEmotion.set(charemotions)
                        emotionSelected = true
                    }
                } catch (error) {
                    throwError(language.errors.httpError + `${error}`)
                    clearOwnPendingSend()
                    return true
                }
            }
            
            clearOwnPendingSend()
            return true


        }
        else if(currentChar.viewScreen === 'imggen'){
            const imgTarget = getTarget()
            const msgs = imgTarget?.chat?.message ?? []
            let msgStr = ''
            for(let i = (msgs.length - 1);i>=0;i--){
                if(msgs[i].role === 'char'){
                    msgStr = `character: ${msgs[i].data.replace(/\n/g, ' ')} \n` + msgStr
                }
                else{
                    msgStr = `user: ${msgs[i].data.replace(/\n/g, ' ')} \n` + msgStr
                    break
                }
            }


            await stableDiff(imgTarget?.char ?? currentChar, msgStr)
        }
    }

    stageTimings.stage4Duration = Date.now() - stageTimings.stage4Start
    
    if(generationInfo.stageTiming) {
        generationInfo.stageTiming.stage1 = stageTimings.stage1Duration
        generationInfo.stageTiming.stage2 = stageTimings.stage2Duration
        generationInfo.stageTiming.stage3 = stageTimings.stage3Duration
        generationInfo.stageTiming.stage4 = stageTimings.stage4Duration
    }
    
    const finalTarget = getTarget()
    const finalMsgs = finalTarget?.chat?.message
    const lastMessageIndex = finalMsgs ? finalMsgs.length - 1 : -1
    if(finalMsgs && lastMessageIndex >= 0 && finalMsgs[lastMessageIndex].generationInfo) {
        finalMsgs[lastMessageIndex].generationInfo = generationInfo
    }

    clearOwnPendingSend()
    return true
    }
    finally {
        if (!arg.preview && !arg.previewPrompt) clearOwnPendingSend()
        if (get(generationStates).get(genKey)?.generationId === generationId) {
            endGeneration(genKey, { generationId })
        }
    }
}

function systemizeChat(chat:OpenAIChat[]){
    for(let i=0;i<chat.length;i++){
        if(chat[i].role === 'user' || chat[i].role === 'assistant'){
            const attr = chat[i].attr ?? []
            if(chat[i].name?.startsWith('example_')){
                chat[i].content = chat[i].name + ': ' + chat[i].content
            }
            else if(!attr.includes('nameAdded')){
                chat[i].content = chat[i].role + ': ' + chat[i].content
            }
            chat[i].role = 'system'
            delete chat[i].memo
            delete chat[i].name
        }
    }
    return chat
}
