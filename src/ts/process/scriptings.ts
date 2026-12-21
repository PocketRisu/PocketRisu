import { asBuffer } from 'src/ts/util';
import { getChatVar, getChatVarOf, getGlobalChatVar, setChatVar, setChatVarOf } from "../parser/chatVar.svelte";
import { hasher, type simpleCharacterArgument, risuChatParser } from "../parser/parser.svelte";
import { LuaEngine, LuaFactory } from "wasmoon";
import luaWasmUrl from "wasmoon/dist/glue.wasm?url";
import { getCurrentCharacter, getCurrentChat, getDatabase, type Chat, type character, type Message, type triggerscript } from "../storage/database.svelte";
import { get } from "svelte/store";
import { ReloadChatPointer, ReloadGUIPointer } from "../stores.svelte";
import { alertSelect, alertError, alertInput, alertNormal, alertConfirm } from "../alert";
import { HypaProcesser } from "./memory/hypamemory";
import { generateAIImage, type ImageGenerationOptions } from "./stableDiff";
import { isNAICharacterList } from "./naiCharacterPrompts";
import { writeInlayImage, getInlayAsset } from "./files/inlays";
import type { OpenAIChat, MultiModal } from "./index.svelte";
import { requestChatData, type StreamResponseChunk } from "./request/request";
import { v4 } from "uuid";
import { getModuleLorebooks, getModuleTriggers } from "./modules";
import { Mutex } from "../mutex";
import { tokenize } from "../tokenizer";
import { fetchNative, readImage } from "../globalApi.svelte";
import { loadLoreBookV3Prompt } from './lorebook.svelte';
import { resolveSendTarget, withSendContext, type ActiveSendContext } from './sendContext';
import { getPersonaPrompt, getUserName, getUserIcon } from '../util';
let luaFactory:LuaFactory
let ScriptingSafeIds = new Set<string>()
let ScriptingEditDisplayIds = new Set<string>()
let ScriptingLowLevelIds = new Set<string>()
let lastRequestResetTime = 0
let lastRequestsCount = 0

interface BasicScriptingEngineState {
    code?: string;
    mutex: Mutex;
    inUse?: number;
    char?: character | simpleCharacterArgument;
    chat?: Chat;
    sendContext?: ActiveSendContext;
    setVar?: (key:string, value:string) => boolean|void,
    getVar?: (key:string) => string,
    /**
     * Module that owns the currently running script, for per-module model
     * binding (db.moduleModelBindings). Engines are cached per `type:mode:scopeKey`,
     * and per-call state is re-assigned under `mutex.runExclusive`.
     */
    moduleId?: string,
}

interface LuaScriptingEngineState extends BasicScriptingEngineState {
    editListeners?: Set<string>;
    engine?: LuaEngine;
    type: 'lua';
}

interface PythonScriptingEngineState extends BasicScriptingEngineState {
    pyodide?: PyodideContext
    type: 'py';
}

type ScriptingEngineState = LuaScriptingEngineState | PythonScriptingEngineState;

const MAX_SCRIPTING_ENGINES = 16
let ScriptingEngines = new Map<string, ScriptingEngineState>()
let luaFactoryPromise: Promise<void> | null = null;
let pendingEngineCreations = new Map<string, Promise<ScriptingEngineState>>();

function getScriptChar(state: BasicScriptingEngineState): character | simpleCharacterArgument | undefined {
    if (state.sendContext) {
        const resolved = resolveSendTarget(state.sendContext)
        if (resolved) return resolved.char
    }
    const chaId = (state.char as character | undefined)?.chaId
    if (chaId) {
        const resolved = resolveSendTarget({ chaId, chatId: state.chat?.id })
        if (resolved) return resolved.char
    }
    return state.char ?? getCurrentCharacter()
}

function getScriptChat(state: BasicScriptingEngineState): Chat | undefined {
    if (state.sendContext) {
        const resolved = resolveSendTarget(state.sendContext)
        if (resolved) return resolved.chat
    }
    const chaId = (state.char as character | undefined)?.chaId
    if (chaId && state.chat?.id) {
        const resolved = resolveSendTarget({ chaId, chatId: state.chat.id })
        if (resolved) return resolved.chat
    }
    return state.chat ?? getCurrentChat()
}

