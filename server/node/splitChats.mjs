// Shared by the browser and server decoders. Upstream #1733 may place a
// CHAT block before its owner. The payload, not the filename, identifies it.
export function attachSplitChats(characters, records) {
    const byOwner = new Map()
    for (const record of records) {
        if (typeof record?.chaId !== 'string' || typeof record.chatId !== 'string' ||
            !record.chat || typeof record.chat !== 'object' || Array.isArray(record.chat)) {
            console.warn('Invalid RisuSave chat block', record?.chaId, record?.chatId)
            continue
        }
        if (!byOwner.has(record.chaId)) byOwner.set(record.chaId, [])
        byOwner.get(record.chaId).push(record)
    }

    const attached = new Set()
    for (const character of characters) {
        const marker = character?.chats
        const split = marker?.__risuSplitChats === 1 && !Array.isArray(marker)
        const rows = byOwner.get(character?.chaId) ?? []
        if (!split && !rows.length) continue

        // Duplicate owners must never share mutable chat objects. Keep extra
        // records even for repeated IDs: the server deduplicates IDs later.
        const used = new Set()
        const take = row => {
            used.add(row)
            const chat = attached.has(row) ? structuredClone(row.chat) : row.chat
            attached.add(row)
            chat.id ??= row.chatId
            return chat
        }
        if (split) {
            const byId = new Map()
            for (const row of rows) {
                if (!byId.has(row.chatId)) byId.set(row.chatId, [])
                byId.get(row.chatId).push(row)
            }
            const ids = Array.isArray(marker.ids) ? marker.ids : []
            character.chats = ids.filter(id => typeof id === 'string').map(id => {
                const row = byId.get(id)?.shift()
                if (row) return take(row)
                console.warn('Missing RisuSave chat block', character.chaId, id)
                return {
                    id, name: 'Chat (failed to load)', note: '', localLore: [],
                    message: [{ role: 'char', time: Date.now(),
                        data: '[Chat data could not be loaded. Chat ID: ' + id + '. It may still be recoverable from a backup.]' }],
                }
            })
        }
        if (!Array.isArray(character.chats)) character.chats = []
        for (const row of rows) {
            if (!used.has(row) && !attached.has(row)) character.chats.push(take(row))
        }
        const page = character.chatPage
        if (!Number.isInteger(page) || page < 0 || page >= character.chats.length) character.chatPage = 0
    }

    // A damaged file may have lost the character block. Keep its messages
    // accessible, with the original owner ID as a recovery hint.
    for (const [chaId, rows] of byOwner) {
        const orphans = rows.filter(row => !attached.has(row))
        if (!orphans.length) continue
        console.warn('Recovered RisuSave chats without a character', chaId)
        characters.push({
            chaId, type: 'character', name: 'Recovered chats', desc: 'Original character ID: ' + chaId,
            image: '', firstMessage: '', chatPage: 0,
            chats: orphans.map(({ chatId, chat }) => ({ ...chat, id: chat.id ?? chatId })),
        })
    }
}
