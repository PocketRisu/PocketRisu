export type RegexRequest = {
    pattern: string
    flags: string
    input: string
    operation: 'test' | 'match' | 'matchAll' | 'replace' | 'exec' | 'split' | 'replaceFormat'
    replacement?: string
    resultFormat?: string
}

const MAX_REGEX_PATTERN_LEN = 4096
const MAX_REGEX_INPUT_LEN = 131072
const MAX_REGEX_REPLACEMENT_LEN = 16384
const MAX_REGEX_OUTPUT_LEN = 262144
const MAX_REGEX_SPLIT_PARTS = 2048

export function runRegex(request: RegexRequest) {
    const { pattern, flags, input, operation, replacement = '', resultFormat = '' } = request
    if (
        pattern.length > MAX_REGEX_PATTERN_LEN ||
        input.length > MAX_REGEX_INPUT_LEN ||
        replacement.length > MAX_REGEX_REPLACEMENT_LEN ||
        resultFormat.length > MAX_REGEX_REPLACEMENT_LEN
    ) {
        throw new Error('Regex input exceeds the processing limit')
    }
    const regex = new RegExp(pattern, flags)
    if (operation === 'test') return regex.test(input)
    if (operation === 'exec') {
        const match = regex.exec(input)
        return match ? Array.from(match) : null
    }
    if (operation === 'split') {
        const parts = input.split(regex, MAX_REGEX_SPLIT_PARTS + 1)
        if (parts.length > MAX_REGEX_SPLIT_PARTS) {
            throw new Error('Regex split exceeds the output limit')
        }
        let totalLen = 0
        for (const part of parts) {
            totalLen += part?.length ?? 0
            if (totalLen > MAX_REGEX_OUTPUT_LEN) {
                throw new Error('Regex split exceeds the output limit')
            }
        }
        return parts
    }
    if (operation === 'match' && !flags.includes('g')) return input.match(regex)
    // Check match count and bound replacement allocation before building output.
    const matches = input.matchAll(new RegExp(pattern, flags.includes('g') ? flags : flags + 'g'))
    const collected: RegExpMatchArray[] = []
    const substitutionSource = operation === 'replaceFormat' ? resultFormat : replacement
    const substitutionCount = substitutionSource.split('$').length - 1
    const referencesContext = /\$[`']/.test(substitutionSource)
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
            if (captureSize > MAX_REGEX_OUTPUT_LEN) throw new Error('Regex captures exceed the output limit')
        }
        outputSize += substitutionSource.length + replacement.length + substitutionCount * largestSubstitution
        if (outputSize > MAX_REGEX_OUTPUT_LEN) throw new Error('Regex replacement exceeds the output limit')
        if (!flags.includes('g')) break
    }
    if (operation === 'matchAll') return collected
    if (operation === 'match') return collected.length ? collected.map((match) => match[0]) : null
    if (operation === 'replaceFormat') {
        const result = input.replace(regex, (...args) => {
            const match = args[0] as string
            const groups = args.slice(1, -2) as (string | undefined)[]

            const targetGroupMatch = resultFormat.match(/^\$(\d+)$/)
            if (targetGroupMatch) {
                const targetIndex = Number(targetGroupMatch[1])
                if (targetIndex === 0) {
                    return replacement
                } else {
                    const targetGroup = groups[targetIndex - 1]
                    if (targetGroup) {
                        return match.replace(targetGroup, replacement)
                    }
                }
            }

            return resultFormat.replace(/\$[0-9]+/g, (placeholder) => {
                const index = Number(placeholder.slice(1))
                return index === 0 ? match : (groups[index - 1] || '')
            }).replace(/\$&/g, match).replace(/\$\$/g, '$')
        })
        if (result.length > MAX_REGEX_OUTPUT_LEN) {
            throw new Error('Regex replacement exceeds the output limit')
        }
        return result
    }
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