export async function runScripted(code:string, arg:{
    char?:character|simpleCharacterArgument,
    chat?:Chat
    data?: string|OpenAIChat[],
    setVar?: (key:string, value:string) => boolean|void,
    getVar?: (key:string) => string,
    lowLevelAccess?: boolean,
    meta?: object,
    mode?: string,
    type?: 'lua'|'py',
    moduleId?: string,
    sendContext?: ActiveSendContext
}){
    const type: 'lua'|'py' = arg.type ?? 'lua'
    const char = arg.char ?? (arg.sendContext ? resolveSendTarget(arg.sendContext)?.char : undefined) ?? getCurrentCharacter()
    const data = arg.data ?? ''
    const setVar = arg.setVar ?? setChatVar
    const getVar = arg.getVar ?? getChatVar
    const meta = arg.meta ?? {}
    const mode = arg.mode ?? 'manual'

    let chat = arg.chat ?? (arg.sendContext ? resolveSendTarget(arg.sendContext)?.chat : undefined) ?? getCurrentChat()
    let stopSending = false
    let lowLevelAccess = arg.lowLevelAccess ?? false

    if(type === 'lua'){
        await ensureLuaFactory()
    }
    const scopeKey = arg.sendContext?.chaId ?? (char as character | undefined)?.chaId ?? 'global'
    let ScriptingEngineState = await getOrCreateEngineState(mode, type, scopeKey);

    return await ScriptingEngineState.mutex.runExclusive(async () => {
        ScriptingEngineState.inUse = (ScriptingEngineState.inUse ?? 0) + 1
        try {
        ScriptingEngineState.moduleId = arg.moduleId
        ScriptingEngineState.char = char
        ScriptingEngineState.chat = chat
        ScriptingEngineState.sendContext = arg.sendContext
        ScriptingEngineState.setVar = setVar
        ScriptingEngineState.getVar = getVar
        if (code !== ScriptingEngineState.code) {
            let declareAPI:(name: string, func:Function) => void

            if(ScriptingEngineState.type === 'lua'){
                console.log('Creating new Lua engine for mode:', mode)
                ScriptingEngineState.engine?.global.close()
                ScriptingEngineState.code = undefined
                ScriptingEngineState.engine = await luaFactory.createEngine({
                    injectObjects: true,
                    enableProxy: false,
                    functionTimeout: mode === 'editDisplay' ? 2000 : 5000,
                    traceAllocations: true,
                })
                const luaEngine = ScriptingEngineState.engine
                luaEngine.global.setMemoryMax(64 * 1024 * 1024)
                luaEngine.doStringSync(`
                    debug = nil
                    io = nil
                    dofile = nil
                    loadfile = nil
                    if package then
                        package.loaded.debug = nil
                        package.loaded.io = nil
                        package.loadlib = nil
                    end
                    if os then
                        os = { clock = os.clock, date = os.date, difftime = os.difftime, time = os.time }
                        if package and package.loaded then
                            package.loaded.os = os
                        end
                    end
                `)
                const editListeners = new Set<string>()
                ScriptingEngineState.editListeners = editListeners
                luaEngine.global.set('__registerEditListener', (eventType: string) => {
                    editListeners.add(eventType)
                })
                declareAPI = (name:string, func:Function) => {
                    luaEngine.global.set(name, func)
                }
            }
            if(ScriptingEngineState.type === 'py'){
                console.log('Creating new Pyodide context for mode:', mode)
                ScriptingEngineState.pyodide?.close()
                ScriptingEngineState.pyodide = new PyodideContext()
                declareAPI = (name:string, func:Function) => {
                    ScriptingEngineState.pyodide?.declareAPI(name, func as any)
                }
            }
            declareAPI('getChatVar', (id:string,key:string) => {
                return ScriptingEngineState.getVar(key)
            })
            declareAPI('setChatVar', (id:string,key:string, value:string) => {
                if(!ScriptingSafeIds.has(id) && !ScriptingEditDisplayIds.has(id)){
                    return
                }
                ScriptingEngineState.setVar(key, value)
            })
            declareAPI('setChatVarChanged', (id:string,key:string, value:string) => {
                if(!ScriptingSafeIds.has(id) && !ScriptingEditDisplayIds.has(id)){
                    return
                }
                if(ScriptingEngineState.setVar(key, value) === true){
                    return true
                }
            })
            declareAPI('getGlobalVar', (id:string, key:string) => {
                return getGlobalChatVar(key)
            })
            declareAPI('stopChat', (id:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                stopSending = true
            })
            declareAPI('alertError', (id:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                alertError(value)
            })
            declareAPI('alertNormal', (id:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                alertNormal(value)
            })
            declareAPI('alertInput', (id:string, value:string, defaultValue?:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                return alertInput(value, undefined, defaultValue)
            })
            declareAPI('alertSelect', (id:string, value:string[]) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                return alertSelect(value)
            })
            declareAPI('alertConfirm', (id:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                return alertConfirm(value).then(res => res ? true : false)
            })

            const hasReadAccess = (id: string) => ScriptingSafeIds.has(id) || ScriptingEditDisplayIds.has(id)

            declareAPI('getChatMain', (id:string, index:number) => {
                if(!hasReadAccess(id)){
                    return JSON.stringify(null)
                }
                const chat = ScriptingEngineState.chat.message.at(index)
                if(!chat){
                    return JSON.stringify(null)
                }
                const data = {
                    role: chat.role,
                    data: chat.data,
                    time: chat.time ?? 0,
                    chatId: chat.chatId
                }
                return JSON.stringify(data)
            })

            declareAPI('getChatData', (id:string, index:number) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                const chat = ScriptingEngineState.chat.message.at(index)
                return chat?.data ?? ''
            })

            declareAPI('getChatRole', (id:string, index:number) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                const chat = ScriptingEngineState.chat.message.at(index)
                return chat?.role ?? ''
            })

            declareAPI('getRecentChatsMain', (id:string, count:number) => {
                if(!hasReadAccess(id)){
                    return JSON.stringify([])
                }
                const chats = ScriptingEngineState.chat.message
                const safeCount = Math.max(0, Math.floor(count || 0))
                const start = Math.max(0, chats.length - safeCount)
                return JSON.stringify(chats.slice(start).map((v) => ({
                    role: v.role,
                    data: v.data,
                    time: v.time ?? 0,
                    chatId: v.chatId,
                })))
            })

            declareAPI('setChat', (id:string, index:number, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const message = ScriptingEngineState.chat.message?.at(index)
                if(message){
                    message.data = value ?? ''
                }
            })
            declareAPI('setChatRole', (id:string, index:number, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const message = ScriptingEngineState.chat.message?.at(index)
                if(message){
                    message.role = value === 'user' ? 'user' : 'char'
                }
            })
            declareAPI('cutChat', (id:string, start:number, end:number) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                ScriptingEngineState.chat.message = ScriptingEngineState.chat.message.slice(start,end)
            })
            declareAPI('removeChat', (id:string, index:number) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                ScriptingEngineState.chat.message.splice(index, 1)
            })
            declareAPI('addChat', (id:string, role:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                let roleData:'user'|'char' = role === 'user' ? 'user' : 'char'
                ScriptingEngineState.chat.message.push({role: roleData, data: value ?? ''})
            })
            declareAPI('insertChat', (id:string, index:number, role:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                let roleData:'user'|'char' = role === 'user' ? 'user' : 'char'
                ScriptingEngineState.chat.message.splice(index, 0, {role: roleData, data: value ?? ''})
            })

            declareAPI('getTokens', async (id:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                return await tokenize(value)
            })

            declareAPI('getChatLength', (id:string) => {
                if(!hasReadAccess(id)){
                    return 0
                }
                return ScriptingEngineState.chat.message.length
            })

            declareAPI('getFullChatMain', (id:string) => {
                if(!hasReadAccess(id)){
                    return JSON.stringify([])
                }
                const data = JSON.stringify(ScriptingEngineState.chat.message.map((v) => {
                    return {
                        role: v.role,
                        data: v.data,
                        time: v.time ?? 0,
                        chatId: v.chatId
                    }
                }))
                return data
            })

            declareAPI('sleep', (id:string, time:number) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                return new Promise((resolve) => {
                    setTimeout(() => {
                        resolve(true)
                    }, time)
                })
            })

            declareAPI('cbs', (value) => {
                const targetChar = getScriptChar(ScriptingEngineState)
                return withSendContext(ScriptingEngineState.sendContext, () => risuChatParser(value, { chara: targetChar?.type === 'character' ? targetChar : undefined }))
            })
            
            declareAPI('setFullChatMain', (id:string, value:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const realValue = JSON.parse(value)
                const previousMessages = ScriptingEngineState.chat.message
                // Messages are matched by chatId (upstream 61398d48a), so a script
                // that reorders, inserts or deletes keeps each message's metadata.
                // Scripts that rebuild the table as {role, data} without chatId
                // kept their metadata by position before (86f2fe41f); that is kept
                // only while the length is unchanged, since after an insert or a
                // delete a position no longer names the same message.
                const byChatId = new Map<string, Message>()
                for(const message of previousMessages){
                    if(message.chatId){
                        byChatId.set(message.chatId, message)
                    }
                }
                const claimed = new Set<Message>()
                const matched = realValue.map((v) => {
                    const original = v?.chatId ? byChatId.get(v.chatId) : undefined
                    if(!original || claimed.has(original)){
                        return undefined
                    }
                    claimed.add(original)
                    return original
                })
                const sameLength = realValue.length === previousMessages.length

                ScriptingEngineState.chat.message = realValue.map((v, index) => {
                    const role:'user'|'char' = v.role === 'user' ? 'user' : 'char'
                    const data = v.data ?? ''
                    let original = matched[index]
                    if(!original && sameLength && !v?.chatId){
                        const candidate = previousMessages[index]
                        if(candidate && !claimed.has(candidate)){
                            claimed.add(candidate)
                            original = candidate
                        }
                    }
                    if(!original){
                        return { role, data }
                    }
                    original.role = role
                    original.data = data
                    return original
                })
            })

            declareAPI('logMain', (value:string) => {
                console.log(JSON.parse(value))
            })

            declareAPI('reloadDisplay', (id:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                ReloadGUIPointer.set(get(ReloadGUIPointer) + 1)
            })

            declareAPI('reloadChat', (id: string, index: number) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                ReloadChatPointer.update((v) => {
                    v[index] = (v[index] ?? 0) + 1
                    return v
                })
            })

            //Low Level Access
            declareAPI('similarity', async (id:string, source:string, value:string[]) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }
                const processer = new HypaProcesser()
                await processer.addText(value)
                return await processer.similaritySearch(source)
            })

            declareAPI('request', async (id:string, url:string) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }

                if(lastRequestResetTime + 60000 < Date.now()){
                    lastRequestsCount = 0
                    lastRequestResetTime = Date.now()
                }
                
                if(lastRequestsCount > 5){
                    return JSON.stringify({
                        status: 429,
                        data: 'Too many requests. you can request 5 times per minute'
                    })
                }

                lastRequestsCount++

                try {
                    //for security and other reasons, only get request in 120 char is allowed
                    if(url.length > 120){
                        return JSON.stringify({
                            status: 413,
                            data: 'URL to large. max is 120 characters'
                        })
                    }

                    let parsedUrl: URL
                    try {
                        parsedUrl = new URL(url)
                    } catch {
                        return JSON.stringify({
                            status: 400,
                            data: "Invalid URL"
                        })
                    }

                    if(parsedUrl.protocol !== 'https:'){
                        return JSON.stringify({
                            status: 400,
                            data: "Only https requests are allowed"
                        })
                    }

                    const hostname = parsedUrl.hostname.toLowerCase().replace(/\.+$/, '')
                    const cleanHost = hostname.startsWith('[') && hostname.endsWith(']') ? hostname.slice(1, -1) : hostname
                    if(typeof location !== 'undefined' && parsedUrl.origin === location.origin){
                        return JSON.stringify({
                            status: 400,
                            data: "request to " + url + ' is not allowed'
                        })
                    }
                    if(
                        cleanHost.startsWith('169.254.')
                        || cleanHost.startsWith('fe80:')
                        || cleanHost.startsWith('::ffff:169.254.')
                        || cleanHost.startsWith('::ffff:a9fe:')
                    ){
                        return JSON.stringify({
                            status: 400,
                            data: "request to " + url + ' is not allowed'
                        })
                    }

                    const bannedURL = [
                        "realm.risuai.net",
                        "risuai.net",
                        "risuai.xyz",
                        "sionyw.com"
                    ]

                    for(const bhost of bannedURL){
                        if(cleanHost === bhost || cleanHost.endsWith('.' + bhost)){
                            return JSON.stringify({
                                status: 400,
                                data: "request to " + url + ' is not allowed'
                            })
                        }
                    }

                    //browser fetch
                    const d = await fetchNative(url, {
                        method: "GET",
                        omitCredentials: true
                    })
                    const text = await d.text()
                    return JSON.stringify({
                        status: d.status,
                        data: text
                    })

                } catch (error) {
                    return JSON.stringify({
                        status: 400,
                        data: 'internal error'
                    })
                }
            })

            declareAPI('generateImage', async (id: string, value: string, negValue: string = '', options?: ImageGenerationOptions & { name?: string }) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }
                const orientation = options?.orientation
                if(orientation !== undefined && orientation !== 'landscape' && orientation !== 'portrait'){
                    return 'Error: Image orientation must be landscape or portrait, received ' + orientation
                }
                if(!isNAICharacterList(options?.characters)){
                    return 'Error: Image characters must be a list with no gaps or named keys'
                }

                try {
                    const gen = await generateAIImage(value, char as character, negValue, 'inlay', options)
                    if(!gen){
                        return 'Error: Image generation failed'
                    }

                    const imgHTML = new Image()
                    imgHTML.src = gen

                    const name = typeof options?.name === 'string' && options.name ? options.name : undefined
                    const inlay = await writeInlayImage(imgHTML, { name })
                    return `{{inlay::${inlay}}}`
                } catch (error) {
                    // Keep failures inside the script instead of aborting the whole run
                    console.error('Error in generateImage:', error)
                    return 'Error: Image generation failed'
                }
            })

            declareAPI('getCharacterImageMain', async (id:string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                try {
                    const targetChar = getScriptChar(ScriptingEngineState)
                    const character = targetChar && targetChar.type === 'character' ? targetChar : undefined
                    
                    if (!character || !character.image) {
                        return ''
                    }
                    
                    const img = await readImage(character.image)
                    const imgObj = new Image()
                    const extention = character.image.split('.').at(-1)
                    const src = URL.createObjectURL(new Blob([asBuffer(img)], {type: `image/${extention}`}))

                    imgObj.src = src
                    const imgid = await (async () => {
                        try {
                            return await writeInlayImage(imgObj, { name: character.image, ext: extention, id: character.image})
                        } finally {
                            URL.revokeObjectURL(src)
                        }
                    })()

                    if (imgid) {
                        return `{{inlayed::${imgid}}}`
                    }
                    console.warn('Failed to create character image inlay')
                    return ''
                } catch (error) {
                    console.error('Error in getCharacterImageMain:', error)
                    return ''
                }
            })

            declareAPI('getPersonaImageMain', async (id:string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                try {
                    const icon = withSendContext(ScriptingEngineState.sendContext, () => getUserIcon())

                    if(!icon) {
                        return ''
                    }

                    const img = await readImage(icon)
                    const imgObj = new Image()
                    const extention = icon.split('.').at(-1)
                    const src = URL.createObjectURL(new Blob([asBuffer(img)], {type: `image/${extention}`}))

                    imgObj.src = src
                    const imgid = await (async () => {
                        try {
                            return await writeInlayImage(imgObj, { name: icon, ext: extention, id: icon})
                        } finally {
                            URL.revokeObjectURL(src)
                        }
                    })()

                    if (imgid) {
                        return `{{inlayed::${imgid}}}`
                    }
                    
                    console.warn('Failed to create character image inlay')
                    return ''
                } catch (error) {
                    console.error('Error in getCharacterImageMain:', error)
                    return ''
                }
            })

            declareAPI('hash', async (id:string, value:string) => {
                return await hasher(new TextEncoder().encode(value))
            })

            const parseLuaOptions = (optionsStr?: string) => {
                if (!optionsStr) {
                    return {};
                }
                try {
                    const parsed = JSON.parse(optionsStr);
                    return parsed && typeof parsed === 'object' ? parsed : {};
                } catch {
                    return {};
                }
            };

            const collectLuaStreamText = async (stream: ReadableStream<StreamResponseChunk>) => {
                const reader = stream.getReader();
                let text = '';
                try {
                    while (true) {
                        const { done, value } = await reader.read();
                        if (done) break;
                        if (value && typeof value['0'] === 'string') {
                            text = value['0'];
                        }
                    }
                } finally {
                    reader.releaseLock();
                }
                return text;
            };

            declareAPI('LLMMain', async (id:string, promptStr:string, useMultimodal: boolean = false, optionsStr?: string) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }
                let prompt:{
                    role: string,
                    content: string
                }[] = JSON.parse(promptStr)
                let promptbody:OpenAIChat[] = prompt.map((dict) => {
                    let role:'system'|'user'|'assistant' = 'assistant'
                    switch(dict['role']){
                        case 'system':
                        case 'sys':
                            role = 'system'
                            break
                        case 'user':
                            role = 'user'
                            break
                        case 'assistant':
                        case 'bot':
                        case 'char':{
                            role = 'assistant'
                            break
                        }
                    }

                    return {
                        content: dict['content'] ?? '',
                        role: role,
                    }
                })

                if(useMultimodal) {
                    for(const msg of promptbody) {
                        const inlays:string[] = []
                        msg.content = msg.content.replace(/\{\{(inlay|inlayed|inlayeddata)::([^\r\n{}]+)\}\}/g, (
                            match: string,
                            p1: string,
                            p2: string
                        ) => {
                            if(msg.role === 'assistant') {
                                if(p2 && p1 === 'inlayeddata') {
                                    inlays.push(p2)
                                }
                            }
                            else {
                                if(p2) {
                                    inlays.push(p2)
                                }
                            }
                            return ''
                        })
                        
                        const multimodals: MultiModal[] = []
                        for(const inlay of inlays) {
                            const inlayData = await getInlayAsset(inlay)
                            multimodals.push({
                                type: inlayData?.type,
                                base64: inlayData?.data,
                                width: inlayData?.width,
                                height: inlayData?.height
                            })
                        }

                        msg.multimodals = multimodals.length > 0 ? multimodals : undefined
                    }
                }

                const options = parseLuaOptions(optionsStr) as { streaming?: boolean }
                const targetChar = getScriptChar(ScriptingEngineState)
                const result = await requestChatData({
                    formated: promptbody,
                    bias: {},
                    currentChar: targetChar?.type === 'character' ? targetChar : undefined,
                    targetChat: getScriptChat(ScriptingEngineState),
                    sendContext: ScriptingEngineState.sendContext,
                    useStreaming: options.streaming === true,
                    forceStreaming: options.streaming === true,
                    noMultiGen: true,
                    moduleId: ScriptingEngineState.moduleId,
                }, 'model')

                if(result.type === 'fail'){
                    return JSON.stringify({
                        success: false,
                        result: 'Error: ' + result.result
                    })
                }

                if(result.type === 'streaming'){
                    try {
                        return JSON.stringify({
                            success: true,
                            result: await collectLuaStreamText(result.result)
                        })
                    } catch (error) {
                        return JSON.stringify({
                            success: false,
                            result: 'Error: ' + error
                        })
                    }
                }

                if(result.type === 'multiline'){
                    return JSON.stringify({
                        success: false,
                        result: result.result
                    })
                }

                return JSON.stringify({
                    success: true,
                    result: result.result
                })
            })

            declareAPI('simpleLLM', async (id:string, prompt:string) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }
                const targetChar = getScriptChar(ScriptingEngineState)
                const result = await requestChatData({
                    formated: [{
                        role: 'user',
                        content: prompt
                    }],
                    bias: {},
                    currentChar: targetChar?.type === 'character' ? targetChar : undefined,
                    targetChat: getScriptChat(ScriptingEngineState),
                    sendContext: ScriptingEngineState.sendContext,
                    useStreaming: false,
                    noMultiGen: true,
                    moduleId: ScriptingEngineState.moduleId,
                }, 'model')

                if(result.type === 'fail'){
                    return {
                        success: false,
                        result: 'Error: ' + result.result
                    }
                }

                if(result.type === 'streaming' || result.type === 'multiline'){
                    return {
                        success: false,
                        result: result.result
                    }
                }

                return {
                    success: true,
                    result: result.result
                }
            })
            
            declareAPI('getName', (id:string) => {
                const char = getScriptChar(ScriptingEngineState)
                return char && char.type === 'character' ? char.name : ''
            })

            declareAPI('setName', (id:string, name:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const char = getScriptChar(ScriptingEngineState)
                if(!char || char.type !== 'character'){
                    return
                }
                if(typeof name !== 'string'){
                    throw('Invalid data type')
                }
                char.name = name
            })

            declareAPI('getDescription', (id:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const char = getScriptChar(ScriptingEngineState)
                return char && char.type === 'character' ? char.desc : ''
            })

            declareAPI('setDescription', (id:string, desc:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const char = getScriptChar(ScriptingEngineState)
                if(!char || char.type !== 'character'){
                    return
                }
                if(typeof desc !== 'string'){
                    throw('Invalid data type')
                }
                char.desc = desc
            })

            declareAPI('getCharacterFirstMessage', (id:string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                const char = getScriptChar(ScriptingEngineState)
                return char && char.type === 'character' ? char.firstMessage : ''
            })

            declareAPI('setCharacterFirstMessage', (id:string, data:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const char = getScriptChar(ScriptingEngineState)
                if(!char || char.type !== 'character'){
                    return false
                }
                if(typeof data !== 'string'){
                    return false
                }
                char.firstMessage = data
                return true
            })

            declareAPI('getPersonaName', (id:string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                return withSendContext(ScriptingEngineState.sendContext, () => getUserName())
            })

            declareAPI('getPersonaDescription', (id:string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                const char = getScriptChar(ScriptingEngineState)
                return withSendContext(ScriptingEngineState.sendContext, () => risuChatParser(getPersonaPrompt(), { chara: char?.type === 'character' ? char : undefined }))
            })

            declareAPI('getAuthorsNote', (id:string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                return getScriptChat(ScriptingEngineState)?.note ?? ''
            })

            declareAPI('getBackgroundEmbedding', (id:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const char = getScriptChar(ScriptingEngineState)
                return char && char.type === 'character' ? char.backgroundHTML : ''
            })

            declareAPI('setBackgroundEmbedding', (id:string, data:string) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }
                const char = getScriptChar(ScriptingEngineState)
                if(!char || char.type !== 'character'){
                    return false
                }
                if(typeof data !== 'string'){
                    return false
                }
                char.backgroundHTML = data
                return true
            })

            // Lore books
            declareAPI('getLoreBooksMain', (id:string, search:string) => {
                if(!hasReadAccess(id)){
                    return JSON.stringify([])
                }
                const selectedChar = getScriptChar(ScriptingEngineState)
                if (!selectedChar || selectedChar.type !== 'character') {
                    return
                }

                const loreSources = [
                    getScriptChat(ScriptingEngineState)?.localLore ?? [],
                    selectedChar.globalLore,
                    withSendContext(ScriptingEngineState.sendContext, () => getModuleLorebooks())
                ]

                const found = []
                for (const source of loreSources) {
                    for (const b of source) {
                        if (b.comment === search) {
                            found.push({ ...b, content: withSendContext(ScriptingEngineState.sendContext, () => risuChatParser(b.content, { chara: selectedChar })) })
                        }
                    }
                }

                return JSON.stringify(found)
            })

            type upsertLoreBookOptions = {
                alwaysActive?: boolean
                insertOrder?: number
                key?: string
                secondKey?: string
                regex?: boolean
            }

            declareAPI('upsertLocalLoreBook', (id:string, name:string, content:string, options:upsertLoreBookOptions) => {
                if(!ScriptingSafeIds.has(id)){
                    return
                }

                const targetChar = getScriptChar(ScriptingEngineState)
                if (!targetChar || targetChar.type !== 'character') {
                    return
                }

                const {
                    alwaysActive = false,
                    insertOrder = 100,
                    key = '',
                    regex = false,
                    secondKey = '',
                } = options

                const currentChat = getScriptChat(ScriptingEngineState)
                if (!currentChat) {
                    return
                }

                const newLocalLoreBooks = (currentChat.localLore ?? []).filter((book) => book.comment !== name)
                newLocalLoreBooks.push({
                    alwaysActive,
                    comment: name,
                    content: content,
                    insertorder: insertOrder,
                    mode: 'normal',
                    key,
                    secondkey: secondKey,
                    selective: !!secondKey,
                    useRegex: regex,
                })
                currentChat.localLore = newLocalLoreBooks
            })

            declareAPI('loadLoreBooksMain', async (id:string, reserve:number) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }

                const db = getDatabase()
                const selectedChar = getScriptChar(ScriptingEngineState)

                if (!selectedChar || selectedChar.type !== 'character') {
                    return
                }

                const fullLoreBooks = (await loadLoreBookV3Prompt(ScriptingEngineState.sendContext)).actives
                const maxContext = db.maxContext - reserve
                if (maxContext < 0) {
                    return JSON.stringify([])
                }

                let totalTokens = 0
                const loreBooks = []

                for (const book of fullLoreBooks) {
                    const parsed = withSendContext(ScriptingEngineState.sendContext, () => risuChatParser(book.prompt, { chara: selectedChar })).trim()
                    if (parsed.length === 0) {
                        continue
                    }

                    const tokens = await tokenize(parsed)

                    if (totalTokens + tokens > maxContext) {
                        break
                    }
                    totalTokens += tokens
                    loreBooks.push({
                        data: parsed,
                        role: book.role === 'assistant' ? 'char' : book.role,
                    })
                }

                return JSON.stringify(loreBooks)
            })

            declareAPI('axLLMMain', async (id:string, promptStr:string, useMultimodal: boolean = false, optionsStr?: string) => {
                if(!ScriptingLowLevelIds.has(id)){
                    return
                }
                let prompt:{
                    role: string,
                    content: string
                }[] = JSON.parse(promptStr)
                let promptbody:OpenAIChat[] = prompt.map((dict) => {
                    let role:'system'|'user'|'assistant' = 'assistant'
                    switch(dict['role']){
                        case 'system':
                        case 'sys':
                            role = 'system'
                            break
                        case 'user':
                            role = 'user'
                            break
                        case 'assistant':
                        case 'bot':
                        case 'char':{
                            role = 'assistant'
                            break
                        }
                    }

                    return {
                        content: dict['content'] ?? '',
                        role: role,
                    }
                })

                if(useMultimodal) {
                    for(const msg of promptbody) {
                        const inlays:string[] = []
                        msg.content = msg.content.replace(/\{\{(inlay|inlayed|inlayeddata)::([^\r\n{}]+)\}\}/g, (
                            match: string,
                            p1: string,
                            p2: string
                        ) => {
                            if(msg.role === 'assistant') {
                                if(p2 && p1 === 'inlayeddata') {
                                    inlays.push(p2)
                                }
                            }
                            else {
                                if(p2) {
                                    inlays.push(p2)
                                }
                            }
                            return ''
                        })
                        
                        const multimodals: MultiModal[] = []
                        for(const inlay of inlays) {
                            const inlayData = await getInlayAsset(inlay)
                            multimodals.push({
                                type: inlayData?.type,
                                base64: inlayData?.data,
                                width: inlayData?.width,
                                height: inlayData?.height
                            })
                        }

                        msg.multimodals = multimodals.length > 0 ? multimodals : undefined
                    }
                }

                const options = parseLuaOptions(optionsStr) as { mode?: string, streaming?: boolean }
                const modes = new Set(['emotion', 'memory', 'otherAx', 'submodel', 'translate'])
                const mode = options.mode ?? 'otherAx'
                if (!modes.has(mode)) {
                    return JSON.stringify({
                        result: 'Error: Invalid axLLM mode: ' + mode,
                        success: false
                    })
                }
                const targetChar = getScriptChar(ScriptingEngineState)
                const result = await requestChatData({
                    formated: promptbody,
                    bias: {},
                    currentChar: targetChar?.type === 'character' ? targetChar : undefined,
                    targetChat: getScriptChat(ScriptingEngineState),
                    sendContext: ScriptingEngineState.sendContext,
                    useStreaming: options.streaming === true,
                    forceStreaming: options.streaming === true,
                    noMultiGen: true,
                    moduleId: ScriptingEngineState.moduleId,
                }, mode as 'emotion' | 'memory' | 'otherAx' | 'submodel' | 'translate')

                if(result.type === 'fail'){
                    return JSON.stringify({
                        success: false,
                        result: 'Error: ' + result.result
                    })
                }

                if(result.type === 'streaming'){
                    try {
                        return JSON.stringify({
                            success: true,
                            result: await collectLuaStreamText(result.result)
                        })
                    } catch (error) {
                        return JSON.stringify({
                            success: false,
                            result: 'Error: ' + error
                        })
                    }
                }

                if(result.type === 'multiline'){
                    return JSON.stringify({
                        success: false,
                        result: result.result
                    })
                }

                return JSON.stringify({
                    success: true,
                    result: result.result
                })
            })

            declareAPI('getCharacterLastMessage', (id: string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                const chat = getScriptChat(ScriptingEngineState)
                if (!chat) {
                    return ''
                }

                const selchar = getScriptChar(ScriptingEngineState)

                let pointer = chat.message.length - 1
                while (pointer >= 0) {
                    if (chat.message[pointer].role === 'char') {
                        const messageData = chat.message[pointer].data
                        return messageData
                    }
                    pointer--
                }

                return selchar && selchar.type === 'character' ? selchar.firstMessage : ''
            })

            declareAPI('getUserLastMessage', (id: string) => {
                if(!hasReadAccess(id)){
                    return ''
                }
                const chat = getScriptChat(ScriptingEngineState)
                if (!chat) {
                    return ''
                }

                let pointer = chat.message.length - 1
                while (pointer >= 0) {
                    if (chat.message[pointer].role === 'user') {
                        const messageData = chat.message[pointer].data
                        return messageData
                    }
                    pointer--
                }
                return ''
            })

            if(ScriptingEngineState.type === 'lua'){
                const global = ScriptingEngineState.engine.global
                const thread = global.newThread()
                const index = global.getTop()
                try {
                    thread.loadString(luaCodeWrapper(code))
                    await thread.run(0, { timeout: 2000 })
                } finally {
                    global.remove(index)
                }
            }
            if(ScriptingEngineState.type === 'py'){
                await ScriptingEngineState.pyodide?.init(code)
            }
            ScriptingEngineState.code = code
        }
        let accessKey = v4()
        if(mode === 'editDisplay'){
            ScriptingEditDisplayIds.add(accessKey)
        }
        else{
            ScriptingSafeIds.add(accessKey)
            if(lowLevelAccess){
                ScriptingLowLevelIds.add(accessKey)
            }
        }
        let res:any
        try {
        if(ScriptingEngineState.type === 'lua'){
            const luaEngine = ScriptingEngineState.engine
            try {
                switch(mode){
                    case 'input':{
                        const func = luaEngine.global.get('onInput')
                        if(func){
                            res = await func(accessKey)
                        }
                        break
                    }
                    case 'output':{
                        const func = luaEngine.global.get('onOutput')
                        if(func){
                            res = await func(accessKey)
                        }
                        break
                    }
                    case 'start':{
                        const func = luaEngine.global.get('onStart')
                        if(func){
                            res = await func(accessKey)
                        }
                        break
                    }
                    case 'onButtonClick':{
                        const func = luaEngine.global.get('onButtonClick')
                        if(func){
                            res = await func(accessKey, data)
                        }
                        break
                    }
                    case 'onFormSubmit':{
                        const func = luaEngine.global.get('onFormSubmit')
                        if(func){
                            res = await func(accessKey, data, JSON.stringify(meta))
                        }
                        break
                    }
                    case 'editRequest':
                    case 'editDisplay':
                    case 'editInput':
                    case 'editOutput':{
                        if (!ScriptingEngineState.editListeners?.has(mode)) {
                            res = data
                            break
                        }
                        const func = luaEngine.global.get('callListenMain')
                        if(func){
                            // editDisplay receives and returns raw strings.
                            const directString = mode === 'editDisplay'
                            const value = directString ? data : JSON.stringify(data)
                            const serializedMeta = JSON.stringify(meta)

                            res = await func(mode, accessKey, value, serializedMeta)
                            if (!directString) {
                                res = JSON.parse(res)
                            }
                        }
                        break
                    }
                    default:{
                        const func = luaEngine.global.get(mode)
                        if(func){
                            res = await func(accessKey)
                        }
                        break
                    }
                }   
                if(res === false){
                    stopSending = true
                }
            } catch (error) {
                console.error(error)
            }
        }
        if(ScriptingEngineState.type === 'py'){
            switch(mode){
                case 'input':{
                    res = await ScriptingEngineState.pyodide?.python(`onInput('${accessKey}')`)
                    break
                }
                case 'output':{
                    res = await ScriptingEngineState.pyodide?.python(`onOutput('${accessKey}')`)
                    break
                }
                case 'start':{
                    res = await ScriptingEngineState.pyodide?.python(`onStart('${accessKey}')`)
                    break
                }
                case 'onButtonClick':{
                    res = await ScriptingEngineState.pyodide?.python(`onButtonClick('${accessKey}', '${data as string}')`)
                    break
                }
                case 'editRequest':
                case 'editDisplay':
                case 'editInput':
                case 'editOutput':{
                    res = await ScriptingEngineState.pyodide?.python(`callListenMain('${mode}', '${accessKey}', '${JSON.stringify(data)}', '${JSON.stringify(meta)}')`)
                    res = JSON.parse(res)
                    break
                }
                default:{
                    res = await ScriptingEngineState.pyodide?.python(`${mode}('${accessKey}')`)
                    break
                }
            }
        }
        } finally {
            ScriptingSafeIds.delete(accessKey)
            ScriptingEditDisplayIds.delete(accessKey)
            ScriptingLowLevelIds.delete(accessKey)
        }
        chat = ScriptingEngineState.chat

        return {
            stopSending, chat, res
        }
        } finally {
            ScriptingEngineState.inUse = Math.max(0, (ScriptingEngineState.inUse ?? 1) - 1)
        }
    })
}

