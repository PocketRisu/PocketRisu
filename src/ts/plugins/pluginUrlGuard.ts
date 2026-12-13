const URL_BLACKLIST = [
    'risuai.xyz',
    'risuai.net',
    'sionyw.com',
]

export interface PluginUrlPolicy {
    allowPrivateOrigins?: Iterable<string>
}

function normalizeHost(hostname: string): string {
    return hostname.trim().toLowerCase().replace(/^\[|\]$/g, '').split('%')[0].replace(/\.+$/, '')
}

function parseIpv4Octets(host: string): [number, number, number, number] | null {
    const parts = host.split('.')
    if (parts.length !== 4) return null
    const octets: number[] = []
    for (const part of parts) {
        if (!/^\d+$/.test(part)) return null
        const val = Number(part)
        if (!Number.isInteger(val) || val < 0 || val > 255) return null
        octets.push(val)
    }
    return octets as [number, number, number, number]
}

function parseIpv6Groups(host: string): number[] | null {
    const clean = host.trim().toLowerCase().replace(/^\[|\]$/g, '').split('%')[0]
    if (!clean.includes(':')) return null

    let work = clean
    const lastColon = work.lastIndexOf(':')
    if (lastColon !== -1 && work.slice(lastColon + 1).includes('.')) {
        const ipv4 = parseIpv4Octets(work.slice(lastColon + 1))
        if (!ipv4) return null
        const hi = ((ipv4[0] << 8) | ipv4[1]).toString(16)
        const lo = ((ipv4[2] << 8) | ipv4[3]).toString(16)
        work = `${work.slice(0, lastColon)}:${hi}:${lo}`
    }

    const halves = work.split('::')
    if (halves.length > 2) return null
    const left = halves[0] ? halves[0].split(':') : []
    const right = halves.length === 2 && halves[1] ? halves[1].split(':') : []

    let groups: string[]
    if (halves.length === 2) {
        const missing = 8 - (left.length + right.length)
        if (missing < 1) return null
        groups = [...left, ...new Array<string>(missing).fill('0'), ...right]
    } else {
        if (left.length !== 8) return null
        groups = left
    }

    const parsed: number[] = []
    for (const g of groups) {
        if (!/^[0-9a-f]{1,4}$/.test(g)) return null
        parsed.push(Number.parseInt(g, 16))
    }
    return parsed.length === 8 ? parsed : null
}

function extractEmbeddedIpv4FromIpv6(groups: number[]): [number, number, number, number] | null {
    const [g0, g1, g2, g3, g4, g5, g6, g7] = groups
    const tail: [number, number, number, number] = [
        (g6 >> 8) & 0xff,
        g6 & 0xff,
        (g7 >> 8) & 0xff,
        g7 & 0xff,
    ]
    if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0xffff) return tail
    if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0xffff && g5 === 0) return tail
    if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0 && !(g6 === 0 && (g7 === 0 || g7 === 1))) return tail
    if (g0 === 0x0064 && g1 === 0xff9b && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0) return tail
    if (g0 === 0x0064 && g1 === 0xff9b && g2 === 0x0001) return tail
    if (g0 === 0x2002) {
        return [(g1 >> 8) & 0xff, g1 & 0xff, (g2 >> 8) & 0xff, g2 & 0xff]
    }
    return null
}

function isAlwaysBlockedIpv4Octets(octets: [number, number, number, number]): boolean {
    const [a, b, c, d] = octets
    if (a === 169 && b === 254) return true
    if (a === 100 && b === 100 && c === 100 && d === 200) return true
    return false
}

function isPrivateOrLoopbackIpv4Octets(octets: [number, number, number, number]): boolean {
    const [a, b, c] = octets
    if (a === 0) return true
    if (a === 10) return true
    if (a === 100 && b >= 64 && b <= 127) return true
    if (a === 127) return true
    if (a === 169 && b === 254) return true
    if (a === 172 && b >= 16 && b <= 31) return true
    if (a === 192 && b === 0 && c === 0) return true
    if (a === 192 && b === 168) return true
    if (a === 198 && (b === 18 || b === 19)) return true
    if (a >= 224) return true
    return false
}

