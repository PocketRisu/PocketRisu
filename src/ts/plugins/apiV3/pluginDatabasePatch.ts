import { applyDatabasePatch, type DbPath } from './databaseFieldAccess'
import * as storage from '../pluginStorageStore'
import { trackCharacterForSave, trackChatForSave } from 'src/ts/globalApi.svelte'
import type { Database } from 'src/ts/storage/database.svelte'

const storageKey = 'pluginCustomStorage'

// Fetch only the referenced keys. A nested patch must never mutate a cached
// value by reference, including when a later test in the batch fails.
export async function patchPluginDatabase(
    current: () => Database, operations: unknown, allowedKeys: readonly string[],
    onStorageWrite?: (key: string) => void,
) {
    if (!Array.isArray(operations)) throw new Error('patchDatabase expects an array of operations')
    const storageReads = new Set<string>()
    const storageWrites = new Set<string>()
    const writes: DbPath[] = []
    for (const op of operations) {
        if (!Array.isArray(op?.path)) continue
        const [root, key] = op.path
        if (root === storageKey) {
            if (typeof key !== 'string') throw new Error('patchDatabase needs an individual plugin storage key')
            if (op.op === 'test' || op.path.length > 2) storageReads.add(key)
            if (op.op === 'replace') storageWrites.add(key)
        }
        if (op.op === 'replace') writes.push(op.path)
    }

    const values: Record<string, unknown> = Object.create(null)
    if (storageReads.size) {
        await Promise.all([...storageReads].map(async key => {
            const value = await storage.getItem(key)
            if (value !== null) values[key] = structuredClone(value)
        }))
    }

    // Resolve indexes only after the last await. From here through commit
    // there can be no other UI writes between a test and its replacement.
    const db = current()
    const chats = new Map<string, Set<string>>()
    for (const path of writes) {
        const [root, index, field, slot, prop] = path
        if (root === 'characters') {
            if (path.length < 3 || field === 'chaId' || field === 'additionalAssetManifest') {
                throw new Error('patchDatabase must address an individual character field')
            }
            const char = db.characters[index]
            if (field === 'additionalAssets' && char?.additionalAssetManifest) {
                throw new Error('Use getCharacterFromIndex and setCharacterToIndex to edit assets stored on the server')
            }
            if (field === 'chats') {
                const chat = char?.chats?.[slot]
                if (!chat?.id || chat._placeholder || path.length < 5 || prop === 'id' || prop === '_placeholder' || prop === '_stub') {
                    throw new Error('Use getChatFromIndex and setChatToIndex to replace a chat or edit an unopened chat')
                }
                const ids = chats.get(char.chaId) ?? new Set<string>()
                ids.add(chat.id)
                chats.set(char.chaId, ids)
            }
        }
        if (root === 'modules' || root === 'personas') {
            const module = root === 'modules' ? db.modules?.[index] : db.personas?.[index]?.embeddedModule
            const assetField = root === 'modules' ? field : slot
            if (path.length < 3 || assetField === 'assetManifest' ||
                (module?.assetManifest && (assetField === 'assets' || (root === 'personas' && field === 'embeddedModule' && slot == null)))) {
                throw new Error('Use a complete database snapshot to replace modules, personas or server-backed asset lists')
            }
        }
    }

    const target = storageReads.size || storageWrites.size ? { ...db, pluginCustomStorage: values } : db
    const { characterIds } = applyDatabasePatch(target, operations, { allowedKeys, readOnlyPaths: [['plugins']] })
    if (target !== db) {
        for (const [key, next] of writes) {
            if (next === undefined) db[key] = target[key]
        }
        for (const key of storageWrites) {
            storage.setItemSync(key, values[key])
            onStorageWrite?.(key)
        }
    }
    for (const id of characterIds) trackCharacterForSave(id)
    for (const [id, chatIds] of chats) {
        for (const chatId of chatIds) trackChatForSave(id, chatId)
    }
    return true
}
