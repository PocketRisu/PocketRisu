'use strict';

const COLD_STORAGE_HEADER = '\uEF01COLDSTORAGE\uEF01';

/**
 * Normalize a timestamp candidate to a finite positive number, or 0.
 *
 * @param {unknown} v
 * @returns {number}
 */
function validTimestamp(v) {
    return typeof v === 'number' && Number.isFinite(v) && v > 0 ? v : 0;
}

/**
 * Scan every message in a chat without intermediate array allocations and
 * return the maximum valid `message[i].time` timestamp (or 0 if none).
 *
 * @param {unknown} messages
 * @returns {number}
 */
function latestMessageTime(messages) {
    if (!Array.isArray(messages)) return 0;
    let max = 0;
    for (let i = 0; i < messages.length; i++) {
        const t = validTimestamp(messages[i]?.time);
        if (t > max) max = t;
    }
    return max;
}

/**
 * Check whether a chat object holds a cold-storage sentinel message.
 *
 * @param {unknown} chat
 * @returns {boolean}
 */
function isColdStorageChat(chat) {
    return typeof chat?.message?.[0]?.data === 'string'
        && chat.message[0].data.startsWith(COLD_STORAGE_HEADER);
}

/**
 * Collect unique non-empty cold-storage keys referenced by cold-storage
 * sentinel chats on a character, in chat order.
 *
 * @param {Record<string, any> | null | undefined} character
 * @returns {string[]}
 */
function collectColdStorageKeys(character) {
    const chats = Array.isArray(character?.chats) ? character.chats : [];
    const seen = new Set();
    const keys = [];
    for (let i = 0; i < chats.length; i++) {
        const chat = chats[i];
        if (!isColdStorageChat(chat)) continue;
        const key = chat.message[0].data.slice(COLD_STORAGE_HEADER.length);
        if (key && !seen.has(key)) {
            seen.add(key);
            keys.push(key);
        }
    }
    return keys;
}

/**
 * Extract historical message list from a cold-storage entry without mutating it.
 * Supports both `{ coldData }` wrapper objects (as returned by
 * `readColdStorageJsonEntry`) and direct payload shapes (`Array` or `{ message }`).
 *
 * @param {unknown} entry
 * @returns {Array<unknown> | null}
 */
function extractColdMessages(entry) {
    if (!entry || typeof entry !== 'object') return null;
    const payload = 'coldData' in entry ? entry.coldData : entry;
    if (Array.isArray(payload)) return payload;
    if (payload && typeof payload === 'object' && Array.isArray(payload.message)) {
        return payload.message;
    }
    return null;
}

/**
 * Resolve the canonical latest activity timestamp for a single chat, matching
 * `mergeChatStubWithFullChat` `in` semantics for `lastDate` and evaluating
 * cold-storage sentinel chats strictly read-only.
 *
 * @param {Record<string, any> | null | undefined} stub
 * @param {Record<string, any> | null | undefined} fullChat
 * @param {((key: string, options?: { migrateLegacy?: boolean }) => unknown) | null | undefined} readColdEntry
 * @returns {{ activity: number } | { activity: null, unavailable: 'CHAT_MISSING' | 'COLD_STORAGE_UNAVAILABLE' }}
 */
function resolveChatActivity(stub, fullChat, readColdEntry) {
    if (!fullChat || typeof fullChat !== 'object' || fullChat._stub === true || !Array.isArray(fullChat.message)) {
        return { activity: null, unavailable: 'CHAT_MISSING' };
    }

    const hasStubLastDate = stub != null && typeof stub === 'object' && 'lastDate' in stub;
    const effectiveLastDate = hasStubLastDate ? stub.lastDate : fullChat.lastDate;

    let messages = fullChat.message;
    if (isColdStorageChat(fullChat)) {
        const key = fullChat.message[0].data.slice(COLD_STORAGE_HEADER.length);
        if (!key || typeof readColdEntry !== 'function') {
            return { activity: null, unavailable: 'COLD_STORAGE_UNAVAILABLE' };
        }
        let entry;
        try {
            entry = readColdEntry(key, { migrateLegacy: false });
        } catch {
            return { activity: null, unavailable: 'COLD_STORAGE_UNAVAILABLE' };
        }
        const coldMessages = extractColdMessages(entry);
        if (!coldMessages) {
            return { activity: null, unavailable: 'COLD_STORAGE_UNAVAILABLE' };
        }
        // Scan only the historical messages from cold storage, ignoring the
        // sentinel message itself.
        messages = coldMessages;
    }

    const activity = Math.max(validTimestamp(effectiveLastDate), latestMessageTime(messages));
    return { activity };
}

/**
 * Compute the canonical recent activity timestamp across a character's
 * `lastInteraction` and all of its listed chats.
 *
 * Fails closed (`{ recentActivity: null, unavailable }`) if any listed chat
 * cannot be resolved or its cold-storage payload is unavailable.
 *
 * @param {Record<string, any> | null | undefined} character
 * @param {((chat: any, index: number) => any) | null | undefined} resolveChat
 * @param {((key: string, options?: { migrateLegacy?: boolean }) => unknown) | null | undefined} readColdEntry
 * @returns {{ recentActivity: number } | { recentActivity: null, unavailable: 'CHAT_MISSING' | 'COLD_STORAGE_UNAVAILABLE' }}
 */