function isLoopbackHost(hostname: string): boolean {
    const clean = normalizeHost(hostname)
    if (clean === 'localhost' || clean.endsWith('.localhost')) {
        return true
    }
    const v4 = parseIpv4Octets(clean)
    if (v4) {
        return v4[0] === 127 || (v4[0] === 0 && v4[1] === 0 && v4[2] === 0 && v4[3] === 0)
    }
    const v6 = parseIpv6Groups(clean)
    if (v6) {
        const [g0, g1, g2, g3, g4, g5, g6, g7] = v6
        if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0 && g6 === 0 && (g7 === 0 || g7 === 1)) {
            return true
        }
        const embedded = extractEmbeddedIpv4FromIpv6(v6)
        if (embedded) {
            return embedded[0] === 127 || (embedded[0] === 0 && embedded[1] === 0 && embedded[2] === 0 && embedded[3] === 0)
        }
    }
    return false
}

function isAlwaysBlockedMetadataOrLinkLocalHost(hostname: string): boolean {
    const clean = normalizeHost(hostname)
    if (!clean) return true
    if (
        clean === 'metadata.google.internal' ||
        clean.endsWith('.metadata.google.internal') ||
        clean === 'metadata.goog' ||
        clean.endsWith('.metadata.goog') ||
        clean === 'instance-data' ||
        clean === 'instance-data.ec2.internal' ||
        clean.endsWith('.instance-data.ec2.internal')
    ) {
        return true
    }
    const v4 = parseIpv4Octets(clean)
    if (v4) return isAlwaysBlockedIpv4Octets(v4)
    const v6 = parseIpv6Groups(clean)
    if (v6) {
        const [g0, g1] = v6
        if ((g0 & 0xffc0) === 0xfe80) return true
        if (g0 === 0xfd00 && g1 === 0x0ec2) return true
        const embedded = extractEmbeddedIpv4FromIpv6(v6)
        if (embedded) return isAlwaysBlockedIpv4Octets(embedded)
    }
    return false
}

function isPrivateOrLocalHost(hostname: string): boolean {
    const clean = normalizeHost(hostname)
    if (!clean) return true
    if (
        clean === 'localhost' ||
        clean.endsWith('.localhost') ||
        clean === 'local' ||
        clean.endsWith('.local') ||
        !clean.includes('.')
    ) {
        const v6 = parseIpv6Groups(clean)
        if (!v6) return true
    }
    const v4 = parseIpv4Octets(clean)
    if (v4) return isPrivateOrLoopbackIpv4Octets(v4)
    const v6 = parseIpv6Groups(clean)
    if (v6) {
        const [g0, g1, g2, g3, g4, g5, g6, g7] = v6
        if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0 && g6 === 0 && (g7 === 0 || g7 === 1)) {
            return true
        }
        if ((g0 & 0xfe00) === 0xfc00) return true
        if ((g0 & 0xffc0) === 0xfe80) return true
        if ((g0 & 0xffc0) === 0xfec0) return true
        if ((g0 & 0xff00) === 0xff00) return true
        const embedded = extractEmbeddedIpv4FromIpv6(v6)
        if (embedded) return isPrivateOrLoopbackIpv4Octets(embedded)
    }
    return false
}

function effectivePort(parsed: URL): string {
    if (parsed.port) return parsed.port
    return parsed.protocol === 'https:' ? '443' : '80'
}

function canonicalOrigin(rawOrParsed: string | URL): string | null {
    let parsed: URL
    try {
        parsed = rawOrParsed instanceof URL ? rawOrParsed : new URL(rawOrParsed.trim())
    } catch {
        return null
    }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
        return null
    }
    const rawNoBrackets = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, '')
    if (rawNoBrackets.endsWith('.')) {
        return null
    }
    const clean = normalizeHost(parsed.hostname)
    if (!clean) return null
    const hostPart = clean.includes(':') ? `[${clean}]` : clean
    return `${parsed.protocol}//${hostPart}:${effectivePort(parsed)}`
}

