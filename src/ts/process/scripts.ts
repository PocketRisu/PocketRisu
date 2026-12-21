import { boundedRegex } from './boundedRegex';
import { safeJsonParse } from './importSanitize';
import { get } from "svelte/store";
import { CharEmotion, selectedCharID } from "../stores.svelte";
import { type character, type customscript, getDatabase, getCurrentCharacter, getCurrentChat } from "../storage/database.svelte";
import { downloadFile, loadAssetManifestItems } from "../globalApi.svelte";
import { alertConfirm, alertError, notifySuccess } from "../alert";
import { language } from "src/lang";
import { selectSingleFile } from "../util";
import { assetRegex, type CbsConditions, risuChatParser as risuChatParserOrg, type simpleCharacterArgument } from "../parser/parser.svelte";
import { hydrateAssetListsForCbs } from "../parser/assetListHydration";
import { getModuleAssets, getModuleRegexScripts, getModules } from "./modules";
import { HypaProcesser } from "./memory/hypamemory";
import { runLuaEditTrigger } from "./scriptings";
import { pluginV2 } from "../plugins/plugins.svelte";
import { runTrigger } from "./triggers";
import { resolveSendTarget, withSendContext, type ActiveSendContext } from "./sendContext";

const dreg = /{{data}}/g
const randomness = /\|\|\|/g

export type ScriptMode = 'editinput'|'editoutput'|'editprocess'|'editdisplay'

type pScript = {
    script: customscript,
    order: number
    actions: string[]
}

export async function processScript(char:character, data:string, mode:ScriptMode, cbsConditions:CbsConditions = {}, sendContext?: ActiveSendContext){
    return (await processScriptFull(char, data, mode, -1, cbsConditions, sendContext)).data
}

export function exportRegex(s?:customscript[]){
    let db = getDatabase()
    const script = s ?? db.globalscript
    const data = Buffer.from(JSON.stringify({
        type: 'regex',
        data: script
    }), 'utf-8')
    downloadFile(`regexscript_export.json`,data)
    notifySuccess(language.successExport)
}

// Asks once before a whole regex list is cleared; false for an empty list.
export async function confirmDeleteAllRegex(scripts?:customscript[]):Promise<boolean>{
    const count = scripts?.length ?? 0
    if(count === 0){
        return false
    }
    return alertConfirm(language.regexDeleteAllConfirm(count))
}

export async function importRegex(o?:customscript[]):Promise<customscript[]>{
    o = o ?? []
    const filedata = (await selectSingleFile(['json']))?.data
    if(!filedata){
        return o
    }
    let db = getDatabase()
    try {
        const imported= safeJsonParse(Buffer.from(filedata).toString('utf-8'))
        if(imported.type === 'regex' && imported.data){
            const datas:customscript[] = imported.data
            const script = o
            for(const data of datas){
                script.push(data)
            }
            return o
        }
        else{
            alertError("File invaid or corrupted")
        }

    } catch (error) {
        alertError(error)
    }
    return o
}

let bestMatchCache = new Map<string, string>()
let processScriptCache = new Map<string, string>()

function generateScriptCacheKey(scripts: customscript[], data: string, mode: ScriptMode, chatID = -1, cbsConditions: CbsConditions = {}, scopeKey = '') {
    let hash = scopeKey + '|||' + data + '|||' + mode + '|||';
    for (const script of scripts) {
        if(script.type !== mode){
            continue
        }
        hash += `${script.flag?.includes('<cbs>') ? risuChatParser(script.in, { chatID: chatID, cbsConditions }) : script.in}|||${script.out}${chatID}|||${script.flag ?? ''}|||${script.ableFlag ? 1 : 0}`;
    }
    return hash;
}

function cacheScript(hash:string, result:string){
    processScriptCache.set(hash, result)

    if(processScriptCache.size > 1000){
        processScriptCache.delete(processScriptCache.keys().next().value)
    }

}

function getScriptCache(hash:string){
    return processScriptCache.get(hash)
}

export function resetScriptCache(){
    processScriptCache = new Map()
}

