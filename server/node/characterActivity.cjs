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

module.exports = {
    COLD_STORAGE_HEADER,
    validTimestamp,
    latestMessageTime,
    isColdStorageChat,
    collectColdStorageKeys,
    resolveChatActivity,
    computeCharacterRecentActivity,
};