async function makeLuaFactory(){
    const nodeRuntime = typeof process === 'object' && !!process.versions?.node
    const _luaFactory = new LuaFactory(nodeRuntime ? undefined : luaWasmUrl)
    async function mountFile(name:string){
        let code = ''
        for(let i = 0; i < 3; i++){
            try {
                const res = await fetch('/lua/' + name)
                if(res.status >= 200 && res.status < 300){
                    code = await res.text()
                    break
                }
            } catch (error) {}
        }
        await _luaFactory.mountFile(name,code)
    }

    await mountFile('json.lua')
    luaFactory = _luaFactory
}

async function ensureLuaFactory() {
    if (luaFactory) return;
    
    if (luaFactoryPromise) {
        try {
            await luaFactoryPromise;
        } catch (error) {
            luaFactoryPromise = null;
        }
        return;
    }

    try {
        luaFactoryPromise = makeLuaFactory();
        await luaFactoryPromise;
    } finally {
        luaFactoryPromise = null;
    }
}

async function getOrCreateEngineState(
    mode: string,
    type: 'lua'|'py',
    scopeKey: string = 'global',
): Promise<ScriptingEngineState> {
    const key = `${type}:${mode}:${scopeKey}`
    let engineState = ScriptingEngines.get(key);
    if (engineState) {
        // Refresh LRU insertion order
        ScriptingEngines.delete(key);
        ScriptingEngines.set(key, engineState);
        return engineState;
    }
    
    let pendingCreation = pendingEngineCreations.get(key);
    if (pendingCreation) {
        return pendingCreation;
    }
    
    const creationPromise = (() => {
        if (ScriptingEngines.size >= MAX_SCRIPTING_ENGINES) {
            for (const [oldKey, oldState] of ScriptingEngines) {
                if ((oldState.inUse ?? 0) === 0) {
                    if (oldState.type === 'lua') {
                        oldState.engine?.global.close();
                    } else {
                        oldState.pyodide?.close();
                    }
                    ScriptingEngines.delete(oldKey);
                    break;
                }
            }
        }

        const engineState: ScriptingEngineState = {
            mutex: new Mutex(),
            type: type,
        };
        ScriptingEngines.set(key, engineState);

        pendingEngineCreations.delete(key);

        return Promise.resolve(engineState);
    })();
    
    pendingEngineCreations.set(key, creationPromise);
    
    return creationPromise;
}