function computeCharacterRecentActivity(character, resolveChat, readColdEntry) {
    let max = validTimestamp(character?.lastInteraction);
    const chats = Array.isArray(character?.chats) ? character.chats : [];
    for (let i = 0; i < chats.length; i++) {
        const stub = chats[i];
        if (!stub || typeof stub !== 'object') {
            return { recentActivity: null, unavailable: 'CHAT_MISSING' };
        }
        const fullChat = typeof resolveChat === 'function' ? resolveChat(stub, i) : stub;
        const resolved = resolveChatActivity(stub, fullChat, readColdEntry);
        if (resolved.activity === null) {
            return { recentActivity: null, unavailable: resolved.unavailable };
        }
        if (resolved.activity > max) {
            max = resolved.activity;
        }
    }
    return { recentActivity: max };
}

/**
 * Serialize a value as JSON and return its exact UTF-8 byte length, or null
 * when the value cannot be serialized to a JSON string.
 *
 * @param {unknown} value
 * @returns {number | null}
 */
function jsonUtf8Bytes(value) {
    try {
        const serialized = JSON.stringify(value);
        if (typeof serialized !== 'string') return null;
        return Buffer.byteLength(serialized, 'utf-8');
    } catch {
        return null;
    }
}

/**
 * Check whether a character stub points to a whole-character cold-storage entry.
 *
 * @param {unknown} character
 * @returns {boolean}
 */
function isColdStorageCharacter(character) {
    return Boolean(character && typeof character === 'object' && character.coldstorage);
}

/**
 * Expand a whole-character cold-storage stub strictly read-only (never mutating
 * `character` or triggering legacy KV migrations), matching
 * `restoreColdStorageCharacter` identity, `lastInteraction`, and `trashTime`
 * preservation rules. Returns `null` when the entry is missing, corrupt,
 * malformed, or has a mismatched `chaId`.
 *
 * @param {Record<string, any> | null | undefined} character
 * @param {((key: string, options?: { migrateLegacy?: boolean }) => unknown) | null | undefined} readColdEntry
 * @returns {Record<string, any> | null}
 */
function expandColdStorageCharacterReadOnly(character, readColdEntry) {
    if (!character || typeof character !== 'object') return null;
    const key = character.coldstorage;
    if (typeof key !== 'string' || !key || typeof readColdEntry !== 'function') return null;
    let entry;
    try {
        entry = readColdEntry(key, { migrateLegacy: false });
    } catch {
        return null;
    }
    if (!entry || typeof entry !== 'object') return null;
    const coldData = 'coldData' in entry ? entry.coldData : entry;
    const body = coldData && typeof coldData === 'object' ? coldData.character : null;
    if (!body || typeof body !== 'object' || Array.isArray(body)) return null;
    if (typeof character.chaId !== 'string' || !character.chaId || body.chaId !== character.chaId) {
        return null;
    }
    const { lastInteraction, trashTime } = character;
    const hasActivity = Number.isFinite(lastInteraction) && lastInteraction >= 0;
    const tracksTrashState = hasActivity || Object.hasOwn(character, 'trashTime');
    const expanded = { ...character, ...body };
    if (hasActivity) expanded.lastInteraction = lastInteraction;
    if (tracksTrashState) {
        if (Number.isFinite(trashTime) && trashTime > 0) expanded.trashTime = trashTime;
        else delete expanded.trashTime;
    }
    delete expanded.coldstorage;
    delete expanded.coldStoragedChats;
    if (Array.isArray(expanded.chats)) {
        expanded.chats = expanded.chats.slice();
    }
    return expanded;
}

/**
 * Expand a cold-storage sentinel chat into its restored shape strictly
 * read-only (never mutating `chat` or triggering legacy KV migrations),
 * matching `restoreColdStorageChat` field and `lastDate` semantics.
 *
 * @param {Record<string, any> | null | undefined} chat
 * @param {((key: string, options?: { migrateLegacy?: boolean }) => unknown) | null | undefined} readColdEntry
 * @returns {Record<string, any> | null}
 */
function expandColdStorageChatReadOnly(chat, readColdEntry) {
    if (!isColdStorageChat(chat)) return null;
    const key = chat.message[0].data.slice(COLD_STORAGE_HEADER.length);
    if (!key || typeof readColdEntry !== 'function') return null;
    let entry;
    try {
        entry = readColdEntry(key, { migrateLegacy: false });
    } catch {
        return null;
    }
    if (!entry || typeof entry !== 'object') return null;
    const coldData = 'coldData' in entry ? entry.coldData : entry;
    const messages = Array.isArray(coldData) ? coldData : coldData?.message;
    if (!Array.isArray(messages)) return null;
    const expanded = { ...chat, message: messages };
    if (!Array.isArray(coldData)) {
        if (coldData.hypaV3Data) expanded.hypaV3Data = coldData.hypaV3Data;
        if (coldData.scriptstate) expanded.scriptstate = coldData.scriptstate;
        if (coldData.localLore) expanded.localLore = coldData.localLore;
    }
    let lastDate = Number.isFinite(expanded.lastDate) ? expanded.lastDate : 0;
    for (let i = 0; i < messages.length; i++) {
        const t = messages[i]?.time;
        if (Number.isFinite(t) && t > lastDate) lastDate = t;
    }
    if (lastDate > 0) expanded.lastDate = lastDate;
    return expanded;
}