export async function processScriptFull(char:character|simpleCharacterArgument, data:string, mode:ScriptMode, chatID = -1, cbsConditions:CbsConditions = {}, sendContext?: ActiveSendContext){
    let db = getDatabase()
    let emoChanged = false
    const ctxTarget = resolveSendTarget(sendContext)
    data = await runLuaEditTrigger(char, mode, data, { index:chatID, chat: ctxTarget?.chat, sendContext })

    if(mode === 'editdisplay'){
        const currentChar = ctxTarget?.char ?? (char.type === 'character' ? char : getCurrentCharacter())
        const currentChat = ctxTarget?.chat ?? getCurrentChat()
        if(currentChar){
            try{
                const perf = performance.now()
                const d = await runTrigger(currentChar, 'display', {
                    chat: currentChat,
                    displayMode: true,
                    displayData: data,
                    sendContext,
                })
    
                data = d?.displayData ?? data
                console.log('Trigger time', performance.now() - perf)
            }
            catch(e){
                console.error(e)
            }
        }
    }

    if(pluginV2[mode].size > 0){
        for(const plugin of pluginV2[mode]){
            const res = await plugin(data)
            if(res !== null && res !== undefined){
                data = res
            }
        }
    }

    const scopeKey = `${sendContext?.chaId ?? char.chaId ?? ''}|${sendContext?.chatId ?? ''}`
    const presetRegex = sendContext?.presetSnapshot?.presetRegex ?? db.presetRegex ?? []
    const scripts = presetRegex.concat(char.customscript).concat(withSendContext(sendContext, () => getModuleRegexScripts()))
    // Scripts below run the synchronous parser on their own output, so a list
    // token introduced by a script template needs its manifests loaded now.
    await hydrateAssetListsForCbs(char, [
        data,
        ...scripts.filter((script) => script.type === mode).flatMap((script) => [script.in, script.out]),
    ])
    const parsedPrep = withSendContext(sendContext, () => {
        const nextData = risuChatParser(data, { chatID: chatID, cbsConditions })
        const nextHash = generateScriptCacheKey(scripts, nextData, mode, chatID, cbsConditions, scopeKey)
        return { nextData, nextHash }
    })
    data = parsedPrep.nextData
    const hash = parsedPrep.nextHash
    const cached = getScriptCache(hash)
    if(cached){
        return {data: cached, emoChanged: false}
    }
    
    if(scripts.length === 0){
        cacheScript(hash, data)
        return {data, emoChanged}
    }
    async function executeScript(pscript:pScript){
        const script = pscript.script
        
        if(!script.in || script.in.length > 4096 || script.out.length > 16384 || data.length > 131072){
            return
        }

        if(script.type === mode){

            let outScript2 = script.out.replaceAll("$n", "\n")
            let outScript = outScript2.replace(dreg, "$&")
            let flag = 'g'
            if(script.ableFlag){
                flag = script.flag || 'g'
            }
            if(outScript.startsWith('@@move_top') || outScript.startsWith('@@move_bottom') || pscript.actions.includes('move_top') || pscript.actions.includes('move_bottom')){
                flag = flag.replace('g', '') //temperary fix
            }
            if(outScript.endsWith('>') && !pscript.actions.includes('no_end_nl')){
                outScript += '\n'
            }
            //remove unsupported flag
            flag = flag.trim().replace(/[^dgimsuvy]/g, '')

            //remove repeated flags
            flag = flag.split('').filter((v, i, a) => a.indexOf(v) === i).join('')
            
            if(flag.length === 0){
                flag = 'u'
            }

            let input = script.in
            if(pscript.actions.includes('cbs')){
                input = risuChatParser(input, { chatID: chatID, cbsConditions })
            }

            if(outScript.startsWith('@@') || pscript.actions.length > 0){
                if(await boundedRegex<boolean>('test', input, flag, data)){
                    if(outScript.startsWith('@@emo ')){
                        const emoName = script.out.substring(6).trim()
                        let charemotions = get(CharEmotion)
                        let tempEmotion = charemotions[char.chaId]
                        if(!tempEmotion){
                            tempEmotion = []
                        }
                        if(tempEmotion.length > 4){
                            tempEmotion.splice(0, 1)
                        }
                        if(char.type !== 'simple'){
                            for(const emo of char.emotionImages){
                                if(emo[0] === emoName){
                                    const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                                    tempEmotion.push(emos)
                                    charemotions[char.chaId] = tempEmotion
                                    CharEmotion.set(charemotions)
                                    emoChanged = true
                                    break
                                }
                            }
                        }
                    }
                    else if((outScript.startsWith('@@inject') || pscript.actions.includes('inject')) && chatID !== -1){
                        const withoutMatch = await boundedRegex<string>('replace', input, flag, data)
                        const target = resolveSendTarget(sendContext)
                        const selchar = target?.char ?? db.characters[get(selectedCharID)]
                        const chat = target?.chat ?? selchar?.chats?.[selchar.chatPage]
                        if(chat?.message?.[chatID]){
                            chat.message[chatID].data = data
                        }
                        data = withoutMatch
                    }
                    else if(
                        outScript.startsWith('@@move_top') || outScript.startsWith('@@move_bottom') ||
                        pscript.actions.includes('move_top') || pscript.actions.includes('move_bottom')
                    ){
                        const matchAll = await boundedRegex<RegExpMatchArray[]>('matchAll', input, flag, data)
                        let moved = await boundedRegex<string>('replace', input, flag, data)
                        for(const matched of matchAll){
                            if(matched){
                                const inData = matched[0]
                                let out = outScript.replace('@@move_top ', '').replace('@@move_bottom ', '')
                                    .replace(/(?<!\$)\$[0-9]+/g, (v)=>{
                                        const index = parseInt(v.substring(1))
                                        if(index < matched.length){
                                            return matched[index]
                                        }
                                        return v
                                    })
                                    .replace(/\$\&/g, inData)
                                    .replace(/(?<!\$)\$<([^>]+)>/g, (v, groupName: string) => {
                                        if(matched.groups && Object.hasOwn(matched.groups, groupName) && matched.groups[groupName] !== undefined){
                                            return matched.groups[groupName]
                                        }
                                        return v
                                    })
                                if(outScript.startsWith('@@move_top') || pscript.actions.includes('move_top')){
                                    moved = out + '\n' + moved
                                }
                                else{
                                    moved = moved + '\n' + out
                                }
                                if (moved.length > 262144) throw new Error('Regex replacement exceeds the output limit')
                            }
                        }
                        data = withSendContext(sendContext, () => risuChatParser(moved, { chatID, cbsConditions }))
                    }
                    else{
                        const replaced = await boundedRegex<string>('replace', input, flag, data, outScript)
                        data = withSendContext(sendContext, () => risuChatParser(replaced, { chatID, cbsConditions }))
                    }
                }
                else{
                    if((outScript.startsWith('@@repeat_back') || pscript.actions.includes('repeat_back'))  && chatID !== -1){
                        const v = outScript.split(' ', 2)[1]
                        const target = resolveSendTarget(sendContext)
                        const selchar = target?.char ?? db.characters[get(selectedCharID)]
                        const chat = target?.chat ?? selchar?.chats?.[selchar?.chatPage]
                        if(!chat?.message) return
                        let lastChat = chat.fmIndex === -1 ? selchar?.firstMessage : selchar?.alternateGreetings?.[chat.fmIndex]
                        const atChat = chat.message[chatID]
                        if(!atChat) return
                        let pointer = chatID - 1
                        while(pointer >= 0){
                            if(chat.message[pointer]?.role === atChat.role){
                                lastChat = chat.message[pointer].data
                                break
                            }
                            pointer--
                        }

                        const r = await boundedRegex<RegExpMatchArray | null>('match', input, flag, lastChat ?? '')
                        if (!r) return
                        if(!v){
                            data = data + r[0]
                        }
                        else if(r[0]){
                            switch(v){
                                case 'end':
                                    data = data + r[0]
                                    break
                                case 'start':
                                    data = r[0] + data
                                    break
                                case 'end_nl':
                                    data = data + "\n" + r[0]
                                    break
                                case 'start_nl':
                                    data = r[0] + "\n" + data
                                    break
                            }

                        }                        
                    }
                }
            }
            else{
                const replaced = await boundedRegex<string>('replace', input, flag, data, outScript)
                data = withSendContext(sendContext, () => risuChatParser(replaced, { chatID, cbsConditions }))
            }
        }
    }

    let parsedScripts:pScript[] = []
    let orderChanged = false
    for (const script of scripts){
        if(script.ableFlag && script.flag?.includes('<')){
            const rregex = /<(.+?)>/g
            const scriptData = safeStructuredClone(script)
            let order = 0
            const actions:string[] = []
            scriptData.flag = scriptData.flag?.replace(rregex, (v:string, p1:string) => {
                const meta = p1.split(',').map((v) => v.trim())
                for(const m of meta){
                    if(m.startsWith('order ')){
                        order = parseInt(m.substring(6))
                        orderChanged = true
                    }
                    else{
                        actions.push(m)
                    }
                }

                return ''
            })
            parsedScripts.push({
                script: scriptData,
                order,
                actions
            })
            continue
        }
        parsedScripts.push({
            script,
            order: 0,
            actions: []
        })
    }

    if(orderChanged){
        parsedScripts.sort((a, b) => b.order - a.order) //sort by order
    }
    for (const script of parsedScripts){
        try {
            await withSendContext(sendContext, () => executeScript(script))
        } catch (error) {
            console.error(error)
        }
    }

    

    if(db.dynamicAssets && (char.type === 'simple' || char.type === 'character')
        && ((char.additionalAssets?.length ?? 0) > 0 || !!char.additionalAssetManifest)){
        if((!db.dynamicAssetsEditDisplay && mode === 'editdisplay')
            || mode === 'editinput' || mode === 'editprocess'){
            cacheScript(hash, data)
            return {data, emoChanged}
        }
        const assetNames = (char.additionalAssets ?? []).map((v) => v[0])

        if (char.additionalAssetManifest) {
            const items = await loadAssetManifestItems(char.additionalAssetManifest)
            assetNames.push(...items.map((item) => item[0]))
        }

        const moduleAssets = withSendContext(sendContext, () => getModuleAssets())
        if(moduleAssets.length > 0){
            for(const asset of moduleAssets){
                assetNames.push(asset[0])
            }
        }
        for (const module of withSendContext(sendContext, () => getModules())) {
            if (!module?.assetManifest) continue
            const items = await loadAssetManifestItems(module.assetManifest)
            assetNames.push(...items.map((item) => item[0]))
        }

        // The embedding index over every asset name is built only when a tag
        // actually needs a fuzzy match — building it for each reply (asset
        // tags or not) stalled replies on phones over a remote link.
        let processer: HypaProcesser | null = null
        const matches = data.matchAll(assetRegex)

        for(const match of matches){
            const type = match[1]
            const assetName = match[2]
            const cacheKey = char.chaId + '::' + assetName
            if(type !== 'emotion' && type !== 'source'){
                if(bestMatchCache.has(cacheKey)){
                    data = data.replaceAll(match[0], `{{${type}::${bestMatchCache.get(cacheKey)}}}`)
                }
                else if(!assetNames.includes(assetName)){
                    let bestMatch: string | undefined
                    try {
                        if(!processer){
                            processer = new HypaProcesser()
                            await processer.addText(assetNames)
                        }
                        bestMatch = (await processer.similaritySearch(assetName))[0]
                    } catch (error) {
                        // Embedding unavailable (model load / WebGPU / network):
                        // keep the tag as written rather than block the reply.
                        console.warn('[DynamicAssets] fuzzy match failed; leaving the tag as is', error)
                        break
                    }
                    if(bestMatch){
                        data = data.replaceAll(match[0], `{{${type}::${bestMatch}}}`)
                        bestMatchCache.set(cacheKey, bestMatch)
                    }
                }
            }
        }
    }

    cacheScript(hash, data)

    return {data, emoChanged}
}


const rgx = /(?:{{|<)(.+?)(?:}}|>)/gm
export const risuChatParser = risuChatParserOrg