function luaCodeWrapper(code:string){
    return `
json = require 'json'

function getChat(id, index)
    return json.decode(getChatMain(id, index))
end

function getFullChat(id)
    return json.decode(getFullChatMain(id))
end

function getRecentChats(id, count)
    return json.decode(getRecentChatsMain(id, count))
end

function setFullChat(id, value)
    setFullChatMain(id, json.encode(value))
end

function log(value)
    logMain(json.encode(value))
end

function getLoreBooks(id, search)
    return json.decode(getLoreBooksMain(id, search))
end


function loadLoreBooks(id)
    return json.decode(loadLoreBooksMain(id):await())
end

function LLM(id, prompt, useMultimodal, options)
    useMultimodal = useMultimodal or false
    options = options or {}
    return json.decode(LLMMain(id, json.encode(prompt), useMultimodal, json.encode(options)):await())
end

function axLLM(id, prompt, useMultimodal, options)
    useMultimodal = useMultimodal or false
    options = options or {}
    return json.decode(axLLMMain(id, json.encode(prompt), useMultimodal, json.encode(options)):await())
end

function getCharacterImage(id)
    return getCharacterImageMain(id):await()
end

function getPersonaImage(id)
    return getPersonaImageMain(id):await()
end

local editRequestFuncs = {}
local editDisplayFuncs = {}
local editInputFuncs = {}
local editOutputFuncs = {}

function listenEdit(type, func)
    if type == 'editRequest' then
        editRequestFuncs[#editRequestFuncs + 1] = func
        __registerEditListener(type)
        return
    end

    if type == 'editDisplay' then
        editDisplayFuncs[#editDisplayFuncs + 1] = func
        __registerEditListener(type)
        return
    end

    if type == 'editInput' then
        editInputFuncs[#editInputFuncs + 1] = func
        __registerEditListener(type)
        return
    end

    if type == 'editOutput' then
        editOutputFuncs[#editOutputFuncs + 1] = func
        __registerEditListener(type)
        return
    end

    throw('Invalid type')
end

function getState(id, name)
    local escapedName = "__"..name
    return json.decode(getChatVar(id, escapedName))
end

function setState(id, name, value)
    local escapedName = "__"..name
    setChatVar(id, escapedName, json.encode(value))
end

function setStateChanged(id, name, value)
    local escapedName = "__"..name
    return setChatVarChanged(id, escapedName, json.encode(value))
end

function async(callback)
    return function(...)
        local co = coroutine.create(callback)
        local safe, result = coroutine.resume(co, ...)

        return Promise.create(function(resolve, reject)
            local checkresult
            local step = function()
                if coroutine.status(co) == "dead" then
                    local send = safe and resolve or reject
                    return send(result)
                end

                safe, result = coroutine.resume(co)
                checkresult()
            end

            checkresult = function()
                if safe and result == Promise.resolve(result) then
                    result:finally(step):catch(reject)
                else
                    step()
                end
            end

            checkresult()
        end)
    end
end

callListenMain = async(function(eventType, id, value, meta)
    local realValue = value
    local realMeta = json.decode(meta)

    if eventType == 'editDisplay' then
        local realValue = value
        for _, func in ipairs(editDisplayFuncs) do
            local output = func(id, realValue, realMeta)
            local outputType = type(output)
            if outputType == 'string' then
                realValue = output
            else
                print('Error: Lua editDisplay must return a string, received ' .. outputType)
            end
        end
        return realValue
    end

    realValue = json.decode(value)

    if eventType == 'editRequest' then
        for _, func in ipairs(editRequestFuncs) do
            realValue = func(id, realValue, realMeta)
        end
    end

    if eventType == 'editInput' then
        for _, func in ipairs(editInputFuncs) do
            realValue = func(id, realValue, realMeta)
        end
    end

    if eventType == 'editOutput' then
        for _, func in ipairs(editOutputFuncs) do
            realValue = func(id, realValue, realMeta)
        end
    end

    return json.encode(realValue)
end)

${code}
`
}

