export type RegexRequest = {
    pattern: string
    flags: string
    input: string
    operation: 'test' | 'match' | 'matchAll' | 'replace'
    replacement?: string
}

export function runRegex(request: RegexRequest) {
    const { pattern, flags, input, operation, replacement = '' } = request
    if (pattern.length > 4096 || input.length > 131072 || replacement.length > 16384) {
        throw new Error('Regex input exceeds the processing limit')
    }
    const regex = new RegExp(pattern, flags)
    if (operation === 'test') return regex.test(input)
    if (operation === 'match' && !flags.includes('g')) return input.match(regex)
    // Check match count and bound replacement allocation before building output.
    const matches = input.matchAll(new RegExp(pattern, flags.includes('g') ? flags : flags + 'g'))
    const collected: RegExpMatchArray[] = []
    const substitutionCount = replacement.split('$').length - 1
    const referencesContext = /\$[`']/.test(replacement)
    let captureSize = 0
    let outputSize = input.length
    for (const match of matches) {
        collected.push(match)
        if (collected.length > 512) throw new Error('Regex has too many matches')
        const largestSubstitution = referencesContext
            ? input.length
            : Math.max(0, ...match.map((value) => value?.length ?? 0))
        if (operation === 'matchAll') {
            captureSize += match.reduce((size, value) => size + (value?.length ?? 0), 0)
            if (captureSize > 262144) throw new Error('Regex captures exceed the output limit')
        }
        outputSize += replacement.length + substitutionCount * largestSubstitution
        if (outputSize > 262144) throw new Error('Regex replacement exceeds the output limit')
        if (!flags.includes('g')) break
    }
    if (operation === 'matchAll') return collected
    if (operation === 'match') return collected.length ? collected.map((match) => match[0]) : null
    return input.replace(regex, replacement)
}

if (typeof document === 'undefined' && typeof self !== 'undefined') {
    self.addEventListener('message', (event: MessageEvent<{ id: number, request: RegexRequest }>) => {
        try {
            self.postMessage({ id: event.data.id, value: runRegex(event.data.request) })
        } catch {
            self.postMessage({ id: event.data.id, error: true })
        }
    })
}