/**
 * Estimate the UTF-8 JSON byte length of a single full chat, transparently
 * expanding cold-storage sentinel chats read-only. Fails closed when the chat
 * body or its cold-storage payload cannot be determined.
 *
 * @param {Record<string, any> | null | undefined} chat
 * @param {((key: string, options?: { migrateLegacy?: boolean }) => unknown) | null | undefined} readColdEntry
 * @returns {{ bytes: number } | { bytes: null, unavailable: 'CHAT_MISSING' | 'COLD_STORAGE_UNAVAILABLE' }}
 */
function estimateChatUtf8Bytes(chat, readColdEntry) {
    if (!chat || typeof chat !== 'object' || chat._stub === true || !Array.isArray(chat.message)) {
        return { bytes: null, unavailable: 'CHAT_MISSING' };
    }
    if (isColdStorageChat(chat)) {
        const expanded = expandColdStorageChatReadOnly(chat, readColdEntry);
        if (!expanded) {
            return { bytes: null, unavailable: 'COLD_STORAGE_UNAVAILABLE' };
        }
        const bytes = jsonUtf8Bytes(expanded);
        return bytes === null
            ? { bytes: null, unavailable: 'COLD_STORAGE_UNAVAILABLE' }
            : { bytes };
    }
    const bytes = jsonUtf8Bytes(chat);
    return bytes === null
        ? { bytes: null, unavailable: 'CHAT_MISSING' }
        : { bytes };
}

/**
 * Estimate the UTF-8 JSON byte length of a canonical character card body
 * (excluding `chats`, stripped `additionalAssetManifest`, and `trashTime`).
 * When `options.manifestItems` is supplied (warm stripped active character),
 * re-attaches them as `additionalAssets` so active and archived cards serialize
 * identically to the byte. Returns null if the card body cannot be serialized.
 *
 * @param {Record<string, any> | null | undefined} character
 * @param {{ manifestItems?: Array<unknown> | null } | number} [options]
 * @returns {number | null}
 */
function estimateCharacterCardUtf8Bytes(character, options) {
    if (!character || typeof character !== 'object') return null;
    const {
        chats: _dropChats,
        additionalAssetManifest: _dropManifest,
        trashTime: _dropTrash,
        ...body
    } = character;
    if (options && typeof options === 'object' && Array.isArray(options.manifestItems)) {
        body.additionalAssets = options.manifestItems;
    }
    const bytes = jsonUtf8Bytes(body);
    if (bytes === null) return null;
    if (typeof options === 'number' && Number.isFinite(options) && options >= 0) {
        return bytes + options;
    }
    return bytes;
}

/**
 * Estimate the combined UTF-8 JSON byte length of every listed chat on a
 * character, failing closed immediately if any chat or cold-storage body is
 * unavailable.
 *
 * @param {Record<string, any> | null | undefined} character
 * @param {((chat: any, index: number) => any) | null | undefined} resolveChat
 * @param {((key: string, options?: { migrateLegacy?: boolean }) => unknown) | null | undefined} readColdEntry
 * @returns {{ bytes: number } | { bytes: null, unavailable: 'CHAT_MISSING' | 'COLD_STORAGE_UNAVAILABLE' }}
 */
function estimateCharacterChatsUtf8Bytes(character, resolveChat, readColdEntry) {
    const chats = Array.isArray(character?.chats) ? character.chats : [];
    let total = 0;
    for (let i = 0; i < chats.length; i++) {
        const stub = chats[i];
        if (!stub || typeof stub !== 'object') {
            return { bytes: null, unavailable: 'CHAT_MISSING' };
        }
        const fullChat = typeof resolveChat === 'function' ? resolveChat(stub, i) : stub;
        const res = estimateChatUtf8Bytes(fullChat, readColdEntry);
        if (res.bytes === null) {
            return { bytes: null, unavailable: res.unavailable };
        }
        total += res.bytes;
    }
    return { bytes: total };
}

module.exports = {
    COLD_STORAGE_HEADER,
    validTimestamp,
    latestMessageTime,
    isColdStorageChat,
    isColdStorageCharacter,
    collectColdStorageKeys,
    resolveChatActivity,
    computeCharacterRecentActivity,
    jsonUtf8Bytes,
    expandColdStorageCharacterReadOnly,
    expandColdStorageChatReadOnly,
    estimateChatUtf8Bytes,
    estimateCharacterCardUtf8Bytes,
    estimateCharacterChatsUtf8Bytes,
};