export async function runLuaEditTrigger<T extends string|OpenAIChat[]>(char:character|simpleCharacterArgument, mode:string, content:T, meta?:object, chat?:Chat, sendContext?:ActiveSendContext):Promise<T>{
    switch(mode){
        case 'editinput':
            mode = 'editInput'
            break
        case 'editoutput':
            mode = 'editOutput'
            break
        case 'editdisplay':
            mode = 'editDisplay'
            break
        case 'editprocess':
            return content
    }

    try {
        let data = content

        const display = mode === 'editDisplay'
        const characterApproved = char.type !== 'simple' && char.lowLevelAccess === true
        const characterTriggers = display && !characterApproved ? [] : char.triggerscript
        const moduleTriggers = withSendContext(sendContext, () => getModuleTriggers())
        // Display scripts receive chat content and can emit media that the browser loads.
        const triggers = characterTriggers.concat(display ? moduleTriggers.filter((trigger) => trigger.lowLevelAccess === true) : moduleTriggers)
    
        for(let trigger of triggers){
            if(trigger?.effect?.[0]?.type === 'triggerlua'){
                const runResult = await runScripted(trigger.effect[0].code, {
                    char: char,
                    chat,
                    lowLevelAccess: false,
                    mode: mode,
                    data,
                    meta,
                    sendContext,
                })
                data = runResult.res ?? data
            }
        }
        
    
        return data   
    } catch (error) {
        return content
    }
}