export function getPluginAllowedLocalOrigins(db: any): Set<string> {
    const origins = new Set<string>()
    if (!db || typeof db !== 'object' || db.localNetworkMode !== true) {
        return origins
    }

    const candidates: string[] = []
    const pushIfString = (val: unknown) => {
        if (typeof val === 'string' && val.trim()) {
            candidates.push(val.trim())
        }
    }

    pushIfString(db.forceReplaceUrl)
    pushIfString(db.forceReplaceUrl2)
    pushIfString(db.ollamaURL)
    pushIfString(db.koboldURL)
    pushIfString(db.textgenWebUIBlockingURL)
    pushIfString(db.webUiUrl)
    pushIfString(db.comfyUiUrl)
    pushIfString(db.voicevoxUrl)
    pushIfString(db.hypaCustomSettings?.url)
    pushIfString(db.openaiCompatImage?.url)
    pushIfString(db.deeplXOptions?.url)
    pushIfString(db.oaiTTSConfig?.baseURL)

    if (Array.isArray(db.customModels)) {
        for (const model of db.customModels) {
            pushIfString(model?.url)
        }
    }
    if (Array.isArray(db.modelPresets)) {
        for (const preset of db.modelPresets) {
            pushIfString(preset?.profileSnapshot?.endpoint?.url)
            pushIfString(preset?.userValues?.endpointUrl)
            const schema = preset?.profileSnapshot?.schema
            if (Array.isArray(schema) && preset?.userValues && typeof preset.userValues === 'object') {
                for (const field of schema) {
                    if (field?.mapsTo?.target === 'custom' && field?.mapsTo?.path === 'endpointUrl' && typeof field.key === 'string') {
                        pushIfString(preset.userValues[field.key])
                    }
                }
            }
        }
    }
    if (Array.isArray(db.botPresets)) {
        for (const preset of db.botPresets) {
            pushIfString(preset?.forceReplaceUrl)
            pushIfString(preset?.forceReplaceUrl2)
            pushIfString(preset?.koboldURL)
            pushIfString(preset?.textgenWebUIBlockingURL)
        }
    }

    for (const candidate of candidates) {
        let parsed: URL
        try {
            parsed = new URL(candidate)
        } catch {
            continue
        }
        if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') continue
        if (isAlwaysBlockedMetadataOrLinkLocalHost(parsed.hostname)) continue
        const origin = canonicalOrigin(parsed)
        if (origin) origins.add(origin)
    }

    return origins
}

function parseCurrentOriginUrl(currentLocationHref?: string): URL | null {
    const href = currentLocationHref ?? (typeof location !== 'undefined' ? location.href : undefined)
    if (!href) return null
    try {
        return new URL(href)
    } catch {
        return null
    }
}

export function assertPluginUrlAllowed(
    url: string,
    currentLocationHref?: string,
    policy?: PluginUrlPolicy,
): URL {
    if (typeof url !== 'string') {
        throw new Error('Invalid URL')
    }
    const trimmed = url.trim()
    if (!trimmed || !/^https?:\/\//i.test(trimmed)) {
        throw new Error('Plugin requests must use an explicit http:// or https:// URL.')
    }

    let parsed: URL
    try {
        parsed = new URL(trimmed)
    } catch {
        throw new Error('Invalid URL')
    }

    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
        throw new Error('Plugin requests must use http:// or https://.')
    }

    const hostname = normalizeHost(parsed.hostname)
    for (const blocked of URL_BLACKLIST) {
        if (hostname === blocked || hostname.endsWith('.' + blocked)) {
            throw new Error(`Requests to ${blocked} are blocked for security reasons.`)
        }
    }

    if (isAlwaysBlockedMetadataOrLinkLocalHost(parsed.hostname)) {
        throw new Error('Requests to link-local or metadata addresses are blocked for security reasons.')
    }

    const currentUrl = parseCurrentOriginUrl(currentLocationHref)
    if (currentUrl) {
        if (parsed.origin === currentUrl.origin) {
            throw new Error('Same-origin requests from plugins are blocked for security reasons.')
        }
        if (
            isLoopbackHost(parsed.hostname) &&
            isLoopbackHost(currentUrl.hostname) &&
            effectivePort(parsed) === effectivePort(currentUrl)
        ) {
            throw new Error('Requests targeting the app loopback origin are blocked for security reasons.')
        }
    }

    if (
        parsed.pathname === '/__desktop' ||
        parsed.pathname.startsWith('/__desktop/') ||
        parsed.pathname === '/__client' ||
        parsed.pathname.startsWith('/__client/')
    ) {
        throw new Error('Requests to PocketRisu Desktop internal endpoints are blocked.')
    }

    if (isPrivateOrLocalHost(parsed.hostname)) {
        const targetOrigin = canonicalOrigin(parsed)
        const allowed = new Set<string>()
        if (policy?.allowPrivateOrigins) {
            for (const entry of policy.allowPrivateOrigins) {
                const normalized = canonicalOrigin(entry)
                if (normalized) {
                    const entryUrl = new URL(normalized)
                    if (!isAlwaysBlockedMetadataOrLinkLocalHost(entryUrl.hostname)) {
                        allowed.add(normalized)
                    }
                }
            }
        }
        if (!targetOrigin || !allowed.has(targetOrigin)) {
            throw new Error('Requests to loopback or private network addresses are blocked for security reasons.')
        }
    }

    return parsed
}