export async function runLuaInteractionTrigger(type: 'button'|'form', char: character|simpleCharacterArgument, triggerKey: string, meta?: object, chat: Chat = getCurrentChat(), sendContext?: ActiveSendContext): Promise<any> {
    const mode = type === 'button' ? 'onButtonClick' : 'onFormSubmit'
    // The caller awaits this while the user can open another chat, so every
    // script here works on, and keeps its variables in, the chat it started on.
    const defaultVariables = char.type !== 'simple' ? char.defaultVariables : undefined
    const getVar = (key:string) => getChatVarOf(chat, key, defaultVariables)
    const setVar = (key:string, value:string) => setChatVarOf(chat, key, value)

    let runResult
    try {
        const triggers = char.triggerscript.map<triggerscript>((v) => ({
            ...v,
            lowLevelAccess: char.type !== 'simple' ? char.lowLevelAccess ?? false : false
        })).concat(withSendContext(sendContext, () => getModuleTriggers()))

        for(let trigger of triggers){
            if(trigger?.effect?.[0]?.type === 'triggerlua'){
                runResult = await runScripted(trigger.effect[0].code, {
                    char,
                    chat,
                    data: triggerKey,
                    getVar,
                    setVar,
                    lowLevelAccess: trigger.lowLevelAccess,
                    meta,
                    mode,
                    moduleId: trigger.moduleId,
                    sendContext,
                })
            }
        }
    } catch (error) {
        throw(error)
    }
    return runResult   
}

class PyodideContext{
    worker: Worker;
    apis: Record<string, (...args:any[]) => any> = {};
    inited: boolean = false;
    constructor(){
        this.worker = new Worker(new URL('./pyworker.ts', import.meta.url), {
            type: 'module'
        })
        this.worker.onmessage = (event:MessageEvent) => {
            if(event.data.type === 'call'){
                const { function: func, args, callId } = event.data;
                if(this.apis[func]){
                    this.apis[func](...args).then((result) => {
                        this.worker.postMessage({
                            type: 'functionResult',
                            callId: callId,
                            result: result
                        });
                    }).catch((error) => {
                        this.worker.postMessage({
                            type: 'error',
                            error: error.message,
                            id: callId
                        });
                    });
                } else {
                    this.worker.postMessage({
                        type: 'error',
                        error: `Function ${func} not found`,
                        id: callId
                    });
                }
            }
        }
    }
    declareAPI(name:string, func:(...args:any[]) => any){
        this.apis[name] = func;
    }
    async init(code:string){
        if(this.inited){
            return;
        }
        const id = v4();
        return new Promise<void>((resolve, reject) => {
            this.worker.onmessage = (event:MessageEvent) => {
                if(event.data.id !== id){
                    return
                }

                if(event.data.type === 'init'){
                    this.inited = true;
                    resolve();
                } else if(event.data.type === 'error'){
                    reject(new Error(event.data.error));
                }
            };
            this.worker.postMessage({
                type: 'init',
                code: code,
                id: id,
                moduleFunctions: Object.keys(this.apis)
            });
        });
    }
    async python(call:string){
        const id = v4();
        return new Promise<any>((resolve, reject) => {
            this.worker.onmessage = (event:MessageEvent) => {
                if(event.data.id !== id){
                    return
                }

                if(event.data.type === 'python'){
                    resolve(event.data.call);
                } else if(event.data.type === 'error'){
                    reject(new Error(event.data.error));
                }
            };
            this.worker.postMessage({
                type: 'python',
                call: call,
                id: id
            });
        });
    }
    close(){
        this.worker.terminate();
    }
}
